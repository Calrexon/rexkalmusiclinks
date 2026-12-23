//! Plain MP3 (Bandcamp), seeking by the Xing table or the bitrate.

use super::*;

/// A plain MP3 file: the header (Xing / Info frame, first audio frame) is read at the first
/// opening; a seek starts a few frames before the target (CBR position from the bit rate, VBR
/// from the Xing table) and drops the output before it. An endless radio (a live downloader)
/// cannot seek: it plays what it receives at once on the connection that read the header, timed
/// from the target (see `run_adts`).
pub(super) async fn run_mp3(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    info: Option<Arc<Mp3Info>>,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    let live = downloader.config().live;
    // Frames already read while looking at the header (kept if playing from the start).
    let mut pending: Vec<Vec<u8>> = Vec::new();
    let mut opened: Option<(RefreshingStream, FrameReader)> = None;
    let info = match info {
        Some(i) => i,
        None => {
            let mut stream = RefreshingStream::open(downloader, url.clone(), 0, size);
            let mut reader = FrameReader::new();
            let (header, first) = loop {
                if let Some(f) = reader.next_frame()? {
                    break f;
                }
                match stream.next_chunk().await? {
                    Some(b) => reader.feed(&b),
                    None => return Err("MP3: no frames in the file".into()),
                }
            };
            let xing = mp3::xing(&first, &header);
            let audio_start = if xing.is_some() {
                reader.last_start() + first.len() as u64
            } else {
                pending.push(first);
                reader.last_start()
            };
            let i = Arc::new(Mp3Info {
                sample_rate: header.sample_rate,
                bitrate: header.bitrate,
                audio_start,
                size: stream.total(),
                xing,
            });
            if target_ms == 0 || live {
                opened = Some((stream, reader));
            }
            i
        }
    };
    if sender
        .send(SourceEvent::Info(Box::new(SourceInfo::Mp3(info.clone()))))
        .await
        .is_err()
    {
        return Ok(());
    }
    let (mut stream, mut reader, start_ms) = match opened {
        // From the start of a file (the target is 0), or a radio's first frames.
        Some((s, r)) => (s, r, target_ms),
        // A seek on a radio (its header known): the stream as it comes, timed from the target.
        // A position from the header (a length in an Info frame, the bit rate) means nothing
        // here.
        None if live => (
            RefreshingStream::open(downloader, url.clone(), 0, None),
            FrameReader::new(),
            target_ms,
        ),
        None => {
            pending.clear();
            let pos = info.seek(target_ms);
            let pos = info.size.map_or(pos, |n| pos.min(n.saturating_sub(1)));
            let mut stream = RefreshingStream::open(downloader, url.clone(), pos, info.size);
            let mut reader = FrameReader::starting_at(pos);
            // The timeline starts at the frame really found (the position lands inside one).
            let mut start_ms = None;
            while start_ms.is_none() {
                match reader.next_frame()? {
                    Some((_, f)) => {
                        start_ms = Some(info.time_at(reader.last_start()));
                        pending.push(f);
                    }
                    None => match stream.next_chunk().await? {
                        Some(b) => reader.feed(&b),
                        None => {
                            reader.finish();
                            if reader.next_frame()?.is_none() {
                                let _ = sender.send(SourceEvent::Finished).await;
                                return Ok(());
                            }
                        }
                    },
                }
            }
            (stream, reader, start_ms.unwrap_or(target_ms))
        }
    };
    let Some(mut pipe) = Pipe::mp3(target_ms, start_ms, sender).await else {
        return Ok(());
    };
    let mut batch = pending;
    let mut ended = false;
    loop {
        while batch.len() < AAC_BATCH {
            match reader.next_frame()? {
                Some((h, f)) if mp3::xing(&f, &h).is_none() => batch.push(f),
                Some(_) => {}
                None => break,
            }
        }
        if !batch.is_empty() && (batch.len() >= AAC_BATCH || ended) {
            if !pipe.push(std::mem::take(&mut batch), sender).await? {
                return Ok(());
            }
            continue;
        }
        if ended {
            break;
        }
        match stream.next_chunk().await? {
            Some(b) => reader.feed(&b),
            None => {
                reader.finish();
                ended = true;
            }
        }
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}

/// How far behind the live edge playing starts. The read-ahead holds 5 s; what is behind the edge
/// beyond that is the slack for a segment the server publishes late (seen on Twitch: with ~6 s,
/// one 1 s gap in two minutes).
pub(super) const LIVE_START_BEHIND_MS: u64 = 12_000;
/// Longest wait before reading a live playlist again when it had nothing new.
pub(super) const LIVE_POLL_MAX_MS: u64 = 1000;
/// A live playlist with no new segment for this long means the stream is over.
pub(super) const LIVE_STALL: std::time::Duration = std::time::Duration::from_secs(30);
