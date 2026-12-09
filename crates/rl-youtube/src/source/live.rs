//! Live HLS with MPEG-TS/AAC (or fMP4) segments (Twitch).

use super::*;

/// The media playlist url of a live stream: `url` itself, or the audio variant of the master
/// playlist at `url`. Returns (the url read, the media playlist url).
pub(crate) async fn live_media_url(
    downloader: &Downloader,
    url: &StreamUrl,
) -> Result<(Uri, Uri), String> {
    let mut read = url.current();
    let body = match fetch_all(downloader, read.clone()).await {
        Err(e) if is_forbidden(&e) && url.can_refresh() => {
            read = url.refresh(&read).await?;
            fetch_all(downloader, read.clone()).await?
        }
        r => r?,
    };
    let text = String::from_utf8(body).map_err(|_| "HLS playlist is not text")?;
    if !hls::is_master(&text) {
        return Ok((read.clone(), read));
    }
    let variants = hls::parse_master(&text, &read)?;
    let v = hls::pick_audio(&variants).ok_or("live stream has no AAC audio variant")?;
    info!(
        audio_only = v.audio_only,
        kbps = v.bandwidth / 1000,
        "live variant chosen"
    );
    let media = v.url.parse().map_err(|e| format!("bad variant url: {e}"))?;
    Ok((read, media))
}

/// The audio of HLS segments: MPEG-TS (Twitch, most radio) or packed audio (bare ADTS AAC,
/// often with an ID3 timestamp tag in front of each segment). Chosen by the first segment.
pub(super) enum SegmentDemux {
    Ts(TsDemuxer),
    Adts(AdtsReader),
}

impl SegmentDemux {
    fn for_segment(first: &[u8]) -> Result<Self, String> {
        if first.first() == Some(&0x47) {
            return Ok(SegmentDemux::Ts(TsDemuxer::new()));
        }
        let body = strip_id3(first);
        if (0..body.len().min(4096)).any(|i| rl_media::adts::is_header(&body[i..])) {
            return Ok(SegmentDemux::Adts(AdtsReader::new()));
        }
        Err("HLS segments are neither MPEG-TS nor AAC (ADTS), which is not supported".into())
    }

    fn feed(&mut self, segment: &[u8]) {
        match self {
            SegmentDemux::Ts(d) => d.feed(segment),
            SegmentDemux::Adts(r) => r.feed(strip_id3(segment)),
        }
    }

    fn asc(&self) -> Option<&[u8]> {
        match self {
            SegmentDemux::Ts(d) => d.asc(),
            SegmentDemux::Adts(r) => r.asc(),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self {
            SegmentDemux::Ts(d) => d.sample_rate(),
            SegmentDemux::Adts(r) => r.sample_rate(),
        }
    }

    fn unsupported(&self) -> Option<&'static str> {
        match self {
            SegmentDemux::Ts(d) => d.unsupported(),
            SegmentDemux::Adts(_) => None,
        }
    }

    fn next_frame(&mut self) -> Option<Vec<u8>> {
        match self {
            SegmentDemux::Ts(d) => d.next_frame(),
            SegmentDemux::Adts(r) => r.next_frame(),
        }
    }
}

/// `b` without the ID3v2 tags at its start (packed audio segments carry one with their time).
pub(super) fn strip_id3(mut b: &[u8]) -> &[u8] {
    while b.len() >= 10 && b.starts_with(b"ID3") {
        b = b.get(crate::direct::id3_len(b)..).unwrap_or(&[]);
    }
    b
}

/// A live HLS stream: the playlist is read again every few seconds and new segments are played as
/// they appear, starting [`LIVE_START_BEHIND_MS`] behind the live edge. Expired urls (403) resolve the
/// stream again; it ends when the playlist says so, disappears, or stops growing. No seeking:
/// `target_ms` only sets where the timeline starts.
pub(super) async fn run_live(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    let (mut read, mut media) = live_media_url(downloader, &url).await?;
    let mut demux: Option<SegmentDemux> = None;
    // A finished playlist (on demand): the timeline of the segment played from.
    let mut start_ms = target_ms;
    let mut pipe: Option<Pipe> = None;
    let mut last: Option<u64> = None;
    let mut last_url: Option<String> = None;
    let mut last_new = std::time::Instant::now();
    loop {
        let playlist = match fetch_all(downloader, media.clone()).await {
            Ok(b) => String::from_utf8(b).map_err(|_| "HLS playlist is not text")?,
            Err(e) if is_forbidden(&e) && url.can_refresh() => {
                warn!("live playlist rejected, resolving the stream again");
                url.refresh(&read).await?;
                (read, media) = live_media_url(downloader, &url).await?;
                continue;
            }
            Err(e) if e.contains("404") && last.is_some() => break,
            Err(e) => return Err(e),
        };
        let list = hls::parse(&playlist, &media)?;
        if list.init.is_some() {
            return Err(
                "HLS with fMP4 segments is not supported here (MPEG-TS or AAC only)".into(),
            );
        }
        let first = list.media_sequence;
        // Where we left off: by the last segment's url (Twitch keeps MEDIA-SEQUENCE at 0 in some
        // sessions), else by sequence number.
        let by_url = last_url
            .as_ref()
            .and_then(|u| list.segments.iter().position(|s| &s.url == u))
            .map(|p| p + 1);
        let start = match (by_url, last) {
            (Some(p), _) => p,
            // On demand (the whole list is there): the segment covering the target.
            (None, None) if list.ended => {
                let mut at = 0u64;
                let mut i = 0;
                while i + 1 < list.segments.len() && at + list.segments[i].duration_ms <= target_ms
                {
                    at += list.segments[i].duration_ms;
                    i += 1;
                }
                start_ms = at;
                i
            }
            (None, None) => {
                let mut behind = 0;
                let mut i = list.segments.len();
                while i > 0 && behind < LIVE_START_BEHIND_MS {
                    i -= 1;
                    behind += list.segments[i].duration_ms.max(1);
                }
                i
            }
            // Fell behind the playlist window: continue from its start.
            (None, Some(l)) => usize::try_from((l + 1).saturating_sub(first)).unwrap_or(usize::MAX),
        };
        let mut new = false;
        for (i, segment) in list.segments.iter().enumerate().skip(start) {
            let uri: Uri = segment
                .url
                .parse()
                .map_err(|e| format!("bad segment url: {e}"))?;
            match fetch_all(downloader, uri).await {
                Ok(bytes) => {
                    if demux.is_none() {
                        demux = Some(SegmentDemux::for_segment(&bytes)?);
                    }
                    if let Some(d) = demux.as_mut() {
                        d.feed(&bytes);
                    }
                }
                // Gone from the server already (we were slow): skip it.
                Err(e) if e.contains("404") => {}
                Err(e) if is_forbidden(&e) => break,
                Err(e) => return Err(e),
            }
            last = Some(first + i as u64);
            last_url = Some(segment.url.clone());
            new = true;
            let Some(demux) = demux.as_mut() else {
                continue;
            };
            if pipe.is_none() {
                if let Some(why) = demux.unsupported()
                    && demux.asc().is_none()
                {
                    return Err(format!(
                        "live stream audio is {why}, which is not supported"
                    ));
                }
                let Some(asc) = demux.asc().map(<[u8]>::to_vec) else {
                    continue;
                };
                let info = LiveInfo {
                    sample_rate: demux.sample_rate(),
                };
                if sender
                    .send(SourceEvent::Info(Box::new(SourceInfo::Live(Arc::new(
                        info,
                    )))))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                match Pipe::new(&asc, target_ms, start_ms.min(target_ms), sender).await {
                    Some(p) => pipe = Some(p),
                    None => return Ok(()),
                }
            }
            if let Some(p) = pipe.as_mut() {
                loop {
                    let batch: Vec<Vec<u8>> = std::iter::from_fn(|| demux.next_frame())
                        .take(AAC_BATCH)
                        .collect();
                    if batch.is_empty() {
                        break;
                    }
                    if !p.push(batch, sender).await? {
                        return Ok(());
                    }
                }
            }
        }
        if list.ended {
            break;
        }
        if new {
            last_new = std::time::Instant::now();
        } else if last_new.elapsed() > LIVE_STALL {
            info!("live playlist stopped growing: stream over");
            break;
        }
        // New segments: read the playlist again right away (more may be there; sending already
        // waited for the read-ahead to have room). None: poll often, since the read-ahead (5 s)
        // empties while waiting and live segments are only ~2 s long.
        if !new {
            let wait = (list.target_ms / 4).clamp(250, LIVE_POLL_MAX_MS);
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        }
        if sender.is_closed() {
            return Ok(());
        }
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}

/// AAC samples decoded and re-encoded per blocking job.
pub(super) const AAC_BATCH: usize = 16;
