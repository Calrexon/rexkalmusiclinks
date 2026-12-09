//! Plain HTTP audio (Lavalink's `http` source): a link to an audio file or an internet radio
//! stream. [`probe`] looks at the first bytes to learn what it is (no trust in the extension or
//! the `Content-Type`), follows a radio playlist (`.pls`, `.m3u`) to the stream in it, and reads
//! the title and, for files, the length.
//!
//! Formats: MP3, AAC (ADTS), Ogg Opus, Ogg Vorbis, WebM/Opus, MP4/AAC, WAV (PCM) and FLAC files, radio
//! streams in MP3, AAC, Ogg Opus or Ogg Vorbis, and HLS playlists (live or finished) with
//! MPEG-TS or AAC segments. Not: Ogg FLAC, encrypted or fMP4 HLS (said so in the error).
//!
//! Every request goes through the given downloader; with `public_only` it only reaches public
//! addresses ([`crate::guard`]).

use std::sync::Arc;
use std::time::Duration;

use hyper::Uri;
use rl_media::adts;

use crate::download::Downloader;
use crate::source::{Container, NetworkSource, SourceEvent, StreamUrl};

/// What a link is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// The audio url (a playlist's entry if the link was a playlist).
    pub url: String,
    pub container: Container,
    /// An endless stream (radio): no length, not seekable.
    pub live: bool,
    /// The station (`icy-name`) or the file name.
    pub title: String,
    /// File size if the server said it.
    pub size: Option<u64>,
    /// Length of a file, when the format tells it.
    pub duration_ms: Option<u64>,
}

/// Bytes looked at to recognise the format.
const SNIFF: usize = 16 * 1024;
/// Playlists followed one after another at most.
const MAX_PLAYLIST_DEPTH: usize = 3;
/// Longest wait for a file's header (its length).
const HEADER_WAIT: Duration = Duration::from_secs(10);

/// Probes `url` for loading: what it is, its title and (for a file) its length. `Err`: not
/// playable (with the reason).
pub async fn probe(downloader: &Downloader, url: &str) -> Result<Probe, String> {
    probe_with(downloader, url, true).await
}

/// Probes `url` for playing: the same, without reading a file's length (one request less).
pub async fn probe_for_play(downloader: &Downloader, url: &str) -> Result<Probe, String> {
    probe_with(downloader, url, false).await
}

async fn probe_with(downloader: &Downloader, url: &str, length: bool) -> Result<Probe, String> {
    let mut url = url.to_owned();
    for _ in 0..=MAX_PLAYLIST_DEPTH {
        let uri: Uri = url.parse().map_err(|_| format!("invalid url: {url}"))?;
        if downloader.is_local() {
            // Only files inside its folder (checked by the downloader on every open).
            downloader.local_file(&uri)?;
        } else {
            crate::guard::check_uri(&uri).or_else(|e| {
                // Private addresses are refused by the downloader itself when it is guarded.
                if downloader.config().public_only {
                    Err(e)
                } else {
                    Ok(())
                }
            })?;
        }
        let mut stream = downloader.stream(uri.clone(), 0);
        let mut head = Vec::new();
        while head.len() < SNIFF {
            match tokio::time::timeout(HEADER_WAIT, stream.next_chunk()).await {
                Ok(Some(Ok(b))) => head.extend_from_slice(&b),
                Ok(Some(Err(e))) => return Err(e.to_string()),
                Ok(None) => break,
                Err(_) => return Err("the server sent nothing for 10 s".into()),
            }
        }
        if head.is_empty() {
            return Err("the server sent no data".into());
        }
        let headers = stream.headers().unwrap_or_default();
        let size = stream.total();
        drop(stream);
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let content_type = header("content-type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let icy = header("icy-name");
        // A radio sends no length (or says it is a radio); a file has a Content-Length.
        let streamy = size.is_none() || icy.is_some() || header("icy-metaint").is_some();

        if let Some(next) = playlist_entry(&head, &content_type) {
            url = absolute(&next)?;
            continue;
        }
        let container = sniff(&head, &content_type)?;
        if container == Container::Live {
            return hls_probe(downloader, url).await;
        }
        let mut container = container;
        if container == Container::Ogg {
            // Vorbis and FLAC in Ogg are recognised by the first page; say so at load time.
            let mut r = rl_media::ogg::OggReader::new();
            r.feed(&head);
            match r.unsupported() {
                Some("Ogg Vorbis") => container = Container::Vorbis,
                Some(what) => return Err(format!("{what} is not supported (Ogg Opus or Vorbis)")),
                None => {}
            }
        }
        // WebM and MP4 need range requests (their index): never read as a live stream.
        let live = streamy
            && matches!(
                container,
                Container::Mp3 | Container::Adts | Container::Ogg | Container::Vorbis
            );
        let title = icy.unwrap_or_else(|| file_title(&url));
        let size = if live { None } else { size };
        let duration_ms = if live || !length {
            None
        } else if container == Container::Vorbis {
            vorbis_duration(downloader, &url, &head, size).await
        } else {
            file_duration(downloader, &url, container, size).await
        };
        return Ok(Probe {
            url,
            container,
            live,
            title,
            size,
            duration_ms,
        });
    }
    Err("too many playlists inside each other".into())
}

/// An HLS playlist: a live stream unless its (media) playlist is finished, then a file with the
/// summed length. Every playlist is read with the same (guarded) downloader.
async fn hls_probe(downloader: &Downloader, url: String) -> Result<Probe, String> {
    let stream =
        crate::source::StreamUrl::fixed(url.parse().map_err(|_| format!("invalid url: {url}"))?);
    let (_, media) = crate::source::live_media_url(downloader, &stream).await?;
    let text = crate::source::fetch_all(downloader, media.clone()).await?;
    let text = String::from_utf8(text).map_err(|_| "HLS playlist is not text")?;
    let list = crate::hls::parse(&text, &media)?;
    if list.init.is_some() {
        return Err("HLS with fMP4 segments is not supported (MPEG-TS or AAC only)".into());
    }
    let duration: u64 = list.segments.iter().map(|s| s.duration_ms).sum();
    Ok(Probe {
        title: file_title(&url),
        url,
        container: Container::Live,
        live: !list.ended,
        size: None,
        duration_ms: list.ended.then_some(duration),
    })
}

/// The container from the first bytes; an error names what it is if we cannot play it.
pub fn sniff(head: &[u8], content_type: &str) -> Result<Container, String> {
    let text_start = head
        .iter()
        .position(|b| !b.is_ascii_whitespace() && *b != 0xEF && *b != 0xBB && *b != 0xBF)
        .map_or(&[][..], |i| &head[i..]);
    if text_start.starts_with(b"#EXTM3U") && contains(head, b"#EXT-X-") {
        return Ok(Container::Live);
    }
    if head.starts_with(b"OggS") {
        return Ok(Container::Ogg);
    }
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Ok(Container::Webm);
    }
    if head.get(4..8) == Some(b"ftyp") {
        return Ok(Container::Mp4);
    }
    if head.starts_with(b"fLaC") {
        return Ok(Container::Flac);
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE") {
        // The encoding is checked here so a load says it (ADPCM, µ-law… are not played).
        rl_media::wav::parse_header(head)?;
        return Ok(Container::Wav);
    }
    if head.starts_with(b"RF64") {
        return Err("RF64 WAV is not supported".into());
    }
    if head.starts_with(b"ID3") {
        // What follows the tag decides (an ID3 tag is also put in front of AAC and FLAC).
        let tag = id3_len(head);
        return match head.get(tag..) {
            Some(rest) if rest.starts_with(b"fLaC") => {
                Err("FLAC with an ID3 tag in front is not supported".into())
            }
            Some(rest) if rest.len() >= 1024 => match sniff(rest, content_type) {
                Ok(Container::Adts) => Ok(Container::Adts),
                _ => Ok(Container::Mp3),
            },
            // The tag goes past what was read (a large picture): MP3, as before.
            _ => Ok(Container::Mp3),
        };
    }
    // Two ADTS headers in a row, or MPEG audio frames the MP3 reader accepts: a random `FF Ex`
    // pair (inside a JPEG, say) is not enough.
    if let Some(i) = (0..head.len().min(4096)).find(|&i| adts::is_header(&head[i..])) {
        let h = &head[i..];
        let length =
            (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
        if h.len() < length + 7 || adts::is_header(&h[length..]) {
            return Ok(Container::Adts);
        }
    }
    if is_mp3(head) {
        return Ok(Container::Mp3);
    }
    if content_type.starts_with("text/html") || text_start.starts_with(b"<") {
        return Err("the link is a web page, not an audio file or stream".into());
    }
    Err(format!(
        "unknown audio format{}",
        if content_type.is_empty() {
            String::new()
        } else {
            format!(" ({content_type})")
        }
    ))
}

/// Length of an ID3v2 tag at the start of `head` (header, body and footer); `usize::MAX` when
/// fewer than 10 bytes are there.
pub(crate) fn id3_len(head: &[u8]) -> usize {
    let Some(h) = head.get(..10) else {
        return usize::MAX;
    };
    let size = h[6..10]
        .iter()
        .fold(0usize, |a, &b| (a << 7) | usize::from(b & 0x7F));
    10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 }
}

/// The MP3 frame reader finds frames in `head` (it checks that frames follow one another).
fn is_mp3(head: &[u8]) -> bool {
    let mut r = rl_media::mp3::FrameReader::new();
    r.feed(head);
    let mut n = 0;
    while let Ok(Some(_)) = r.next_frame() {
        n += 1;
        if n >= 2 {
            return true;
        }
    }
    false
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The first stream url of a radio playlist (`.pls`, or an `.m3u` that is a list of urls, not
/// HLS).
pub fn playlist_entry(head: &[u8], content_type: &str) -> Option<String> {
    let text = std::str::from_utf8(head).ok()?;
    let t = text.trim_start_matches('\u{feff}').trim_start();
    let pls = t.to_ascii_lowercase().starts_with("[playlist]")
        || content_type.contains("scpls")
        || content_type.contains("x-scpls");
    if pls {
        return t.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            let k = k.trim().to_ascii_lowercase();
            (k.starts_with("file") && is_http(v.trim())).then(|| v.trim().to_owned())
        });
    }
    let m3u = (t.starts_with("#EXTM3U") && !t.contains("#EXT-X-"))
        || content_type.contains("mpegurl")
        || t.lines().next().is_some_and(|l| is_http(l.trim()));
    if m3u && !t.contains("#EXT-X-") {
        return t
            .lines()
            .map(str::trim)
            .find(|l| !l.starts_with('#') && is_http(l))
            .map(str::to_owned);
    }
    None
}

fn is_http(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// A playlist entry must be a full http(s) url.
fn absolute(next: &str) -> Result<String, String> {
    if is_http(next) {
        return Ok(next.to_owned());
    }
    Err(format!("playlist entry is not an http url: {next}"))
}

/// The file name of the url, without extension and with `%xx` decoded; the host if there is none.
pub fn file_title(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let last = no_query.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(last);
    let name = decoded
        .rsplit_once('.')
        .map_or(decoded.as_str(), |(n, _)| n)
        .trim();
    if !name.is_empty() {
        return name.to_owned();
    }
    url.parse::<Uri>()
        .ok()
        .and_then(|u| u.host().map(str::to_owned))
        .unwrap_or_else(|| "Unknown title".into())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A file's length from its header (WebM, MP4, MP3); `None` for the others or on a timeout.
async fn file_duration(
    downloader: &Downloader,
    url: &str,
    container: Container,
    size: Option<u64>,
) -> Option<u64> {
    if !matches!(
        container,
        Container::Webm | Container::Mp4 | Container::Mp3 | Container::Wav | Container::Flac
    ) {
        return None;
    }
    let uri: Uri = url.parse().ok()?;
    let mut source = NetworkSource::open(
        downloader.clone(),
        StreamUrl::fixed(uri),
        container,
        0,
        None,
        size,
    );
    let wait = async {
        while let Some(e) = source.next_event().await {
            match e {
                SourceEvent::Info(i) => return i.duration_ms(),
                SourceEvent::Frame { .. } => {}
                SourceEvent::Finished | SourceEvent::Error(_) => return None,
            }
        }
        None
    };
    tokio::time::timeout(HEADER_WAIT, wait).await.ok().flatten()
}

/// An Ogg Vorbis file's length, from its end (as the player reads it: `source::ogg_tail_length`),
/// with the serial, rate and timeline's start found in `head`. A file whose first audio page is
/// past `head` is taken to start at 0, as files encoded from their start do.
async fn vorbis_duration(
    downloader: &Downloader,
    url: &str,
    head: &[u8],
    size: Option<u64>,
) -> Option<u64> {
    let start = crate::source::vorbis_start(head)?;
    let url = stream_url(url).ok()?;
    let length = crate::source::ogg_tail_length(downloader, &url, size?, start.timeline);
    tokio::time::timeout(HEADER_WAIT, length)
        .await
        .ok()
        .flatten()
}

/// A url that never changes (plain HTTP has no expiry).
pub fn stream_url(url: &str) -> Result<Arc<StreamUrl>, String> {
    Ok(StreamUrl::fixed(
        url.parse().map_err(|_| format!("invalid url: {url}"))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ogg_length_from_the_last_page() {
        use crate::source::{OggTimeline, ogg_length_ms};
        let page = |granule: u64, serial: u32| {
            let mut p = b"junkOggS\0\x04".to_vec();
            p.extend_from_slice(&granule.to_le_bytes());
            p.extend_from_slice(&serial.to_le_bytes());
            p.extend_from_slice(&[0; 12]);
            p
        };
        let t = OggTimeline {
            serial: 7,
            rate: 44_100,
            base: 0,
        };
        assert_eq!(ogg_length_ms(&page(88_200, 7), t), Some(2_000));
        // A crafted granule does not overflow.
        assert!(ogg_length_ms(&page(u64::MAX - 1, 7), t).is_some());
        assert_eq!(ogg_length_ms(&page(u64::MAX, 7), t), None);
        assert_eq!(ogg_length_ms(b"no pages", t), None);
        // Pages on which no packet ends, or not past the start, are passed over; the
        // timeline's start is taken off.
        let mut more = page(88_200, 7);
        more.extend(page(u64::MAX, 7));
        more.extend(page(0, 7));
        assert_eq!(ogg_length_ms(&more, t), Some(2_000));
        assert_eq!(
            ogg_length_ms(&more, OggTimeline { base: 44_100, ..t }),
            Some(1_000)
        );
        // A file ending with another stream (a chained file's next link): unknown.
        let mut chained = page(88_200, 7);
        chained.extend(page(1_000, 8));
        assert_eq!(ogg_length_ms(&chained, t), None);
        assert_eq!(id3_len(b"ID3\x04\0\x10\0\0\x01\0"), 10 + 128 + 10);
    }

    #[test]
    fn formats() {
        assert_eq!(sniff(b"ID3\x04\x00", ""), Ok(Container::Mp3));
        let mp3 = include_bytes!("../../rl-media/tests/data/mp3-sine.mp3");
        let start = mp3
            .windows(2)
            .position(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0)
            .unwrap();
        assert_eq!(sniff(&mp3[start..start + 8192], ""), Ok(Container::Mp3));
        assert_eq!(
            sniff(&[0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC], ""),
            Ok(Container::Adts)
        );
        // A JPEG starts with FF D8 FF E0: not audio.
        assert!(
            sniff(
                b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00",
                "image/jpeg"
            )
            .is_err()
        );
        assert_eq!(sniff(b"OggS\x00\x02", ""), Ok(Container::Ogg));
        assert_eq!(sniff(&[0x1A, 0x45, 0xDF, 0xA3, 1], ""), Ok(Container::Webm));
        assert_eq!(sniff(b"\x00\x00\x00\x20ftypM4A ", ""), Ok(Container::Mp4));
        assert_eq!(
            sniff(b"#EXTM3U\n#EXT-X-VERSION:3\n", ""),
            Ok(Container::Live)
        );
        assert_eq!(sniff(b"fLaC", ""), Ok(Container::Flac));
        // A WAV header cut before its data: not decided yet, so a WAV.
        assert_eq!(
            sniff(b"RIFF\x00\x00\x00\x00WAVEfmt ", ""),
            Ok(Container::Wav)
        );
        assert!(
            sniff(b"<!doctype html>", "text/html")
                .unwrap_err()
                .contains("web page")
        );
    }

    #[test]
    fn radio_playlists() {
        let pls = b"[playlist]\nNumberOfEntries=2\nFile1=https://radio.example/stream.mp3\nFile2=http://b/x\n";
        assert_eq!(
            playlist_entry(pls, "audio/x-scpls").as_deref(),
            Some("https://radio.example/stream.mp3")
        );
        let m3u = b"#EXTM3U\n#EXTINF:-1,Radio\nhttp://radio.example:8000/live\n";
        assert_eq!(
            playlist_entry(m3u, "audio/x-mpegurl").as_deref(),
            Some("http://radio.example:8000/live")
        );
        let hls = b"#EXTM3U\n#EXT-X-TARGETDURATION:6\nseg0.ts\n";
        assert_eq!(playlist_entry(hls, "application/vnd.apple.mpegurl"), None);
        assert_eq!(playlist_entry(b"ID3\x04", "audio/mpeg"), None);
    }

    #[test]
    fn titles() {
        assert_eq!(
            file_title("https://x.example/music/My%20Song.mp3?x=1"),
            "My Song"
        );
        assert_eq!(file_title("https://radio.example/"), "radio.example");
        assert_eq!(file_title("http://radio.example:8000/live"), "live");
        assert_eq!(file_title("https://x.example/%é%2.mp3"), "%é%2");
        assert_eq!(file_title("https://x.example/%C5%9Fark%C4%B1.ogg"), "şarkı");
    }
}
