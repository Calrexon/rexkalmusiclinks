//! The plugin host's test plugin (`crates/rl-plugins/tests`). `test:<case>`; the cases that
//! make requests use the setting `plugin.testplugin.base` (a local test server's url).
//! Interface 1.1 with both optional interfaces: `resolve` answers by the token's last path part,
//! `find` by the title (see the cases below).

wit_bindgen::generate!({
    world: "plugin-full",
    path: "../../crates/rl-plugins/wit",
});

use exports::rezaletlink::plugin::lyrics::{Found, Guest as LyricsGuest, Line, Query};
use exports::rezaletlink::plugin::resolver::Guest as ResolverGuest;
use exports::rezaletlink::plugin::source::Guest;
use rezaletlink::plugin::host::{config, http, log};
use rezaletlink::plugin::types::{Audio, LoadResult, Method, Playlist, Request, Track};

struct Test;

fn get(url: &str) -> Request {
    Request {
        method: Method::Get,
        url: url.into(),
        headers: Vec::new(),
        body: Vec::new(),
    }
}

fn track(title: &str, audio: Audio) -> Track {
    Track {
        title: title.into(),
        author: "test".into(),
        length_ms: 1000,
        is_stream: false,
        audio,
        page_url: None,
        artwork_url: None,
        isrc: None,
    }
}

fn base() -> String {
    config("base").unwrap_or_else(|| "http://127.0.0.1:1".into())
}

impl Guest for Test {
    fn name() -> String {
        // A host call while being described must work like one in `load`.
        let _ = http(&get("http://127.0.0.1:1/"));
        log("describing");
        "testplugin".into()
    }

    fn prefixes() -> Vec<String> {
        vec!["test:".into(), "Test2:".into()]
    }

    fn load(identifier: String) -> LoadResult {
        let case = identifier.split_once(':').map_or("", |(_, c)| c);
        match case {
            "empty" => LoadResult::Empty,
            "track" => LoadResult::Track(Track {
                page_url: Some("https://example.com/page".into()),
                isrc: Some("usrc17607839".into()),
                ..track("one", Audio::Url("https://example.com/a.mp3".into()))
            }),
            "youtube" => LoadResult::Search(vec![
                track("yt", Audio::Youtube("dQw4w9WgXcQ".into())),
                track("bad id", Audio::Youtube("nope".into())),
            ]),
            "playlist" => LoadResult::Playlist(Playlist {
                name: "list".into(),
                tracks: vec![
                    track("bad", Audio::Url("file:///etc/passwd".into())),
                    track("a", Audio::Url("https://example.com/a.mp3".into())),
                    track("b", Audio::Url("https://example.com/b.mp3".into())),
                ],
                selected: Some(2),
            }),
            "redirect" => LoadResult::Redirect("ytsearch:something".into()),
            "config" => match config("greeting") {
                Some(v) => LoadResult::Error(format!("greeting={v}")),
                None => LoadResult::Error("no greeting".into()),
            },
            "status" => match http(&get(&format!("{}/teapot", base()))) {
                Ok(r) => LoadResult::Error(format!(
                    "status={} body={} kind={}",
                    r.status,
                    String::from_utf8_lossy(&r.body),
                    r.headers
                        .iter()
                        .find(|(k, _)| k == "x-kind")
                        .map_or("", |(_, v)| v.as_str())
                )),
                Err(e) => LoadResult::Error(format!("failed: {e}")),
            },
            "post" => {
                let r = http(&Request {
                    method: Method::Post,
                    url: format!("{}/echo", base()),
                    headers: vec![("content-type".into(), "text/plain".into())],
                    body: b"hello".to_vec(),
                });
                match r {
                    Ok(r) => LoadResult::Error(String::from_utf8_lossy(&r.body).into_owned()),
                    Err(e) => LoadResult::Error(format!("failed: {e}")),
                }
            }
            "requests" => {
                let mut n = 0;
                let mut last = String::new();
                for _ in 0..30 {
                    match http(&get(&format!("{}/teapot", base()))) {
                        Ok(_) => n += 1,
                        Err(e) => {
                            last = e;
                            break;
                        }
                    }
                }
                LoadResult::Error(format!("made {n}: {last}"))
            }
            "private" => match http(&get("http://127.0.0.1:1/")) {
                Ok(r) => LoadResult::Error(format!("reached it: HTTP {}", r.status)),
                Err(e) => LoadResult::Error(format!("refused: {e}")),
            },
            "socket" => match std::net::TcpStream::connect("1.1.1.1:80") {
                Ok(_) => LoadResult::Error("socket connected".into()),
                Err(e) => LoadResult::Error(format!("no socket: {e}")),
            },
            "env" => LoadResult::Error(format!(
                "vars={} dir={}",
                std::env::vars().count(),
                std::fs::read_dir("/").is_ok()
            )),
            "loop" => {
                let mut x: u64 = 0;
                loop {
                    x = std::hint::black_box(x.wrapping_add(1));
                }
            }
            "sleep" => {
                std::thread::sleep(std::time::Duration::from_secs(60));
                LoadResult::Error("slept 60 s".into())
            }
            "memory" => {
                let v: Vec<u8> = vec![1; 200 * 1024 * 1024];
                LoadResult::Error(format!("allocated {}", v.len()))
            }
            "panic" => panic!("on purpose"),
            other => LoadResult::Error(format!("unknown case {other:?}")),
        }
    }
}

impl ResolverGuest for Test {
    fn resolve(url: String) -> Result<Audio, String> {
        match url.rsplit('/').next().unwrap_or("") {
            "youtube" => Ok(Audio::Youtube("dQw4w9WgXcQ".into())),
            "bad" => Ok(Audio::Url("file:///etc/passwd".into())),
            "fail" => Err("no such track".into()),
            "panic" => panic!("on purpose"),
            _ => Ok(Audio::Url(format!("{url}.mp3?signed=1"))),
        }
    }
}

impl LyricsGuest for Test {
    fn find(query: Query) -> Result<Option<Found>, String> {
        let line = |at: u64, text: &str| Line {
            timestamp_ms: at,
            duration_ms: 0,
            text: text.into(),
        };
        match query.title.as_str() {
            // Out of order on purpose: the host sorts them.
            "timed" => Ok(Some(Found {
                provider: "Test Lyrics".into(),
                text: None,
                lines: vec![line(2000, "two"), line(0, "zero"), line(1000, "one")],
            })),
            "plain" => Ok(Some(Found {
                provider: "  ".into(),
                text: Some(format!(
                    "{} by {} ({})",
                    query.title, query.author, query.source_name
                )),
                lines: Vec::new(),
            })),
            "blank" => Ok(Some(Found {
                provider: "x".into(),
                text: Some("   ".into()),
                lines: Vec::new(),
            })),
            "fail" => Err("lyrics service down".into()),
            "panic" => panic!("on purpose"),
            _ => Ok(None),
        }
    }
}

export!(Test);
