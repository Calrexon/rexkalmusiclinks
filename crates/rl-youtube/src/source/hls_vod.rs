//! HLS with fMP4/AAC segments (SoundCloud).

use super::*;

/// The HLS playlist being played: the url it was read from and its segments.
pub(super) struct Playlist {
    uri: Uri,
    list: MediaPlaylist,
}

impl Playlist {
    /// Reads the playlist at the current url (resolved again once on 403).
    async fn open(downloader: &Downloader, url: &StreamUrl) -> Result<Self, String> {
        let uri = url.current();
        match Self::read(downloader, uri.clone()).await {
            Err(e) if is_forbidden(&e) && url.can_refresh() => {
                warn!("HLS playlist rejected, resolving again");
                let new = url.refresh(&uri).await?;
                Self::read(downloader, new).await
            }
            r => r,
        }
    }

    async fn read(downloader: &Downloader, uri: Uri) -> Result<Self, String> {
        let body = fetch_all(downloader, uri.clone()).await?;
        let text = String::from_utf8(body).map_err(|_| "HLS playlist is not text")?;
        Ok(Playlist {
            list: hls::parse(&text, &uri)?,
            uri,
        })
    }

    /// The init segment (`None`) or media segment `Some(i)`. Segment urls are signed and expire:
    /// on 403 the playlist is resolved again (it must have the same segments) and the file asked
    /// once more.
    async fn fetch(
        &mut self,
        downloader: &Downloader,
        url: &StreamUrl,
        which: Option<usize>,
    ) -> Result<Vec<u8>, String> {
        let pick = |l: &MediaPlaylist| -> Result<Uri, String> {
            let s = match which {
                None => l
                    .init
                    .as_deref()
                    .ok_or("HLS: no init segment (only fMP4 segments are supported)")?,
                Some(i) => &l.segments.get(i).ok_or("HLS: segment out of range")?.url,
            };
            s.parse().map_err(|e| format!("HLS: bad segment url: {e}"))
        };
        match fetch_all(downloader, pick(&self.list)?).await {
            Err(e) if is_forbidden(&e) && url.can_refresh() => {
                warn!(segment = ?which, "HLS segment rejected, resolving the playlist again");
                let new = url.refresh(&self.uri).await?;
                let fresh = Self::read(downloader, new).await?;
                if fresh.list.segments.len() != self.list.segments.len() {
                    return Err("refreshed HLS playlist has other segments".into());
                }
                *self = fresh;
                fetch_all(downloader, pick(&self.list)?).await
            }
            r => r,
        }
    }
}

/// HLS with fMP4 AAC segments. The playlist is read at every opening, the init segment only if
/// `info` is not given (first opening). Feeding starts in the segment covering the target, one
/// sample before it (AAC warm-up); the part before the target is dropped.
pub(super) async fn run_hls(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    info: Option<Arc<HlsInfo>>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    let mut playlist = Playlist::open(downloader, &url).await?;
    let segment_ms: Vec<u64> = playlist
        .list
        .segments
        .iter()
        .map(|s| s.duration_ms)
        .collect();
    let info = match info {
        Some(b) if b.segment_ms == segment_ms => b,
        _ => {
            let init = playlist.fetch(downloader, &url, None).await?;
            let init = fmp4::read_init(&init).map_err(|e| e.to_string())?;
            Arc::new(HlsInfo { init, segment_ms })
        }
    };
    if sender
        .send(SourceEvent::Info(Box::new(SourceInfo::Hls(info.clone()))))
        .await
        .is_err()
    {
        return Ok(());
    }
    let init = &info.init;
    // The segment covering the target (by the playlist durations).
    let (mut first, mut segment_start) = (0usize, 0u64);
    while first + 1 < info.segment_ms.len() && segment_start + info.segment_ms[first] <= target_ms {
        segment_start += info.segment_ms[first];
        first += 1;
    }
    // Decode time of a segment without `tfdt`: where the previous one ended.
    let mut next_time = segment_start.saturating_mul(u64::from(init.timescale)) / 1000;
    let mut pipe: Option<Pipe> = None;
    for i in first..info.segment_ms.len() {
        let bytes = playlist.fetch(downloader, &url, Some(i)).await?;
        let mut samples = fmp4::read_segment(&bytes, init, next_time).map_err(|e| e.to_string())?;
        drop(bytes);
        if let Some(s) = samples.last() {
            next_time = s.time.saturating_add(u64::from(s.duration));
        }
        if pipe.is_none() {
            if samples.is_empty() {
                continue;
            }
            let mut j = samples
                .partition_point(|s| init.ms(s.time) <= target_ms)
                .saturating_sub(1);
            if target_ms > 0 {
                j = j.saturating_sub(1);
            }
            let start_ms = init.ms(samples[j].time);
            samples.drain(..j);
            match Pipe::new(&init.asc, target_ms, start_ms, sender).await {
                Some(p) => pipe = Some(p),
                None => return Ok(()),
            }
        }
        let Some(p) = pipe.as_mut() else {
            continue;
        };
        let mut samples = samples.into_iter().map(|s| s.data);
        loop {
            let batch: Vec<Vec<u8>> = samples.by_ref().take(AAC_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            if !p.push(batch, sender).await? {
                return Ok(());
            }
        }
    }
    if pipe.is_none() {
        return Err("HLS stream has no audio samples".into());
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}
