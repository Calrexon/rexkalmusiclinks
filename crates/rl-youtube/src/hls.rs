//! HLS playlists (RFC 8216 §4.3): media playlists of VOD (SoundCloud) and live streams (
//! Twitch): `#EXT-X-MAP` (fMP4 init segment), `#EXTINF` + segment URI, `#EXT-X-MEDIA-SEQUENCE`,
//! `#EXT-X-TARGETDURATION`, `#EXT-X-ENDLIST`; and master playlists, from which the audio variant
//! is chosen. Encrypted (`#EXT-X-KEY` with a method other than NONE) and byte-range playlists are
//! rejected.

use hyper::Uri;

/// One media segment.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub url: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    /// `#EXT-X-MAP` URI (absolute).
    pub init: Option<String>,
    pub segments: Vec<Segment>,
    /// Sequence number of the first segment (live streams count up).
    pub media_sequence: u64,
    /// `#EXT-X-TARGETDURATION` in ms (how often a live playlist is read again).
    pub target_ms: u64,
    /// `#EXT-X-ENDLIST`: no more segments will be added.
    pub ended: bool,
}

/// A variant of a master playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    pub codecs: Option<String>,
    /// Audio only (Twitch's `audio_only`, or codecs without video).
    pub audio_only: bool,
}

/// Whether `text` is a master playlist.
pub fn is_master(text: &str) -> bool {
    text.lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-STREAM-INF"))
}

/// The variants of a master playlist fetched from `base`. Separate audio renditions
/// (`#EXT-X-MEDIA:TYPE=AUDIO` with a `URI`, as on YouTube live) count as audio-only variants,
/// with the codec and the lowest bandwidth of the variants that use their group.
pub fn parse_master(text: &str, base: &Uri) -> Result<Vec<Variant>, String> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    if lines.next() != Some("#EXTM3U") {
        return Err("not an HLS playlist (no #EXTM3U)".into());
    }
    let mut v = Vec::new();
    // Audio renditions: (group, url).
    let mut renditions: Vec<(&str, String)> = Vec::new();
    // Variants using an audio group: (group, bandwidth, codecs).
    let mut groups: Vec<(&str, u64, Option<&str>)> = Vec::new();
    let mut pending: Option<&str> = None;
    for line in lines.clone() {
        if let Some(attrs) = line.strip_prefix("#EXT-X-MEDIA:")
            && attrs.split(',').any(|a| a == "TYPE=AUDIO")
            && let (Some(group), Some(uri)) =
                (attribute(attrs, "GROUP-ID"), attribute(attrs, "URI"))
        {
            renditions.push((group, join(base, uri)?));
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:")
            && let Some(group) = attribute(attrs, "AUDIO")
        {
            groups.push((group, bandwidth(attrs), attribute(attrs, "CODECS")));
        }
    }
    for (group, url) in renditions {
        let users = groups.iter().filter(|g| g.0 == group);
        let Some(&(_, bandwidth, codecs)) = users.min_by_key(|g| g.1) else {
            continue;
        };
        // The audio part of the variant's codecs.
        let codecs = codecs.map(|c| {
            c.split(',')
                .map(str::trim)
                .filter(|x| x.starts_with("mp4a") || x.starts_with("opus") || x.starts_with("ac-3"))
                .collect::<Vec<_>>()
                .join(",")
        });
        v.push(Variant {
            url,
            bandwidth,
            codecs,
            audio_only: true,
        });
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attrs);
        } else if line.starts_with('#') {
            continue;
        } else if let Some(attrs) = pending.take() {
            let bandwidth = bandwidth(attrs);
            let codecs = attribute(attrs, "CODECS").map(str::to_owned);
            let video_codec = codecs.as_deref().is_some_and(|c| {
                c.split(',').any(|x| {
                    ["avc1", "avc3", "hvc1", "hev1", "av01", "vp09"]
                        .iter()
                        .any(|v| x.trim().starts_with(v))
                })
            });
            let audio_only = attribute(attrs, "VIDEO") == Some("audio_only")
                || (codecs.is_some() && !video_codec && !attrs.contains("RESOLUTION="));
            v.push(Variant {
                url: join(base, line)?,
                bandwidth,
                codecs,
                audio_only,
            });
        }
    }
    if v.is_empty() {
        return Err("HLS: master playlist has no variants".into());
    }
    Ok(v)
}

/// `BANDWIDTH=` of a variant (unknown: the largest).
fn bandwidth(attrs: &str) -> u64 {
    attrs
        .split(',')
        .find_map(|a| a.strip_prefix("BANDWIDTH="))
        .and_then(|b| b.parse().ok())
        .unwrap_or(u64::MAX)
}

/// The variant to play for audio: an audio-only one, else the one with the lowest bandwidth that
/// has AAC (`mp4a`) audio (or does not say).
pub fn pick_audio(variants: &[Variant]) -> Option<&Variant> {
    let has_aac = |v: &&Variant| v.codecs.as_deref().is_none_or(|c| c.contains("mp4a"));
    variants
        .iter()
        .filter(has_aac)
        .filter(|v| v.audio_only)
        .min_by_key(|v| std::cmp::Reverse(v.bandwidth))
        .or_else(|| variants.iter().filter(has_aac).min_by_key(|v| v.bandwidth))
}

/// Most segments accepted (10 s segments: ~28 hours).
const MAX_SEGMENTS: usize = 10_000;

/// `#EXT-X-MAP:URI="..."` → the quoted URI.
fn attribute<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let i = line.find(&format!("{name}=\""))? + name.len() + 2;
    let rest = &line[i..];
    rest.find('"').map(|j| &rest[..j])
}

/// `reference` relative to `base` (absolute, root-relative or relative to the base's directory).
pub fn join(base: &Uri, reference: &str) -> Result<String, String> {
    if reference.starts_with("https://") || reference.starts_with("http://") {
        return Ok(reference.to_owned());
    }
    let scheme = base.scheme_str().ok_or("playlist url has no scheme")?;
    let authority = base.authority().ok_or("playlist url has no host")?;
    if reference.starts_with('/') {
        return Ok(format!("{scheme}://{authority}{reference}"));
    }
    let path = base.path();
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let dir = if dir.is_empty() { "/" } else { dir };
    Ok(format!("{scheme}://{authority}{dir}{reference}"))
}

/// Parses a media playlist fetched from `base`.
pub fn parse(text: &str, base: &Uri) -> Result<MediaPlaylist, String> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    if lines.next() != Some("#EXTM3U") {
        return Err("not an HLS playlist (no #EXTM3U)".into());
    }
    let mut init = None;
    let mut segments = Vec::new();
    let mut duration: Option<f64> = None;
    let (mut media_sequence, mut target_ms, mut ended) = (0u64, 0u64, false);
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(v) = line.strip_prefix("#EXTINF:") {
            let d: f64 = v
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .parse()
                .map_err(|_| "HLS: bad #EXTINF duration")?;
            if !(0.0..=86_400.0).contains(&d) {
                return Err("HLS: bad #EXTINF duration".into());
            }
            duration = Some(d);
        } else if line.starts_with("#EXT-X-MAP:") {
            if line.contains("BYTERANGE=") {
                return Err("HLS: byte-range init segment is not supported".into());
            }
            let uri = attribute(line, "URI").ok_or("HLS: #EXT-X-MAP without URI")?;
            init = Some(join(base, uri)?);
        } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
            if !v.contains("METHOD=NONE") {
                return Err("HLS: encrypted stream is not supported".into());
            }
        } else if line.starts_with("#EXT-X-STREAM-INF") {
            return Err("HLS: master playlist (a media playlist is expected)".into());
        } else if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = v
                .trim()
                .parse()
                .map_err(|_| "HLS: bad #EXT-X-MEDIA-SEQUENCE")?;
        } else if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_ms = v.trim().parse::<f64>().map_or(0, |d| (d * 1000.0) as u64);
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if line.starts_with("#EXT-X-BYTERANGE") {
            return Err("HLS: byte-range segments are not supported".into());
        } else if line.starts_with('#') {
            continue;
        } else {
            let d = duration.take().ok_or("HLS: segment without #EXTINF")?;
            if segments.len() >= MAX_SEGMENTS {
                return Err("HLS: too many segments".into());
            }
            segments.push(Segment {
                url: join(base, line)?,
                duration_ms: (d * 1000.0).round() as u64,
            });
        }
    }
    if segments.is_empty() {
        return Err("HLS: playlist has no segments".into());
    }
    Ok(MediaPlaylist {
        init,
        segments,
        media_sequence,
        target_ms,
        ended,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../rl-media/tests/data/hls/index.m3u8");

    #[test]
    fn fixture_playlist() {
        let base: Uri = "http://127.0.0.1:9/a/b/index.m3u8?sig=x".parse().unwrap();
        let p = parse(FIXTURE, &base).unwrap();
        assert_eq!(p.init.as_deref(), Some("http://127.0.0.1:9/a/b/init.mp4"));
        assert_eq!(p.segments.len(), 3);
        assert_eq!(p.segments[0].url, "http://127.0.0.1:9/a/b/data000.m4s");
        assert_eq!(p.segments[0].duration_ms, 5016);
        assert_eq!(p.segments[2].duration_ms, 2015);
    }

    #[test]
    fn absolute_and_root_relative() {
        let base: Uri = "https://h.example/x/pl.m3u8".parse().unwrap();
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"https://cdn.example/i.mp4?a=1\"\n#EXTINF:10.0,\n/s/0.m4s\n#EXTINF:1.5,\nhttps://cdn.example/1.m4s?x=y\n#EXT-X-ENDLIST\n";
        let p = parse(text, &base).unwrap();
        assert_eq!(p.init.as_deref(), Some("https://cdn.example/i.mp4?a=1"));
        assert_eq!(p.segments[0].url, "https://h.example/s/0.m4s");
        assert_eq!(p.segments[1].url, "https://cdn.example/1.m4s?x=y");
        assert_eq!(p.segments[1].duration_ms, 1500);
    }

    #[test]
    fn live_fields_and_master() {
        let base: Uri = "https://h.example/live/master.m3u8?token=t"
            .parse()
            .unwrap();
        let live = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:2215\n#EXTINF:2.000,live\na.ts\n#EXT-X-PREFETCH:p.ts\n#EXTINF:2.000,live\nb.ts\n";
        let p = parse(live, &base).unwrap();
        assert_eq!(
            (p.media_sequence, p.target_ms, p.ended),
            (2215, 6000, false)
        );
        assert_eq!(p.segments.len(), 2);
        // Video variants only (Amazon IVS layout): the lowest is taken.
        let video_only = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8929440,RESOLUTION=1920x1080,CODECS=\"avc1.64002A,mp4a.40.2\"\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=230000,RESOLUTION=284x160,CODECS=\"avc1.4D401F,mp4a.40.2\"\nlo.m3u8\n";
        assert!(is_master(video_only));
        let v = parse_master(video_only, &base).unwrap();
        assert_eq!(
            pick_audio(&v).unwrap().url,
            "https://h.example/live/lo.m3u8"
        );
        // Twitch-like: an audio_only variant wins.
        let twitch = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=160000,RESOLUTION=284x160,CODECS=\"avc1.4D401F,mp4a.40.2\",VIDEO=\"160p30\"\nv.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=160000,CODECS=\"mp4a.40.2\",VIDEO=\"audio_only\"\nhttps://cdn.example/a.m3u8\n";
        let v = parse_master(twitch, &base).unwrap();
        let a = pick_audio(&v).unwrap();
        assert!(a.audio_only);
        assert_eq!(a.url, "https://cdn.example/a.m3u8");
        assert!(!is_master(live));
        // YouTube live: audio renditions (233 HE-AAC 48k, 234 AAC-LC 128k) beside the video
        // variants; the better audio-only one wins.
        let youtube = "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-MEDIA:URI=\"https://m.example/itag/233/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Default\",DEFAULT=YES,AUTOSELECT=YES\n\
            #EXT-X-MEDIA:URI=\"https://m.example/itag/234/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Default\",DEFAULT=YES,AUTOSELECT=YES\n\
            #EXT-X-STREAM-INF:BANDWIDTH=546239,CODECS=\"avc1.4D4015,mp4a.40.5\",RESOLUTION=426x240,AUDIO=\"233\"\nhttps://m.example/v/229.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=630239,CODECS=\"avc1.4D4015,mp4a.40.2\",RESOLUTION=426x240,AUDIO=\"234\"\nhttps://m.example/v/230.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=290288,CODECS=\"avc1.42C00B,mp4a.40.5\",RESOLUTION=256x144,AUDIO=\"233\"\nhttps://m.example/v/269.m3u8\n";
        let v = parse_master(youtube, &base).unwrap();
        assert_eq!(v.len(), 5);
        let a = pick_audio(&v).unwrap();
        assert!(a.audio_only);
        assert_eq!(a.url, "https://m.example/itag/234/index.m3u8");
        assert_eq!(a.codecs.as_deref(), Some("mp4a.40.2"));
        // A rendition no variant uses is left out; a video rendition (Twitch) is not audio.
        let unused = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"x\",URI=\"x.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"chunked\",NAME=\"1080p\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"mp4a.40.2\"\nlow.m3u8\n";
        assert_eq!(parse_master(unused, &base).unwrap().len(), 1);
    }

    #[test]
    fn rejects_what_is_not_supported() {
        let base: Uri = "https://h.example/pl.m3u8".parse().unwrap();
        for text in [
            "",
            "hello",
            "#EXTM3U\n",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:1,\na\n",
            "#EXTM3U\na.m4s\n",
            "#EXTM3U\n#EXTINF:abc,\na\n",
            "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:10@0\na\n",
        ] {
            assert!(parse(text, &base).is_err(), "{text:?}");
        }
        let ok = "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\na\n";
        assert!(parse(ok, &base).is_ok());
    }
}
