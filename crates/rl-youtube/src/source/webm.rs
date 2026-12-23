//! WebM/Opus: frames pass through as they are.

use super::*;

pub(super) async fn run_webm(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    info: Option<Info>,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    // Opened from the start for a later position: once the header is read, jump to the cue
    // before the target instead of downloading everything up to it (a 3-hour mix opened at 104
    // minutes read ~100 MB first and was reported stuck).
    let mut jump = info.is_none() && target_ms > 0;
    let (mut parser, mut stream) = match info {
        None => (
            Parser::new(),
            RefreshingStream::open(downloader, url.clone(), 0, size),
        ),
        Some(b) => {
            let (b, pos) = cue_before(downloader, &url, b, target_ms).await?;
            let stream = RefreshingStream::open(downloader, url.clone(), pos, size);
            (Parser::resume(b, pos), stream)
        }
    };
    let mut dropped = 0u64;
    // Number of the Opus track; known once the header (up to the first cluster) is read, then
    // Info is sent.
    let mut track: Option<u64> = None;
    loop {
        let next = parser.next_block().map_err(|e| e.to_string())?;
        if track.is_none() && parser.info().first_cluster.is_some() {
            let info = parser.info().clone();
            track = Some(
                info.opus_track()
                    .ok_or("no Opus track in the file (only WebM/Opus is supported)")?
                    .number,
            );
            if sender
                .send(SourceEvent::Info(Box::new(SourceInfo::Webm(info.clone()))))
                .await
                .is_err()
            {
                return Ok(());
            }
            if jump {
                jump = false;
                let (b, pos) = cue_before(downloader, &url, info, target_ms).await?;
                if pos > parser.pos() {
                    debug!(target_ms, pos, "opening at the cue before the target");
                    stream = RefreshingStream::open(downloader, url.clone(), pos, size);
                    parser = Parser::resume(b, pos);
                    continue;
                }
            }
        }
        match next {
            Some(block) if Some(block.track) == track => {
                let time_ms = block.time_ms();
                if time_ms + 20 <= target_ms {
                    dropped += 1;
                    continue;
                }
                if dropped > 0 {
                    debug!(dropped, time_ms, "seek: frames before the target dropped");
                    dropped = 0;
                }
                let event = SourceEvent::Frame {
                    data: block.data,
                    time_ms,
                };
                if sender.send(event).await.is_err() {
                    return Ok(());
                }
            }
            Some(_) => {}
            None => match stream.next_chunk().await? {
                Some(b) => parser.feed(&b),
                None if track.is_none() => return Err("file ended before the header".into()),
                None => {
                    let _ = sender.send(SourceEvent::Finished).await;
                    return Ok(());
                }
            },
        }
    }
}

/// The header with its cues (read from the end of the file if they are there and not read yet),
/// and the byte position of the cluster to start reading at for `target_ms`.
async fn cue_before(
    downloader: &Downloader,
    url: &Arc<StreamUrl>,
    mut b: Info,
    target_ms: u64,
) -> Result<(Info, u64), String> {
    if b.cues.is_empty()
        && target_ms > 0
        && let Some(k) = b.cues_pos
    {
        let buffer = fetch_range(downloader, url, k, k + MAX_CUES_BYTES - 1).await?;
        let mut c = Parser::resume(b.clone(), k);
        c.feed(&buffer);
        // What follows the Cues (Tags etc.) may be incomplete; only the cues are taken.
        let _ = c.next_block();
        b.cues = c.info().cues.clone();
        info!(cues = b.cues.len(), "Cues at the end of the file read");
    }
    let (_, pos) = b
        .find_cue(target_ms)
        .ok_or("first cluster position unknown")?;
    Ok((b, pos))
}
