//! WAV: PCM after the header, encoded to Opus.

use super::*;

/// WAV: the header from the start of the file, then the samples from the target's frame (a
/// byte position: no index needed). Chunks after the samples are not played.
pub(super) async fn run_wav(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    format: Option<rl_media::wav::WavFormat>,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    // From the start: the header first; the bytes after it are kept if playing from 0.
    let mut head: Vec<u8> = Vec::new();
    let mut opened: Option<RefreshingStream> = None;
    let format = match format {
        Some(f) => f,
        None => {
            let mut stream = RefreshingStream::open(downloader, url.clone(), 0, size);
            let f = loop {
                if let Some(f) = rl_media::wav::parse_header(&head)? {
                    break f;
                }
                match stream.next_chunk().await? {
                    Some(b) => head.extend_from_slice(&b),
                    None => return Err("the WAV file ends before its audio".into()),
                }
            };
            opened = Some(stream);
            f
        }
    };
    if sender
        .send(SourceEvent::Info(Box::new(SourceInfo::Wav(format))))
        .await
        .is_err()
    {
        return Ok(());
    }
    let pos = format.position(target_ms);
    let start_ms = format.time_at(pos);
    let (mut stream, mut first) = match opened {
        Some(s) if pos == format.data_start => {
            let skip = (format.data_start as usize).min(head.len());
            (s, head.split_off(skip))
        }
        _ => (
            RefreshingStream::open(downloader, url.clone(), pos, size),
            Vec::new(),
        ),
    };
    let mut pcm = PcmToOpus::new(format.rate, usize::from(format.channels))?;
    pcm.set_channel_mask(format.channel_mask);
    info!(
        rate = format.rate,
        channels = format.channels,
        bits = format.bits,
        "re-encoding WAV → Opus"
    );
    let mut z = WavToOpus {
        format,
        pcm,
        rest: Vec::new(),
        samples: Vec::new(),
    };
    z.pcm.reset(target_ms.saturating_sub(start_ms));
    let mut pipe = Pipe::with(Box::new(z), target_ms, start_ms);
    // Bytes of samples left (the data chunk's end; trailing chunks are not audio).
    let mut left = format
        .data_len
        .map(|n| (format.data_start + n).saturating_sub(pos));
    loop {
        let mut chunk = if first.is_empty() {
            match stream.next_chunk().await? {
                Some(b) => b.to_vec(),
                None => break,
            }
        } else {
            std::mem::take(&mut first)
        };
        if let Some(l) = left.as_mut() {
            chunk.truncate(usize::try_from(*l).unwrap_or(usize::MAX));
            *l -= chunk.len() as u64;
        }
        if !chunk.is_empty() && !pipe.push(vec![chunk], sender).await? {
            return Ok(());
        }
        if left == Some(0) {
            break;
        }
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}
