//! Audio from the Internet Archive (archive.org), an example of interface 1.1's `resolver`:
//!
//! - `iasearch:<text>`: audio items matching the text, most downloaded first.
//! - `ia:<identifier>`: the audio files of one item, as a playlist.
//!
//! A search answers with items, not files: finding each item's file at load time would cost one
//! request per result. Each track's url is only its page (`https://archive.org/details/<item>`,
//! or `…/<item>/<file>` for a file of an `ia:` playlist); `resolve` looks the file up when the
//! track starts playing. The audio is played by RezaletLink's HTTP source (`http = true`).
//!
//! Setting: `plugin.iarchive.limit` (items per search, 1-25, default 10).

wit_bindgen::generate!({
    world: "plugin-resolver",
    path: "../../crates/rl-plugins/wit",
});

use exports::rezaletlink::plugin::resolver::Guest as ResolverGuest;
use exports::rezaletlink::plugin::source::Guest;
use rezaletlink::plugin::host::{config, http, log};
use rezaletlink::plugin::types::{Audio, LoadResult, Method, Playlist, Request, Track};
use serde_json::Value;

const SEARCH: &str = "iasearch:";
const ITEM: &str = "ia:";
const SITE: &str = "https://archive.org";
/// Audio formats the Archive makes, best first for streaming (an MP3 is derived from most
/// uploads, so it usually exists even when the original is a WAV or FLAC).
const FORMATS: [&str; 7] = [
    "VBR MP3",
    "128Kbps MP3",
    "64Kbps MP3",
    "MP3",
    "Ogg Vorbis",
    "Flac",
    "24bit Flac",
];

struct Archive;

impl Guest for Archive {
    fn name() -> String {
        "iarchive".into()
    }

    fn prefixes() -> Vec<String> {
        vec![SEARCH.into(), ITEM.into()]
    }

    fn load(identifier: String) -> LoadResult {
        if let Some(q) = identifier.strip_prefix(SEARCH) {
            search(q.trim())
        } else if let Some(id) = identifier.strip_prefix(ITEM) {
            item(id.trim())
        } else {
            LoadResult::Empty
        }
    }
}

impl ResolverGuest for Archive {
    /// `https://archive.org/details/<item>[/<file>]` → the file's download url. Any token may
    /// arrive (it comes back from a client in a track code): only the Archive's own pages are
    /// answered, and only with the Archive's own download urls.
    fn resolve(url: String) -> Result<Audio, String> {
        let rest = url
            .strip_prefix(&format!("{SITE}/details/"))
            .ok_or("not an Internet Archive page")?;
        let (id, file) = match rest.split_once('/') {
            Some((id, file)) => (id, Some(decode(file))),
            None => (rest, None),
        };
        if !valid_id(id) {
            return Err("not an Internet Archive item".into());
        }
        let meta = metadata(id)?;
        let files = audio_files(&meta);
        let chosen = match &file {
            Some(f) => files.iter().find(|x| &x.name == f),
            None => files.first(),
        }
        .ok_or("no playable audio in this item")?;
        Ok(Audio::Url(download_url(id, &chosen.name)))
    }
}

/// Items matching `q` (audio only, most downloaded first).
fn search(q: &str) -> LoadResult {
    if q.is_empty() {
        return LoadResult::Empty;
    }
    let limit = config("limit")
        .and_then(|l| l.trim().parse::<u32>().ok())
        .unwrap_or(10)
        .clamp(1, 25);
    let query = format!("({q}) AND mediatype:audio");
    let url = format!(
        "{SITE}/advancedsearch.php?q={}&fl[]=identifier&fl[]=title&fl[]=creator&sort[]=downloads+desc&rows={limit}&output=json",
        encode(&query)
    );
    let v = match get_json(&url) {
        Ok(v) => v,
        Err(e) => return LoadResult::Error(e),
    };
    let tracks: Vec<Track> = v["response"]["docs"]
        .as_array()
        .map(|a| a.iter().filter_map(search_result).collect())
        .unwrap_or_default();
    log(&format!("iarchive: {} items for {q:?}", tracks.len()));
    if tracks.is_empty() {
        LoadResult::Empty
    } else {
        LoadResult::Search(tracks)
    }
}

fn search_result(d: &Value) -> Option<Track> {
    let id = d["identifier"].as_str().filter(|i| valid_id(i))?;
    let page = format!("{SITE}/details/{id}");
    Some(Track {
        title: text(&d["title"]).unwrap_or_else(|| id.to_owned()),
        author: text(&d["creator"]).unwrap_or_else(|| "Internet Archive".into()),
        // Not in the search answer; the player learns it when the file opens.
        length_ms: 0,
        is_stream: false,
        audio: Audio::Url(page.clone()),
        page_url: Some(page),
        artwork_url: Some(format!("{SITE}/services/img/{id}")),
        isrc: None,
    })
}

/// The audio files of item `id`, as a playlist (one track per original recording).
fn item(id: &str) -> LoadResult {
    if !valid_id(id) {
        return LoadResult::Empty;
    }
    let meta = match metadata(id) {
        Ok(m) => m,
        Err(e) => return LoadResult::Error(e),
    };
    let album = text(&meta["metadata"]["title"]).unwrap_or_else(|| id.to_owned());
    let creator = text(&meta["metadata"]["creator"]).unwrap_or_else(|| "Internet Archive".into());
    let tracks: Vec<Track> = audio_files(&meta)
        .into_iter()
        .map(|f| {
            let page = format!("{SITE}/details/{id}/{}", encode_path(&f.name));
            Track {
                title: f.title.unwrap_or_else(|| file_title(&f.name)),
                author: f.creator.unwrap_or_else(|| creator.clone()),
                length_ms: f.length_ms,
                is_stream: false,
                audio: Audio::Url(page.clone()),
                page_url: Some(page),
                artwork_url: Some(format!("{SITE}/services/img/{id}")),
                isrc: None,
            }
        })
        .collect();
    if tracks.is_empty() {
        return LoadResult::Empty;
    }
    LoadResult::Playlist(Playlist {
        name: album,
        tracks,
        selected: None,
    })
}

/// An audio file of an item.
struct File {
    name: String,
    title: Option<String>,
    creator: Option<String>,
    length_ms: u64,
}

/// The item's audio files, one per recording: the best format of each original (an upload and
/// the MP3 derived from it are one recording), in the item's order.
fn audio_files(meta: &Value) -> Vec<File> {
    let Some(files) = meta["files"].as_array() else {
        return Vec::new();
    };
    // Group by the original file: a derivative names it in `original`.
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for f in files {
        let Some(format) = f["format"].as_str() else {
            continue;
        };
        if !FORMATS.contains(&format) {
            continue;
        }
        let name = f["name"].as_str().unwrap_or("");
        let key = f["original"].as_str().unwrap_or(name).to_owned();
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(f),
            None => groups.push((key, vec![f])),
        }
    }
    groups
        .into_iter()
        .filter_map(|(_, v)| {
            let best = v.iter().min_by_key(|f| {
                let format = f["format"].as_str().unwrap_or("");
                FORMATS.iter().position(|x| *x == format).unwrap_or(99)
            })?;
            // Titles and lengths may be on any file of the group.
            let any = |field: &str| v.iter().find_map(|f| text(&f[field]));
            Some(File {
                name: best["name"].as_str()?.to_owned(),
                title: any("title"),
                creator: any("creator").or_else(|| any("artist")),
                length_ms: v
                    .iter()
                    .find_map(|f| f["length"].as_str().and_then(length_ms))
                    .unwrap_or(0),
            })
        })
        .collect()
}

fn metadata(id: &str) -> Result<Value, String> {
    let v = get_json(&format!("{SITE}/metadata/{id}"))?;
    if v.get("files").is_none() {
        return Err("no such Internet Archive item".into());
    }
    Ok(v)
}

fn get_json(url: &str) -> Result<Value, String> {
    let r = http(&Request {
        method: Method::Get,
        url: url.into(),
        headers: vec![("accept".into(), "application/json".into())],
        body: Vec::new(),
    })
    .map_err(|e| format!("Internet Archive: {e}"))?;
    if r.status != 200 {
        return Err(format!("Internet Archive answered HTTP {}", r.status));
    }
    serde_json::from_slice(&r.body)
        .map_err(|_| "Internet Archive answered something that is not JSON".into())
}

fn download_url(id: &str, file: &str) -> String {
    format!("{SITE}/download/{id}/{}", encode_path(file))
}

/// Item identifiers: letters, digits, `-`, `_` and `.` (the Archive's own rule), at most 100.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A metadata value as text: a string, or the first of a list.
fn text(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.as_str(),
        Value::Array(a) => a.first()?.as_str()?,
        _ => return None,
    };
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// `"2784.56"` (seconds) or `"46:24"` / `"1:02:03"` → milliseconds.
fn length_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.contains(':') {
        let mut total = 0f64;
        for part in s.split(':') {
            total = total * 60.0 + part.parse::<f64>().ok()?;
        }
        Some((total * 1000.0) as u64)
    } else {
        s.parse::<f64>().ok().map(|x| (x * 1000.0) as u64)
    }
}

/// `Disc 1/03 - Song.mp3` → `03 - Song`.
fn file_title(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    base.rsplit_once('.')
        .map_or(base, |(b, _)| b)
        .replace('_', " ")
}

/// Percent-encoding for a query value.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Percent-encoding for a path (keeps `/` between folders).
fn encode_path(s: &str) -> String {
    s.split('/').map(encode).collect::<Vec<_>>().join("/")
}

/// Undoes [`encode_path`].
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(x) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(x);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

export!(Archive);
