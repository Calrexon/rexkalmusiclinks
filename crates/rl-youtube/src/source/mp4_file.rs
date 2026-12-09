//! MP4/AAC (YouTube itag 18): the moov box, then samples decoded and encoded to Opus.

use super::*;

/// MP4 header: `moov` is searched from the start of the file; if it is after `mdat`, it is
/// downloaded with a separate range. Returns: (info, bytes read from the start of the file, that
/// stream).
pub(super) async fn mp4_header<'a>(
    downloader: &'a Downloader,
    url: &Arc<StreamUrl>,
    size: Option<u64>,
) -> Result<(Mp4Info, Vec<u8>, Option<RefreshingStream<'a>>), String> {
    let mut stream = RefreshingStream::open(downloader, url.clone(), 0, size);
    let mut prefix = Vec::new();
    loop {
        match mp4::find_moov(&prefix).map_err(|e| e.to_string())? {
            MoovLocation::Here { start, end } if prefix.len() as u64 >= end => {
                let b = mp4::read_moov(&prefix[start as usize..end as usize])
                    .map_err(|e| e.to_string())?;
                return Ok((b, prefix, Some(stream)));
            }
            MoovLocation::After { pos } => {
                drop(stream);
                let head = fetch_range(downloader, url, pos, pos + 15).await?;
                if head.len() < 16 || &head[4..8] != b"moov" {
                    return Err("no moov after mdat".into());
                }
                let n = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
                let (b, s) = if n == 1 {
                    let mut x = [0u8; 8];
                    x.copy_from_slice(&head[8..16]);
                    (16u64, u64::from_be_bytes(x))
                } else {
                    (8, n)
                };
                if !(b..=32 * 1024 * 1024).contains(&s) {
                    return Err("invalid moov size".into());
                }
                let body = fetch_range(downloader, url, pos + b, pos + s - 1).await?;
                info!(bytes = body.len(), "moov at the end of the file read");
                let info = mp4::read_moov(&body).map_err(|e| e.to_string())?;
                return Ok((info, Vec::new(), None));
            }
            _ => {}
        }
        if prefix.len() > 40 * 1024 * 1024 {
            return Err("moov not found".into());
        }
        match stream.next_chunk().await? {
            Some(b) => prefix.extend_from_slice(&b),
            None => return Err("file ended before moov".into()),
        }
    }
}

pub(super) async fn run_mp4(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    info: Option<Arc<Mp4Info>>,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    let (info, prefix, stream0) = match info {
        Some(b) => (b, Vec::new(), None),
        None => {
            let (b, o, a) = mp4_header(downloader, &url, size).await?;
            (Arc::new(b), o, a)
        }
    };
    if sender
        .send(SourceEvent::Info(Box::new(SourceInfo::Mp4(info.clone()))))
        .await
        .is_err()
    {
        return Ok(());
    }
    // Start one sample before the one covering the target (AAC overlapping window warm-up),
    // swallow the gap.
    let mut i = info.find_sample(target_ms);
    if target_ms > 0 {
        i = i.saturating_sub(1);
    }
    let start_ms = info.ms(info.samples[i].time);
    let mut splitter = SampleSplitter::new(&info, i);
    let first = splitter.start();
    let mut stream = match stream0 {
        Some(a) if (first as usize) <= prefix.len() => {
            splitter.feed(&prefix[first as usize..]);
            a
        }
        _ => RefreshingStream::open(downloader, url.clone(), first, size),
    };

    // AAC → Opus in batches on tokio's blocking pool (encoding must not block the async
    // workers). No thread per source: a source waiting on a full read-ahead holds no thread, and
    // at most one batch per core runs at once (`aac_workers`). Before, every AAC player had its
    // own thread (load test).
    let Some(mut pipe) = Pipe::new(&info.asc, target_ms, start_ms, sender).await else {
        return Ok(());
    };
    let mut batch: Vec<Vec<u8>> = Vec::with_capacity(AAC_BATCH);
    loop {
        while batch.len() < AAC_BATCH {
            match splitter.next_sample() {
                Some((_, c)) => batch.push(c),
                None => break,
            }
        }
        if !batch.is_empty() {
            if !pipe.push(std::mem::take(&mut batch), sender).await? {
                return Ok(());
            }
            continue;
        }
        if splitter.is_finished() {
            break;
        }
        match stream.next_chunk().await? {
            Some(b) => splitter.feed(&b),
            None => break,
        }
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}
