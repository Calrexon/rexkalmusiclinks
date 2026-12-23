//! Raw AAC in ADTS frames.

use super::*;

/// Bare ADTS AAC from the start of the file or stream. No index: a seek in a file reads from the
/// start and drops what is before the target (files over HTTP are small). An endless radio (a
/// live downloader, [`crate::download::Config::live`]) cannot seek: it plays what it receives at
/// once, the timeline starting at the target (a player restored at its saved position, or a
/// seek), since dropping up to the target would mean that long a silence.
pub(super) async fn run_adts(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    // The time of the first frame read: a file's start, or the target on a live stream.
    let start_ms = if downloader.config().live {
        target_ms
    } else {
        0
    };
    let mut stream = RefreshingStream::open(downloader, url, 0, size);
    let mut reader = AdtsReader::new();
    let mut batch: Vec<Vec<u8>> = Vec::new();
    let mut pipe: Option<Pipe> = None;
    let mut seen = 0u64;
    let mut ended = false;
    loop {
        while let Some(f) = reader.next_frame() {
            batch.push(f);
        }
        if pipe.is_none() {
            if let Some(asc) = reader.asc() {
                match Pipe::new(asc, target_ms, start_ms, sender).await {
                    Some(p) => pipe = Some(p),
                    None => return Ok(()),
                }
            }
        }
        if let Some(p) = &mut pipe {
            if !batch.is_empty() && (batch.len() >= AAC_BATCH || ended) {
                if !p.push(std::mem::take(&mut batch), sender).await? {
                    return Ok(());
                }
                continue;
            }
        }
        if ended {
            break;
        }
        match stream.next_chunk().await? {
            Some(b) => {
                seen += b.len() as u64;
                reader.feed(&b);
                if pipe.is_none() && reader.asc().is_none() && seen > 256 * 1024 {
                    return Err("no AAC (ADTS) frames in the first 256 KB".into());
                }
            }
            None => ended = true,
        }
    }
    if pipe.is_none() {
        return Err("no AAC (ADTS) frames in the file".into());
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}
