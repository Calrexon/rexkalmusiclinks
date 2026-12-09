//! `radiosearch:<text>`: internet radio stations from radio-browser.info, a free, open directory.
//! The station urls are played by RezaletLink's HTTP source (`http = true`).
//!
//! Setting: `plugin.radiosearch.limit` (stations per search, 1-25, default 10).

wit_bindgen::generate!({
    world: "plugin",
    path: "../../crates/rl-plugins/wit",
});

use exports::rezaletlink::plugin::source::Guest;
use rezaletlink::plugin::host::{config, http, log};
use rezaletlink::plugin::types::{Audio, LoadResult, Method, Request, Track};

const PREFIX: &str = "radiosearch:";
/// radio-browser.info asks clients to use one of its mirrors; this one is listed by them.
const API: &str = "https://de1.api.radio-browser.info/json/stations/search";

struct Radio;

impl Guest for Radio {
    fn name() -> String {
        "radiosearch".into()
    }

    fn prefixes() -> Vec<String> {
        vec![PREFIX.into()]
    }

    fn load(identifier: String) -> LoadResult {
        let query = identifier[PREFIX.len().min(identifier.len())..].trim();
        if query.is_empty() {
            return LoadResult::Empty;
        }
        let limit = config("limit")
            .and_then(|l| l.trim().parse::<u32>().ok())
            .unwrap_or(10)
            .clamp(1, 25);
        let url = format!(
            "{API}?name={}&limit={limit}&hidebroken=true&order=clickcount&reverse=true",
            encode(query)
        );
        let r = match http(&Request {
            method: Method::Get,
            url,
            headers: vec![("accept".into(), "application/json".into())],
            body: Vec::new(),
        }) {
            Ok(r) => r,
            Err(e) => return LoadResult::Error(format!("radio-browser: {e}")),
        };
        if r.status != 200 {
            return LoadResult::Error(format!("radio-browser answered HTTP {}", r.status));
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body) else {
            return LoadResult::Error("radio-browser answered something that is not JSON".into());
        };
        let tracks: Vec<Track> = v
            .as_array()
            .map(|a| a.iter().filter_map(station).collect())
            .unwrap_or_default();
        log(&format!(
            "radiosearch: {} stations for {query:?}",
            tracks.len()
        ));
        if tracks.is_empty() {
            LoadResult::Empty
        } else {
            LoadResult::Search(tracks)
        }
    }
}

fn station(s: &serde_json::Value) -> Option<Track> {
    let url = s["url_resolved"]
        .as_str()
        .filter(|u| u.starts_with("http"))?;
    let name = s["name"].as_str()?.trim();
    let codec = s["codec"].as_str().unwrap_or("");
    let country = s["country"].as_str().unwrap_or("");
    Some(Track {
        title: name.to_owned(),
        author: [country, codec]
            .iter()
            .filter(|x| !x.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" · "),
        length_ms: 0,
        is_stream: true,
        audio: Audio::Url(url.to_owned()),
        page_url: s["homepage"]
            .as_str()
            .filter(|h| h.starts_with("http"))
            .map(str::to_owned),
        isrc: None,
        artwork_url: s["favicon"]
            .as_str()
            .filter(|f| f.starts_with("https://"))
            .map(str::to_owned),
    })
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

export!(Radio);
