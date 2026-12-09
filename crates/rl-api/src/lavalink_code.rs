//! Lavalink's binary `encoded` track format. Reading it lets tracks a bot stored while it used
//! Lavalink play here; writing it (`track_encoding = "lavalink"`) gives out codes a Lavalink node
//! decodes too, so one bot can use both kinds of node.
//!
//! The format (Lavaplayer's `MessageOutput` and Java's `DataOutput`, all big-endian):
//! - a 4-byte header: the message size in the low 30 bits, flags in the top 2 (bit 30: the
//!   message starts with a version byte);
//! - version (1, 2 or 3), then `title`, `author` (UTF), `length` (i64, ms), `identifier` (UTF),
//!   `isStream` (bool); version 2 adds a nullable `uri`, version 3 nullable `artworkUrl` and `isrc`
//!   (a nullable text is a bool, then the text if it is true);
//! - `sourceName` (UTF), then source-specific fields and the position (i64).
//!
//! Source-specific fields, as Lavalink 4.2.2 with LavaSrc 4.8.3 writes them: none for YouTube,
//! SoundCloud, Bandcamp and Twitch; the container probe's name (UTF, parameters after `|`) for
//! http and local files; for LavaSrc's Spotify, Deezer and Apple Music five nullable texts (album
//! name, album url, artist url, artist artwork url, preview url) and an `isPreview` bool.
//!
//! A UTF field is a u16 byte length and Java's "modified UTF-8": NUL is `C0 80` and characters
//! outside the BMP are two 3-byte surrogates.
//!
//! Only sources RezaletLink can play are accepted, and each identifier and url is checked as
//! strictly as in our own codes.

use rl_youtube::source::Container;

use crate::track::{SourceName, Track, is_valid_id};

/// Message header flag: the message starts with a version byte.
const VERSIONED: u32 = 1;

/// The name of Lavaplayer's container probe for a container (the name an http or local track's
/// code carries; HLS playlists go through the m3u probe).
fn probe_name(c: Container) -> &'static str {
    match c {
        Container::Mp3 => "mp3",
        Container::Adts => "adts",
        Container::Ogg | Container::Vorbis => "ogg",
        Container::Wav => "wav",
        Container::Flac => "flac",
        Container::Mp4 => "mp4",
        Container::Webm => "matroska/webm",
        Container::Hls | Container::Live => "m3u|hls-outer",
    }
}

/// The container for a probe name in a Lavalink code (`None`: one we do not tell apart).
fn probe_container(name: &str) -> Option<Container> {
    Some(match name.split('|').next().unwrap_or("") {
        "mp3" => Container::Mp3,
        "adts" => Container::Adts,
        "ogg" => Container::Ogg,
        "wav" => Container::Wav,
        "flac" => Container::Flac,
        "mp4" => Container::Mp4,
        "matroska/webm" => Container::Webm,
        "m3u" => Container::Live,
        _ => return None,
    })
}

/// Writes Lavaplayer's `DataOutput` fields.
struct Writer {
    b: Vec<u8>,
}

impl Writer {
    /// A UTF field; `None` if the text is longer than its u16 length allows.
    fn utf(&mut self, s: &str) -> Option<()> {
        let mut enc = Vec::with_capacity(s.len());
        for u in s.encode_utf16() {
            match u {
                1..=0x7F => enc.push(u as u8),
                0 | 0x80..=0x7FF => {
                    enc.push(0xC0 | (u >> 6) as u8);
                    enc.push(0x80 | (u & 0x3F) as u8);
                }
                _ => {
                    enc.push(0xE0 | (u >> 12) as u8);
                    enc.push(0x80 | ((u >> 6) & 0x3F) as u8);
                    enc.push(0x80 | (u & 0x3F) as u8);
                }
            }
        }
        self.b
            .extend_from_slice(&u16::try_from(enc.len()).ok()?.to_be_bytes());
        self.b.extend_from_slice(&enc);
        Some(())
    }

    fn nullable(&mut self, s: Option<&str>) -> Option<()> {
        self.b.push(u8::from(s.is_some()));
        s.map_or(Some(()), |s| self.utf(s))
    }

    fn raw(&mut self, b: &[u8]) {
        self.b.extend_from_slice(b);
    }

    /// The header and standard padded base64, as Lavalink gives it out.
    fn finish(self) -> String {
        let header = (self.b.len() as u32) | (VERSIONED << 30);
        let mut all = header.to_be_bytes().to_vec();
        all.extend_from_slice(&self.b);
        let mut s: String = crate::track::base64url_encode(&all)
            .chars()
            .map(|c| match c {
                '-' => '+',
                '_' => '/',
                c => c,
            })
            .collect();
        while s.len() % 4 != 0 {
            s.push('=');
        }
        s
    }
}

/// Our track -> a Lavalink code (version 3, position 0) that Lavalink decodes to the same track.
/// `None` where Lavalink has no such track: a plugin's track, an http or local file whose
/// container is not known, a text too long for the format.
pub(crate) fn encode(t: &Track) -> Option<String> {
    let url = t.url();
    // Lavaplayer's identifier: the id where the source has one, the page or file otherwise.
    let identifier = match t.source {
        // SoundCloud: an old-style id; Lavaplayer finds the stream from the uri.
        SourceName::YouTube
        | SourceName::Spotify
        | SourceName::Deezer
        | SourceName::AppleMusic
        | SourceName::SoundCloud => t.id.as_str(),
        SourceName::Bandcamp | SourceName::Twitch | SourceName::Http | SourceName::Local => {
            url.as_str()
        }
        SourceName::Plugin => return None,
    };
    if identifier.is_empty() || url.is_empty() {
        return None;
    }
    let mut w = Writer { b: vec![3] };
    w.utf(&t.title)?;
    w.utf(&t.author)?;
    // Lavaplayer's unknown length (streams) is i64::MAX.
    let length = if t.live {
        i64::MAX
    } else {
        i64::try_from(t.duration_ms).ok()?
    };
    w.raw(&length.to_be_bytes());
    w.utf(identifier)?;
    w.raw(&[u8::from(t.live)]);
    w.nullable(Some(&url))?;
    w.nullable(t.artwork_url.as_deref())?;
    w.nullable(t.isrc.as_deref())?;
    w.utf(t.source_name())?;
    match t.source {
        SourceName::Http | SourceName::Local => w.utf(probe_name(t.container?))?,
        // LavaSrc's album and artist fields are not known here: all null, not a preview.
        SourceName::Spotify | SourceName::Deezer | SourceName::AppleMusic => w.raw(&[0; 6]),
        _ => {}
    }
    w.raw(&0i64.to_be_bytes());
    Some(w.finish())
}

struct Reader<'a> {
    b: &'a [u8],
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        if self.b.len() < n {
            return Err("Lavalink track code is cut short".into());
        }
        let (head, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, String> {
        Ok(self.u8()? != 0)
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i64(&mut self) -> Result<i64, String> {
        let b = self.take(8)?;
        Ok(i64::from_be_bytes(b.try_into().expect("8 bytes")))
    }

    fn utf(&mut self) -> Result<String, String> {
        let b = self.take(2)?;
        let n = usize::from(u16::from_be_bytes([b[0], b[1]]));
        modified_utf8(self.take(n)?)
    }

    fn nullable_utf(&mut self) -> Result<Option<String>, String> {
        if self.bool()? {
            self.utf().map(Some)
        } else {
            Ok(None)
        }
    }
}

/// Java's modified UTF-8 → `String`.
fn modified_utf8(b: &[u8]) -> Result<String, String> {
    let bad = || "Lavalink track code has invalid text".to_owned();
    let mut units: Vec<u16> = Vec::with_capacity(b.len());
    let mut i = 0;
    let cont = |i: usize| match b.get(i) {
        Some(&c) if c & 0xC0 == 0x80 => Ok(u16::from(c & 0x3F)),
        _ => Err(bad()),
    };
    while i < b.len() {
        let c = b[i];
        if c & 0x80 == 0 {
            units.push(u16::from(c));
            i += 1;
        } else if c & 0xE0 == 0xC0 {
            units.push((u16::from(c & 0x1F) << 6) | cont(i + 1)?);
            i += 2;
        } else if c & 0xF0 == 0xE0 {
            units.push((u16::from(c & 0x0F) << 12) | (cont(i + 1)? << 6) | cont(i + 2)?);
            i += 3;
        } else {
            return Err(bad());
        }
    }
    String::from_utf16(&units).map_err(|_| bad())
}

/// Standard or url-safe base64, with or without padding.
fn base64(text: &str) -> Option<Vec<u8>> {
    let s: String = text
        .trim()
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    crate::track::base64url_decode(&s)
}

/// A Lavalink track code → our track.
pub(crate) fn decode(text: &str) -> Result<Track, String> {
    let bytes = base64(text).ok_or("corrupt Lavalink track code (base64)")?;
    let mut r = Reader { b: &bytes };
    let header = r.u32()?;
    let size = (header & 0x3FFF_FFFF) as usize;
    let flags = header >> 30;
    if size > r.b.len() {
        return Err("Lavalink track code is cut short".into());
    }
    r.b = &r.b[..size];
    let version = if flags & VERSIONED != 0 { r.u8()? } else { 1 };
    if !(1..=3).contains(&version) {
        return Err(format!(
            "Lavalink track code version {version} is not known"
        ));
    }
    let title = r.utf()?;
    let author = r.utf()?;
    let length = r.i64()?;
    let identifier = r.utf()?;
    let live = r.bool()?;
    let uri = if version >= 2 {
        r.nullable_utf()?
    } else {
        None
    };
    let (artwork_url, isrc) = if version >= 3 {
        (r.nullable_utf()?, r.nullable_utf()?)
    } else {
        (None, None)
    };
    let source_name = r.utf()?;
    // http and local files: the container probe follows the source name.
    let container = match source_name.as_str() {
        "http" | "local" => r.utf().ok().as_deref().and_then(probe_container),
        _ => None,
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // Where the source has a page, the code's uri (or, in version 1, the identifier) is that page.
    let page = uri.clone().unwrap_or_else(|| identifier.clone());
    let (source, id, uri) = match source_name.as_str() {
        "youtube" if is_valid_id(&identifier) => (SourceName::YouTube, identifier, None),
        "spotify" if rl_sources::identifier::is_valid_id(&identifier) => {
            (SourceName::Spotify, identifier, None)
        }
        "deezer" if digits(&identifier) => (SourceName::Deezer, identifier, None),
        "applemusic" if digits(&identifier) => (SourceName::AppleMusic, identifier, None),
        "soundcloud" => {
            let permalink = match rl_sources::soundcloud::identify(&page) {
                Some(rl_sources::soundcloud::Target::Url(u))
                    if u.starts_with("https://soundcloud.com/") =>
                {
                    u
                }
                _ => return Err("invalid SoundCloud track in Lavalink track code".into()),
            };
            // Lavaplayer's identifier is a media url holding `soundcloud:tracks:<id>`.
            let id = identifier
                .split("soundcloud:tracks:")
                .nth(1)
                .map(|s| {
                    s.chars()
                        .take_while(char::is_ascii_digit)
                        .collect::<String>()
                })
                .filter(|s| !s.is_empty())
                .unwrap_or(identifier);
            (SourceName::SoundCloud, id, Some(permalink))
        }
        "bandcamp" => match rl_sources::bandcamp::identify(&page) {
            Some(rl_sources::bandcamp::Target::Url(u)) if u.contains(".bandcamp.com/track/") => {
                (SourceName::Bandcamp, identifier, Some(u))
            }
            _ => return Err("invalid Bandcamp track in Lavalink track code".into()),
        },
        "twitch" => {
            let channel = rl_sources::twitch::identify(&page)
                .ok_or("invalid Twitch channel in Lavalink track code")?;
            let name = channel
                .trim_start_matches("https://www.twitch.tv/")
                .to_owned();
            (SourceName::Twitch, name, Some(channel))
        }
        "http" if page.starts_with("http://") || page.starts_with("https://") => {
            (SourceName::Http, page.clone(), Some(page))
        }
        "local" if crate::track::is_local_path(&page) => {
            (SourceName::Local, page.clone(), Some(page))
        }
        "youtube" | "spotify" | "deezer" | "applemusic" | "http" | "local" => {
            return Err(format!(
                "invalid {source_name} identifier in Lavalink track code"
            ));
        }
        other => {
            return Err(format!(
                "Lavalink tracks from the \"{other}\" source cannot be played by RezaletLink"
            ));
        }
    };
    Ok(Track {
        source,
        id,
        title,
        author,
        duration_ms: if live {
            0
        } else {
            u64::try_from(length).unwrap_or(0)
        },
        live,
        artwork_url,
        isrc,
        uri,
        container,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Codes a real Lavalink 4.2.2 gave out.
    const BANDCAMP: &str = "QAAAqgMABlN3ZWRlbgAEQzQxOAAAAAAAA0nMACZodHRwczovL2M0MTguYmFuZGNhbXAuY29tL3RyYWNrL3N3ZWRlbgABACZodHRwczovL2M0MTguYmFuZGNhbXAuY29tL3RyYWNrL3N3ZWRlbgEAK2h0dHBzOi8vZjQuYmNiaXRzLmNvbS9pbWcvYTMzOTAyNTc5MjdfMS5wbmcAAAhiYW5kY2FtcAAAAAAAAAAA";
    const HTTP: &str = "QAAAhwMADVVua25vd24gdGl0bGUADlVua25vd24gYXJ0aXN0AAAAAAAAC/AAImh0dHA6Ly8xMjcuMC4wLjE6ODc2NS9tcDMtc2luZS5tcDMAAQAiaHR0cDovLzEyNy4wLjAuMTo4NzY1L21wMy1zaW5lLm1wMwAAAARodHRwAANtcDMAAAAAAAAAAA==";
    /// The example in Lavalink's API docs: its size and version byte do not match its fields, and
    /// Lavalink 4.2.2 refuses it as well.
    const RICK: &str = "QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAADlJpY2tBc3RsZXlWRVZPAAAAAAADPCAAC2RRdzR3OVdnWGNRAAEAK2h0dHBzOi8vd3d3LnlvdXR1YmUuY29tL3dhdGNoP3Y9ZFF3NHc5V2dYY1EBADRodHRwczovL2kueXRpbWcuY29tL3ZpL2RRdzR3OVdnWGNRL21heHJlc2RlZmF1bHQuanBnAAAHeW91dHViZQAAAAAAAAAA";

    /// Writes a code the way Lavaplayer does (any fields, for the decoder's tests).
    struct TestWriter {
        b: Vec<u8>,
    }

    impl TestWriter {
        fn utf(&mut self, s: &str) -> &mut Self {
            let mut enc = Vec::new();
            for u in s.encode_utf16() {
                match u {
                    1..=0x7F => enc.push(u as u8),
                    0 | 0x80..=0x7FF => {
                        enc.push(0xC0 | (u >> 6) as u8);
                        enc.push(0x80 | (u & 0x3F) as u8);
                    }
                    _ => {
                        enc.push(0xE0 | (u >> 12) as u8);
                        enc.push(0x80 | ((u >> 6) & 0x3F) as u8);
                        enc.push(0x80 | (u & 0x3F) as u8);
                    }
                }
            }
            self.b.extend_from_slice(&(enc.len() as u16).to_be_bytes());
            self.b.extend_from_slice(&enc);
            self
        }
        fn nullable(&mut self, s: Option<&str>) -> &mut Self {
            match s {
                Some(s) => {
                    self.b.push(1);
                    self.utf(s)
                }
                None => {
                    self.b.push(0);
                    self
                }
            }
        }
        fn raw(&mut self, b: &[u8]) -> &mut Self {
            self.b.extend_from_slice(b);
            self
        }
        /// Header + base64, as `encodeTrack` gives it.
        fn finish(&self, versioned: bool) -> String {
            let header = (self.b.len() as u32) | if versioned { 1 << 30 } else { 0 };
            let mut all = header.to_be_bytes().to_vec();
            all.extend_from_slice(&self.b);
            let url = crate::track::base64url_encode(&all);
            let mut s: String = url
                .chars()
                .map(|c| match c {
                    '-' => '+',
                    '_' => '/',
                    c => c,
                })
                .collect();
            while s.len() % 4 != 0 {
                s.push('=');
            }
            s
        }
    }

    fn v3(
        identifier: &str,
        live: bool,
        uri: Option<&str>,
        isrc: Option<&str>,
        source: &str,
    ) -> TestWriter {
        let mut w = TestWriter { b: vec![3] };
        w.utf("Title 🎵")
            .utf("Artist")
            .raw(&200_000i64.to_be_bytes())
            .utf(identifier)
            .raw(&[u8::from(live)])
            .nullable(uri)
            .nullable(Some("https://img.example/a.jpg"))
            .nullable(isrc)
            .utf(source)
            // Source-specific fields and the position are skipped.
            .utf("extra")
            .raw(&0i64.to_be_bytes());
        w
    }

    #[test]
    fn codes_from_a_real_lavalink() {
        // Lavalink 4.2.2 (Lavaplayer 2.2.6), `loadtracks` of a Bandcamp track page.
        let t = decode(BANDCAMP).unwrap();
        assert_eq!(t.source, SourceName::Bandcamp);
        assert_eq!(t.title, "Sweden");
        assert_eq!(t.author, "C418");
        assert_eq!(t.duration_ms, 215_500);
        assert!(!t.live);
        assert_eq!(
            t.uri.as_deref(),
            Some("https://c418.bandcamp.com/track/sweden")
        );
        assert_eq!(
            t.artwork_url.as_deref(),
            Some("https://f4.bcbits.com/img/a3390257927_1.png")
        );
        assert_eq!(t.isrc, None);
        // An http file (its probe info "mp3" follows the source name).
        let t = decode(HTTP).unwrap();
        assert_eq!(t.source, SourceName::Http);
        assert_eq!(t.uri.as_deref(), Some("http://127.0.0.1:8765/mp3-sine.mp3"));
        assert_eq!(
            (t.title.as_str(), t.author.as_str()),
            ("Unknown title", "Unknown artist")
        );
        assert_eq!(t.duration_ms, 3056);
        // Through the public decoder too.
        assert_eq!(crate::track::decode(BANDCAMP).unwrap().title, "Sweden");
    }

    #[test]
    fn sources_and_versions() {
        let sp = v3(
            "4uLU6hMCjMI75M1A2tKUQC",
            false,
            Some("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"),
            Some("GBARL9300135"),
            "spotify",
        );
        let t = decode(&sp.finish(true)).unwrap();
        assert_eq!(
            (t.source, t.isrc.as_deref()),
            (SourceName::Spotify, Some("GBARL9300135"))
        );
        assert_eq!(t.title, "Title 🎵");

        let dz = decode(&v3("3135556", false, None, None, "deezer").finish(true)).unwrap();
        assert_eq!((dz.source, dz.id.as_str()), (SourceName::Deezer, "3135556"));

        let sc = v3(
            "O:https://api-v2.soundcloud.com/media/soundcloud:tracks:1234567/abc/stream/hls",
            false,
            Some("https://soundcloud.com/artist/song"),
            None,
            "soundcloud",
        );
        let t = decode(&sc.finish(true)).unwrap();
        assert_eq!(t.source, SourceName::SoundCloud);
        assert_eq!(t.id, "1234567");
        assert_eq!(t.uri.as_deref(), Some("https://soundcloud.com/artist/song"));

        let tw = v3(
            "https://www.twitch.tv/somechannel",
            true,
            Some("https://www.twitch.tv/somechannel"),
            None,
            "twitch",
        );
        let t = decode(&tw.finish(true)).unwrap();
        assert_eq!(
            (t.source, t.id.as_str(), t.live, t.duration_ms),
            (SourceName::Twitch, "somechannel", true, 0)
        );

        let http = v3(
            "https://radio.example/live.mp3",
            true,
            Some("https://radio.example/live.mp3"),
            None,
            "http",
        );
        let t = decode(&http.finish(true)).unwrap();
        assert_eq!(t.uri.as_deref(), Some("https://radio.example/live.mp3"));

        // Lavalink's local source (a path as identifier and uri; the probe info follows).
        let local = v3(
            "/srv/music/a song.mp3",
            false,
            Some("/srv/music/a song.mp3"),
            None,
            "local",
        );
        let t = decode(&local.finish(true)).unwrap();
        assert_eq!(t.source, SourceName::Local);
        assert_eq!(t.uri.as_deref(), Some("/srv/music/a song.mp3"));
        let win = v3(
            "C:/music/b.flac",
            false,
            Some("C:/music/b.flac"),
            None,
            "local",
        );
        assert_eq!(decode(&win.finish(true)).unwrap().id, "C:/music/b.flac");

        // Version 1 (no version byte, no uri): the identifier is the page.
        let mut v1 = TestWriter { b: Vec::new() };
        v1.utf("Old")
            .utf("A")
            .raw(&1000i64.to_be_bytes())
            .utf("dQw4w9WgXcQ")
            .raw(&[0])
            .utf("youtube");
        assert_eq!(decode(&v1.finish(false)).unwrap().id, "dQw4w9WgXcQ");
    }

    /// More codes from Lavalink 4.2.2 (youtube-source 1.18.2): a YouTube video and a live Twitch
    /// channel whose title has characters outside the BMP.
    const YOUTUBE: &str = "QAAA4QMARFJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAgKE9mZmljaWFsIFZpZGVvKSAoNEsgUmVtYXN0ZXIpAAtSaWNrIEFzdGxleQAAAAAAA0AIAAtkUXc0dzlXZ1hjUQABACtodHRwczovL3d3dy55b3V0dWJlLmNvbS93YXRjaD92PWRRdzR3OVdnWGNRAQA0aHR0cHM6Ly9pLnl0aW1nLmNvbS92aS9kUXc0dzlXZ1hjUS9tYXhyZXNkZWZhdWx0LmpwZwAAB3lvdXR1YmUAAAAAAAAAAA==";
    const TWITCH: &str = "QAAA5QMAMmxvZmkgaGlwIGhvcCByYWRpbyDtoL3ts5ogIGJlYXRzIHRvIHJlbGF4L3N0dWR5IHRvAAhsb2ZpZ2lybH//////////AB5odHRwczovL3d3dy50d2l0Y2gudHYvbG9maWdpcmwBAQAeaHR0cHM6Ly93d3cudHdpdGNoLnR2L2xvZmlnaXJsAQBIaHR0cHM6Ly9zdGF0aWMtY2RuLmp0dm53Lm5ldC9wcmV2aWV3cy10dHYvbGl2ZV91c2VyX2xvZmlnaXJsLTQ0MHgyNDguanBnAAAGdHdpdGNoAAAAAAAAAAA=";

    #[test]
    fn encodes_as_lavalink_does() {
        // Decoding Lavalink's code and encoding it again gives Lavalink's code byte for byte.
        for code in [YOUTUBE, TWITCH, BANDCAMP, HTTP] {
            let t = decode(code).unwrap();
            assert_eq!(encode(&t).as_deref(), Some(code), "{}", t.source_name());
        }
        // A track we loaded (not from a code) gives the same code as Lavalink's for that video.
        let yt = Track {
            source: SourceName::YouTube,
            id: "dQw4w9WgXcQ".into(),
            title: "Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)".into(),
            author: "Rick Astley".into(),
            duration_ms: 213_000,
            live: false,
            artwork_url: Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg".into()),
            isrc: None,
            uri: None,
            container: None,
        };
        assert_eq!(encode(&yt).as_deref(), Some(YOUTUBE));
    }

    #[test]
    fn every_source_round_trips() {
        let base = |source, id: &str, uri: Option<&str>| Track {
            source,
            id: id.into(),
            title: "Title 🎵 ğüş".into(),
            author: "Artist".into(),
            duration_ms: 200_000,
            live: false,
            artwork_url: Some("https://img.example/a.jpg".into()),
            isrc: Some("GBARL9300135".into()),
            uri: uri.map(Into::into),
            container: None,
        };
        let mut tracks = vec![
            base(SourceName::YouTube, "dQw4w9WgXcQ", None),
            base(SourceName::Spotify, "4PTG3Z6ehGkBFwjybzWkR8", None),
            base(SourceName::Deezer, "3135556", None),
            base(SourceName::AppleMusic, "1559523359", None),
            base(
                SourceName::SoundCloud,
                "1234567",
                Some("https://soundcloud.com/artist/song"),
            ),
        ];
        let mut tw = base(
            SourceName::Twitch,
            "somechannel",
            Some("https://www.twitch.tv/somechannel"),
        );
        (tw.live, tw.duration_ms) = (true, 0);
        tracks.push(tw);
        for (source, path, c) in [
            (
                SourceName::Http,
                "https://radio.example/live.mp3",
                Container::Mp3,
            ),
            (
                SourceName::Http,
                "https://a.example/b.flac",
                Container::Flac,
            ),
            (
                SourceName::Http,
                "https://a.example/hls.m3u8",
                Container::Live,
            ),
            (SourceName::Local, "C:/music/b.ogg", Container::Ogg),
        ] {
            let mut t = base(source, path, Some(path));
            t.container = Some(c);
            tracks.push(t);
        }
        for t in tracks {
            let code = encode(&t).unwrap();
            assert_eq!(decode(&code).unwrap(), t, "{}", t.source_name());
            // Through the server's decoder as well (a Lavalink code, not RL1).
            assert_eq!(crate::track::decode(&code).unwrap(), t);
        }
        // Bandcamp: Lavalink's identifier is the page, so that is the id after a round trip.
        let bc = base(
            SourceName::Bandcamp,
            "2410530069",
            Some("https://c418.bandcamp.com/track/sweden"),
        );
        let back = decode(&encode(&bc).unwrap()).unwrap();
        assert_eq!(back.id, "https://c418.bandcamp.com/track/sweden");
        assert_eq!(back.uri, bc.uri);
    }

    #[test]
    fn no_lavalink_code() {
        let mut t = decode(HTTP).unwrap();
        // An http file whose container is not known; a plugin's track.
        t.container = None;
        assert_eq!(encode(&t), None);
        let plugin = Track {
            source: SourceName::Plugin,
            id: "radio:https://radio.example/x".into(),
            title: "x".into(),
            author: "y".into(),
            duration_ms: 0,
            live: true,
            artwork_url: None,
            isrc: None,
            uri: None,
            container: None,
        };
        assert_eq!(encode(&plugin), None);
        // The server falls back to RL1 for it.
        let code = crate::track::encode_as(&plugin, crate::track::TrackEncoding::Lavalink);
        assert!(code.starts_with("RL1"));
        // A title longer than a UTF field holds.
        let mut long = decode(YOUTUBE).unwrap();
        long.title = "a".repeat(70_000);
        assert_eq!(encode(&long), None);
    }

    #[test]
    fn refused() {
        // A source we cannot play, a bad id, an http code for a file url, a url-less SoundCloud.
        for w in [
            v3("123", false, None, None, "vimeo"),
            v3("short", false, None, None, "youtube"),
            v3(
                "file:///etc/passwd",
                false,
                Some("file:///etc/passwd"),
                None,
                "http",
            ),
            v3("O:x", false, None, None, "soundcloud"),
            v3(
                "http://x/a.mp3",
                false,
                Some("http://x/a.mp3"),
                None,
                "local",
            ),
            v3(
                "https://evil.example/track/x",
                false,
                Some("https://evil.example/track/x"),
                None,
                "bandcamp",
            ),
        ] {
            assert!(decode(&w.finish(true)).is_err());
        }
        // Cut short, an unknown version, not base64.
        assert!(decode(RICK).is_err());
        assert!(decode(&BANDCAMP[..60]).is_err());
        let mut v9 = v3("dQw4w9WgXcQ", false, None, None, "youtube");
        v9.b[0] = 9;
        assert!(decode(&v9.finish(true)).is_err());
        assert!(decode("not base64 !!").is_err());
    }
}
