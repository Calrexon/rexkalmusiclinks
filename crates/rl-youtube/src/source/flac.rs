//! FLAC: the header (seek table included), then frames decoded and encoded to Opus.

use super::*;

/// FLAC: the header from the start of the file (large blocks such as pictures are skipped by
/// reading on from after them), then the frames from the seek table's point before the target
/// (or an estimate from the file size); frames before the target are decoded and dropped.
pub(super) async fn run_flac(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    header: Option<Arc<rl_media::flac::FlacHeader>>,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    use rl_media::flac::{HeaderProgress, PartialHeader, parse_header};
    /// Header bytes worth reading through rather than opening the file again further on.
    const SKIP_BY_READING: u64 = 256 * 1024;
    let mut buf: Vec<u8> = Vec::new();
    let mut base = 0u64;
    let mut opened: Option<RefreshingStream> = None;
    let header = match header {
        Some(h) => h,
        None => {
            let mut stream = RefreshingStream::open(downloader, url.clone(), 0, size);
            let mut partial = PartialHeader::default();
            let h = loop {
                match parse_header(&buf, base, &mut partial)? {
                    HeaderProgress::Done(h) => break h,
                    HeaderProgress::Need { at } => {
                        let end = base + buf.len() as u64;
                        if at > end + SKIP_BY_READING {
                            stream = RefreshingStream::open(downloader, url.clone(), at, size);
                            buf.clear();
                            base = at;
                        } else if at > base {
                            let drop = usize::try_from(at - base)
                                .unwrap_or(usize::MAX)
                                .min(buf.len());
                            buf.drain(..drop);
                            base += drop as u64;
                        }
                        match stream.next_chunk().await? {
                            Some(b) => buf.extend_from_slice(&b),
                            None => return Err("the FLAC file ends in its header".into()),
                        }
                    }
                }
            };
            opened = Some(stream);
            Arc::new(h)
        }
    };
    if sender
        .send(SourceEvent::Info(Box::new(SourceInfo::Flac(
            header.clone(),
        ))))
        .await
        .is_err()
    {
        return Ok(());
    }
    let info = header.info;
    let pcm = PcmToOpus::new(info.rate, usize::from(info.channels))?;
    info!(
        rate = info.rate,
        channels = info.channels,
        bits = info.bits,
        "re-encoding FLAC → Opus"
    );
    let pos = header.position(target_ms, size);
    let have = base + buf.len() as u64;
    let (mut stream, first) = match opened {
        Some(s) if pos >= base && pos <= have => {
            let skip = usize::try_from(pos - base).unwrap_or(0).min(buf.len());
            (s, buf.split_off(skip))
        }
        _ => (
            RefreshingStream::open(downloader, url.clone(), pos, size),
            Vec::new(),
        ),
    };
    let z = FlacToOpus {
        reader: rl_media::flac::FrameReader::new(info),
        pcm,
        target_sample: target_ms * u64::from(info.rate) / 1000,
        started: false,
        samples: Vec::new(),
        late_ms: None,
    };
    let mut pipe = Pipe::with(Box::new(z), target_ms, target_ms);
    if !first.is_empty() && !pipe.push(vec![first], sender).await? {
        return Ok(());
    }
    while let Some(b) = stream.next_chunk().await? {
        if !pipe.push(vec![b.to_vec()], sender).await? {
            return Ok(());
        }
    }
    if !pipe.push(vec![Vec::new()], sender).await? {
        return Ok(());
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}
