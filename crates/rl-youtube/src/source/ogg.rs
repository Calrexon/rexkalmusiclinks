//! Ogg: Opus pages pass through; Vorbis is decoded. Also the timeline used for seeking and length.

use super::*;

/// Ogg Opus from the start of the file or stream, sent as it is (no re-encoding). 20 ms packets
/// only, which is what encoders write by default. A seek in a file reads from the start and skips
/// what is before the target; an endless radio (a live downloader) plays what it receives at
/// once, timed from the target (see `run_adts`).
pub(super) async fn run_ogg(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    let mut stream = RefreshingStream::open(downloader, url, 0, size);
    let mut reader = OggReader::new();
    let mut time_ms = if downloader.config().live {
        target_ms
    } else {
        0
    };
    let mut seen = 0u64;
    let mut any = false;
    loop {
        while let Some(packet) = reader.next_packet() {
            let samples = packet_samples(&packet).unwrap_or(0);
            if samples != 960 {
                if !any {
                    return Err(format!(
                        "Opus packets of {} ms are not supported (20 ms only)",
                        samples / 48
                    ));
                }
                continue; // a stray packet in the middle
            }
            any = true;
            let t = time_ms;
            time_ms += 20;
            if t < target_ms {
                continue;
            }
            if sender
                .send(SourceEvent::Frame {
                    data: packet,
                    time_ms: t,
                })
                .await
                .is_err()
            {
                return Ok(());
            }
        }
        match stream.next_chunk().await? {
            Some(b) => {
                seen += b.len() as u64;
                reader.feed(&b);
                if !any && seen > 256 * 1024 {
                    return Err(match reader.unsupported() {
                        Some(what) => format!("{what} is not supported (Ogg Opus only)"),
                        None => "no Opus audio in the first 256 KB".into(),
                    });
                }
            }
            None => break,
        }
    }
    if !any {
        return Err(match reader.unsupported() {
            Some(what) => format!("{what} is not supported (Ogg Opus only)"),
            None => "no Opus audio in the file".into(),
        });
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}

/// Ogg Vorbis. From the start: the headers are read from the stream itself and kept
/// ([`VorbisHead`], given back on a seek). A seek in a file of known size starts at a byte
/// position estimated from the length (a few seconds early); otherwise it decodes from the start
/// and drops what is before the target. An endless radio (a live downloader) has no length and
/// drops nothing: it plays what it receives at once, timed from the target (see `run_adts`).
pub(super) async fn run_vorbis(
    downloader: &Downloader,
    url: Arc<StreamUrl>,
    target_ms: u64,
    head: Option<Arc<VorbisHead>>,
    size: Option<u64>,
    sender: &mpsc::Sender<SourceEvent>,
) -> Result<(), String> {
    info!("re-encoding Vorbis → Opus");
    let live = downloader.config().live;
    // A radio has no length to read nor a byte position to seek to.
    let size = size.filter(|_| !live);
    let mut first: Vec<u8> = Vec::new();
    let mut opened: Option<RefreshingStream> = None;
    let head = match head {
        Some(h) => Some(h),
        None => {
            let mut stream = RefreshingStream::open(downloader, url.clone(), 0, size);
            let h = read_vorbis_head(&mut stream, &mut first).await?;
            opened = Some(stream);
            h.map(Arc::new)
        }
    };
    // The length, for a seek (once; kept in the head given back).
    let head = match (head, size) {
        (Some(h), Some(n)) if target_ms > 0 && !h.length_read => {
            let total_ms = ogg_tail_length(downloader, &url, n, h.timeline()).await;
            Some(Arc::new(VorbisHead {
                total_ms,
                length_read: true,
                ..(*h).clone()
            }))
        }
        (h, _) => h,
    };
    if let Some(h) = &head {
        if sender
            .send(SourceEvent::Info(Box::new(SourceInfo::Vorbis(h.clone()))))
            .await
            .is_err()
        {
            return Ok(());
        }
    }
    let middle = match (&head, size) {
        (Some(h), Some(n)) if target_ms > 0 => h.position(target_ms, n),
        _ => None,
    };
    let url_for_total = url.clone();
    let (z, mut stream) = match (middle, &head) {
        (Some(pos), Some(h)) => {
            // What was read for the headers is the file's start, not the bytes at `pos`.
            first.clear();
            (
                VorbisToOpus::from_middle(h, target_ms)?,
                RefreshingStream::open(downloader, url, pos, size),
            )
        }
        _ => {
            let stream = match opened {
                Some(s) => s,
                None => {
                    first.clear();
                    RefreshingStream::open(downloader, url, 0, size)
                }
            };
            let skip_ms = if live { 0 } else { target_ms };
            (VorbisToOpus::new(skip_ms), stream)
        }
    };
    let mut pipe = Pipe::with(Box::new(z), target_ms, target_ms);
    if !first.is_empty() && !pipe.push(vec![first], sender).await? {
        return Ok(());
    }
    // The length is read while playing, so a later seek needs one request, not two.
    let mut total = match (&head, size) {
        (Some(h), Some(n)) if !h.length_read => Some(Box::pin(ogg_tail_length(
            downloader,
            &url_for_total,
            n,
            h.timeline(),
        ))),
        _ => None,
    };
    loop {
        tokio::select! {
            t = async { total.as_mut().expect("guarded").await }, if total.is_some() => {
                total = None;
                // Sent also without a length: a later seek does not look again.
                if let Some(h) = &head {
                    let h = VorbisHead { total_ms: t, length_read: true, ..(**h).clone() };
                    let _ = sender
                        .send(SourceEvent::Info(Box::new(SourceInfo::Vorbis(Arc::new(h)))))
                        .await;
                }
            }
            b = stream.next_chunk() => match b? {
                Some(b) => {
                    if !pipe.push(vec![b.to_vec()], sender).await? {
                        return Ok(());
                    }
                }
                None => break,
            },
        }
    }
    let _ = sender.send(SourceEvent::Finished).await;
    Ok(())
}

/// What a seek in an Ogg Vorbis file needs, read at the first opening.
#[derive(Debug, Clone, PartialEq)]
pub struct VorbisHead {
    pub ident: Vec<u8>,
    pub setup: Vec<u8>,
    pub serial: u32,
    pub rate: u32,
    /// The granule position the timeline starts at: the first audio page's granule position less
    /// what its packets decode to. 0 for a file encoded from its start; a recording that joined
    /// a live stream keeps the encoder's count. 0 also when that page was not read.
    pub base: u64,
    /// Where the first audio page starts.
    pub audio_start: u64,
    /// The length (from the last page), once known.
    pub total_ms: Option<u64>,
    /// The file's end was looked at: `total_ms` stays `None` if it gave no length (not looked
    /// at again on the next seek).
    pub length_read: bool,
}

impl VorbisHead {
    /// What reading its length needs.
    pub(crate) fn timeline(&self) -> OggTimeline {
        OggTimeline {
            serial: self.serial,
            rate: self.rate,
            base: self.base,
        }
    }

    /// A byte position a few seconds before `target_ms` (the bit rate varies; what is before
    /// the target is decoded and dropped). `None` without the length.
    fn position(&self, target_ms: u64, size: u64) -> Option<u64> {
        let total = self.total_ms.filter(|&t| t > target_ms)?;
        let margin = (total / 20).max(3_000);
        let from = target_ms.saturating_sub(margin);
        let audio = size.saturating_sub(self.audio_start);
        Some(self.audio_start + (u128::from(audio) * u128::from(from) / u128::from(total)) as u64)
    }
}

/// Most bytes read for an Ogg Vorbis file's headers (comments can carry cover art).
pub(super) const MAX_VORBIS_HEAD: usize = 4 * 1024 * 1024;

/// Reads the stream up to its three header packets and the end of its first audio page; the
/// bytes read are left in `buf` (to be decoded from there). `None` for a stream without the
/// headers in the first 4 MB (decoded as it comes).
pub(super) async fn read_vorbis_head(
    stream: &mut RefreshingStream<'_>,
    buf: &mut Vec<u8>,
) -> Result<Option<VorbisHead>, String> {
    // The headers, counted as they come (cheap)...
    let mut reader = OggReader::vorbis();
    let mut headers = 0;
    while headers < 3 {
        let Some(b) = stream.next_chunk().await? else {
            return Ok(None);
        };
        buf.extend_from_slice(&b);
        reader.feed(&b);
        while let Some(p) = reader.next_packet() {
            headers += usize::from(rl_media::vorbis::is_header(&p));
        }
        if buf.len() > MAX_VORBIS_HEAD {
            return Ok(None);
        }
    }
    // ...then on to the first audio page's end, which gives the timeline's start.
    let mut start = vorbis_start(buf);
    while start
        .as_ref()
        .is_some_and(|s| s.headers.is_some() && s.first_audio.is_none())
        && buf.len() <= MAX_VORBIS_HEAD
    {
        let Some(b) = stream.next_chunk().await? else {
            break;
        };
        buf.extend_from_slice(&b);
        start = vorbis_start(buf);
    }
    let Some(VorbisStart {
        timeline,
        headers: Some((ident, setup)),
        first_audio,
    }) = start
    else {
        return Ok(None);
    };
    let (audio_start, base) = first_audio.unwrap_or((buf.len() as u64, 0));
    Ok(Some(VorbisHead {
        ident,
        setup,
        serial: timeline.serial,
        rate: timeline.rate,
        base,
        audio_start,
        total_ms: None,
        length_read: false,
    }))
}

/// What reading an Ogg Vorbis stream's length needs: its serial, its sample rate and where its
/// timeline starts ([`VorbisHead::base`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OggTimeline {
    pub serial: u32,
    pub rate: u32,
    pub base: u64,
}

/// The start of an Ogg Vorbis file, as far as it was read ([`vorbis_start`]).
pub(crate) struct VorbisStart {
    /// The first stream's serial and rate, and its timeline's start (0 until `first_audio`).
    pub timeline: OggTimeline,
    /// The identification and setup headers, once both are in.
    pub headers: Option<(Vec<u8>, Vec<u8>)>,
    /// Where the first audio page starts and [`VorbisHead::base`], once that page is in.
    pub first_audio: Option<(u64, u64)>,
}

/// The header of the Ogg page at `at` in `b`: flags, granule position, serial and where its
/// body starts; `None` without a whole page header there.
pub(super) fn ogg_page_head(b: &[u8], at: usize) -> Option<(u8, u64, u32, usize)> {
    let h = b.get(at..at + 27)?;
    if &h[..4] != b"OggS" {
        return None;
    }
    let granule = u64::from_le_bytes(h[6..14].try_into().ok()?);
    let serial = u32::from_le_bytes(h[14..18].try_into().ok()?);
    Some((h[5], granule, serial, at + 27 + usize::from(h[26])))
}

/// The first Vorbis stream at the start of `buf`: its serial and rate, its headers and, once its
/// first audio page is in, where that page starts and the timeline's start
/// ([`VorbisHead::base`]). A chained file's next link (a stream beginning after this one's
/// audio) is left out. `None` before the identification header is in.
pub(crate) fn vorbis_start(buf: &[u8]) -> Option<VorbisStart> {
    use rl_media::vorbis::{VorbisDecoder, is_header, read_info};
    let pages = || (0..buf.len()).filter(|&i| buf[i..].starts_with(b"OggS"));
    // The stream: the first page that begins a Vorbis one.
    let serial = pages().find_map(|i| {
        let (flags, _, serial, body) = ogg_page_head(buf, i)?;
        (flags & 0x02 != 0 && buf.get(body..body + 7) == Some(b"\x01vorbis")).then_some(serial)
    })?;
    // Its first audio page: a granule position past 0 (header pages have 0; -1 is a page on
    // which no packet ends).
    let audio = pages().find(|&i| {
        ogg_page_head(buf, i).is_some_and(|(_, g, s, _)| s == serial && g != 0 && g != u64::MAX)
    });
    let end = audio
        .and_then(|a| {
            pages().find(|&i| i > a && ogg_page_head(buf, i).is_some_and(|(f, ..)| f & 0x02 != 0))
        })
        .unwrap_or(buf.len());
    let mut reader = OggReader::vorbis();
    reader.feed(&buf[..end]);
    let mut headers: Vec<Vec<u8>> = Vec::new();
    let mut packets = Vec::new();
    let mut granule = None;
    while let Some((p, g)) = reader.next_packet_with_granule() {
        if headers.len() < 3 {
            if is_header(&p) {
                headers.push(p);
            }
            continue;
        }
        packets.push(p);
        if g.is_some() {
            granule = g;
            break;
        }
    }
    let rate = read_info(headers.first()?).ok()?.rate;
    let mut start = VorbisStart {
        timeline: OggTimeline {
            serial,
            rate,
            base: 0,
        },
        headers: None,
        first_audio: None,
    };
    if headers.len() < 3 {
        return Some(start);
    }
    let setup = headers.pop()?;
    let ident = headers.swap_remove(0);
    if let (Some(at), Some(g), Ok(mut d)) = (audio, granule, VorbisDecoder::new(&ident, &setup)) {
        // The first audio page's granule position counts the samples up to its end: less what
        // its packets decode to, it is where the timeline starts.
        let channels = usize::from(d.info().channels).max(1);
        let mut out = Vec::new();
        let mut decoded = 0u64;
        for p in &packets {
            out.clear();
            if d.decode(p, &mut out).is_ok() {
                decoded += (out.len() / channels) as u64;
            }
        }
        let base = g.saturating_sub(decoded);
        start.first_audio = Some((at as u64, base));
        start.timeline.base = base;
    }
    start.headers = Some((ident, setup));
    Some(start)
}

/// Bytes read from an Ogg file's end for its length (a page is at most ~64 KB).
pub(super) const OGG_TAIL: u64 = 64 * 1024;

/// The length of an Ogg Vorbis file of `size` bytes, from its end ([`ogg_length_ms`]).
pub(crate) async fn ogg_tail_length(
    downloader: &Downloader,
    url: &StreamUrl,
    size: u64,
    timeline: OggTimeline,
) -> Option<u64> {
    let last = size.checked_sub(1)?;
    let tail = fetch_range(downloader, url, size.saturating_sub(OGG_TAIL), last)
        .await
        .ok()?;
    ogg_length_ms(&tail, timeline)
}

/// The length an Ogg stream's end gives: the granule position of the last page of stream
/// `t.serial` in `tail` (the file's last bytes), from `t.base`, over `t.rate`. `None` when the
/// file ends with another stream (a chained file's next link, whose length is not the file's)
/// or no page gives one. Untrusted: any value is taken without overflow.
pub(crate) fn ogg_length_ms(tail: &[u8], t: OggTimeline) -> Option<u64> {
    let mut end = tail.len();
    while let Some(at) = tail[..end].windows(4).rposition(|w| w == b"OggS") {
        end = at;
        let Some(page) = tail.get(at..at + 18) else {
            continue;
        };
        if page[14..18] != t.serial.to_le_bytes() {
            return None;
        }
        let granule = u64::from_le_bytes(page[6..14].try_into().ok()?);
        // A page on which no packet ends, or one not past the start: an earlier page tells.
        if granule == u64::MAX || granule <= t.base {
            continue;
        }
        return Some((granule - t.base).saturating_mul(1000) / u64::from(t.rate.max(1)));
    }
    None
}

/// Most bytes accepted for one HLS playlist, init or media segment.
pub(super) const MAX_HLS_FILE: usize = 32 * 1024 * 1024;
