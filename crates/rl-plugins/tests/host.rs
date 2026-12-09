//! The plugin host against the test plugin (`plugins/testplugin`). The committed
//! `tests/testplugin.wasm` is used unless `RL_TEST_PLUGIN` names a fresh build (CI rebuilds it,
//! so the committed one cannot drift from the source).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rl_plugins::{LyricsQuery, Options, PluginAudio, PluginLoad, Plugins};

fn fixture() -> PathBuf {
    std::env::var_os("RL_TEST_PLUGIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/testplugin.wasm"))
}

/// A local server: `/teapot` answers 418, anything else echoes the request line and body.
async fn server() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let reply = if path == "/teapot" {
                    "HTTP/1.1 418 I'm a teapot\r\nx-kind: tea\r\ncontent-length: 3\r\nconnection: close\r\n\r\ntea".to_owned()
                } else {
                    let first = req.lines().next().unwrap_or("").to_owned();
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let text = format!("{first}|{body}");
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                        text.len()
                    )
                };
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn plugins(allow_private: bool, base: &str) -> Plugins {
    let mut settings = HashMap::new();
    settings.insert(
        "testplugin".to_owned(),
        HashMap::from([
            ("base".to_owned(), base.to_owned()),
            ("greeting".to_owned(), "merhaba".to_owned()),
        ]),
    );
    let p = Plugins::load_files(
        &[fixture()],
        Options {
            allow_private,
            user_agent: "test".into(),
            settings,
        },
    )
    .await
    .unwrap();
    assert_eq!(p.failed(), &[], "the test plugin did not load");
    p
}

async fn load(p: &Plugins, identifier: &str) -> PluginLoad {
    let i = p.claims(identifier).expect("claimed");
    p.load(i, identifier).await
}

fn error(r: PluginLoad) -> String {
    match r {
        PluginLoad::Error(e) => e,
        other => panic!("not an error: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn describes_and_claims() {
    let p = plugins(false, "").await;
    assert_eq!(p.names(), ["testplugin"]);
    assert_eq!(p.list()[0].prefixes, ["test:", "test2:"]);
    assert!(p.list()[0].resolves && p.list()[0].lyrics);
    assert!(p.resolves("testplugin") && p.has_lyrics());
    assert!(p.claims("TEST:x").is_some());
    assert!(p.claims("  test2:x").is_some());
    assert!(p.claims("ytsearch:x").is_none());
    assert!(p.claims("testx").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn answer_kinds() {
    let p = plugins(false, "").await;
    assert_eq!(load(&p, "test:empty").await, PluginLoad::Empty);
    match load(&p, "test:track").await {
        PluginLoad::Track(t) => {
            assert_eq!(
                t.audio,
                PluginAudio::Url("https://example.com/a.mp3".into())
            );
            assert_eq!(t.page_url.as_deref(), Some("https://example.com/page"));
            assert_eq!(t.isrc.as_deref(), Some("USRC17607839"));
        }
        other => panic!("{other:?}"),
    }
    // A bad YouTube id is dropped.
    match load(&p, "test:youtube").await {
        PluginLoad::Search(v) => {
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].audio, PluginAudio::YouTube("dQw4w9WgXcQ".into()));
        }
        other => panic!("{other:?}"),
    }
    // A file: url is dropped and the selected index follows the kept tracks.
    match load(&p, "test:playlist").await {
        PluginLoad::Playlist {
            name,
            tracks,
            selected,
        } => {
            assert_eq!(name, "list");
            assert_eq!(tracks.len(), 2);
            assert_eq!(selected, Some(1));
            assert_eq!(tracks[1].title, "b");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        load(&p, "test:redirect").await,
        PluginLoad::Redirect("ytsearch:something".into())
    );
    assert_eq!(error(load(&p, "test:config").await), "greeting=merhaba");
    // The plugin gets its prefix in lowercase.
    assert_eq!(load(&p, "TEST:empty").await, PluginLoad::Empty);
}

#[tokio::test(flavor = "multi_thread")]
async fn http_through_the_host() {
    let base = server().await;
    let p = plugins(true, &base).await;
    assert_eq!(
        error(load(&p, "test:status").await),
        "status=418 body=tea kind=tea"
    );
    assert_eq!(
        error(load(&p, "test:post").await),
        "POST /echo HTTP/1.1|hello"
    );
    let e = error(load(&p, "test:requests").await);
    assert!(e.starts_with("made 20: more than 20 requests"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn sandbox() {
    let base = server().await;
    // Only public addresses: the local server is refused.
    let p = plugins(false, &base).await;
    let e = error(load(&p, "test:status").await);
    assert!(e.contains("address not allowed"), "{e}");
    let e = error(load(&p, "test:private").await);
    assert!(e.starts_with("refused: address not allowed"), "{e}");
    let e = error(load(&p, "test:socket").await);
    assert!(e.starts_with("no socket"), "{e}");
    assert_eq!(error(load(&p, "test:env").await), "vars=0 dir=false");
    // Traps and limits fail only that call.
    for case in ["test:memory", "test:panic"] {
        assert_eq!(
            error(load(&p, case).await),
            "plugin testplugin failed",
            "{case}"
        );
    }
    // A busy loop and a sleep (a host call) are both stopped at the call limit.
    for case in ["test:loop", "test:sleep"] {
        let t = Instant::now();
        assert_eq!(
            error(load(&p, case).await),
            "plugin testplugin failed",
            "{case}"
        );
        let took = t.elapsed();
        assert!(
            took >= Duration::from_secs(9) && took < Duration::from_secs(13),
            "{case}: {took:?}"
        );
    }
    // Still answering after all that.
    assert_eq!(load(&p, "test:empty").await, PluginLoad::Empty);
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_run_side_by_side() {
    let p = std::sync::Arc::new(plugins(false, "").await);
    // Four loops fill every slot and run at once, not one after another (~10 s, not ~40 s).
    let t = Instant::now();
    let mut v = Vec::new();
    for _ in 0..4 {
        let p = p.clone();
        v.push(tokio::spawn(async move { load(&p, "test:loop").await }));
    }
    for h in v {
        assert!(matches!(h.await.unwrap(), PluginLoad::Error(_)));
    }
    assert!(t.elapsed() < Duration::from_secs(14), "{:?}", t.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_what_is_not_a_plugin() {
    let dir = std::env::temp_dir().join(format!("rl-plugins-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let junk = dir.join("junk.wasm");
    std::fs::write(&junk, b"not wasm").unwrap();
    let old = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/interface-0.1.wasm");
    // The same plugin twice: the second has a taken name.
    let p = Plugins::load_files(&[junk, old, fixture(), fixture()], Options::default())
        .await
        .unwrap();
    assert_eq!(p.names(), ["testplugin"]);
    let failed = p.failed();
    assert_eq!(failed.len(), 3);
    assert!(failed[1].1.contains("interface 0.1"), "{}", failed[1].1);
    assert!(failed[2].1.contains("already loaded"), "{}", failed[2].1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A plugin built for 1.0 (no `resolver`, no `lyrics`) still loads and answers.
#[tokio::test(flavor = "multi_thread")]
async fn loads_a_1_0_plugin() {
    let old = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/interface-1.0.wasm");
    let p = Plugins::load_files(&[old], Options::default())
        .await
        .unwrap();
    assert_eq!(p.failed(), &[]);
    let info = &p.list()[0];
    assert_eq!(info.name, "testplugin");
    assert!(!info.resolves && !info.lyrics);
    assert!(!p.resolves("testplugin") && !p.has_lyrics());
    assert_eq!(load(&p, "test:empty").await, PluginLoad::Empty);
    let e = p
        .resolve("testplugin", "https://example.com/x")
        .await
        .unwrap_err();
    assert!(e.contains("does not resolve"), "{e}");
    let q = LyricsQuery {
        title: "timed".into(),
        ..Default::default()
    };
    assert_eq!(p.lyrics(&q, None).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn resolves_at_play_time() {
    let p = plugins(false, "").await;
    assert_eq!(
        p.resolve("testplugin", "https://example.com/t/1").await,
        Ok(PluginAudio::Url(
            "https://example.com/t/1.mp3?signed=1".into()
        ))
    );
    assert_eq!(
        p.resolve("testplugin", "https://example.com/t/youtube")
            .await,
        Ok(PluginAudio::YouTube("dQw4w9WgXcQ".into()))
    );
    assert_eq!(
        p.resolve("testplugin", "https://example.com/t/fail").await,
        Err("no such track".into())
    );
    // Unusable audio and traps are the host's errors, not the plugin's text.
    let e = p
        .resolve("testplugin", "https://example.com/t/bad")
        .await
        .unwrap_err();
    assert!(e.contains("unusable audio"), "{e}");
    let e = p
        .resolve("testplugin", "https://example.com/t/panic")
        .await
        .unwrap_err();
    assert_eq!(e, "plugin testplugin failed");
    // The token comes from a track code: checked before the plugin sees it.
    for token in [
        "file:///etc/passwd",
        "javascript:x",
        "",
        &format!("https://e.com/{}", "a".repeat(2000)),
    ] {
        let e = p.resolve("testplugin", token).await.unwrap_err();
        assert_eq!(e, "unusable track url", "{token:.40}");
    }
    let e = p
        .resolve("nope", "https://example.com/t/1")
        .await
        .unwrap_err();
    assert!(e.contains("not loaded"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn finds_lyrics() {
    let p = plugins(false, "").await;
    let q = |title: &str| LyricsQuery {
        title: title.into(),
        author: "someone".into(),
        source_name: "youtube".into(),
        ..Default::default()
    };
    let l = p.lyrics(&q("timed"), None).await.expect("timed lyrics");
    assert_eq!(l.plugin, "testplugin");
    assert_eq!(l.provider, "Test Lyrics");
    // Sorted by time.
    let lines: Vec<_> = l
        .lines
        .iter()
        .map(|x| (x.timestamp_ms, x.text.as_str()))
        .collect();
    assert_eq!(lines, [(0, "zero"), (1000, "one"), (2000, "two")]);
    // No provider given: the plugin's name.
    let l = p.lyrics(&q("plain"), None).await.expect("plain lyrics");
    assert_eq!(l.provider, "testplugin");
    assert_eq!(l.text.as_deref(), Some("plain by someone (youtube)"));
    assert!(l.lines.is_empty());
    // Nothing usable, none, a failure, a trap: no lyrics (and no error to the client).
    for title in ["blank", "unknown", "fail", "panic"] {
        assert_eq!(p.lyrics(&q(title), None).await, None, "{title}");
    }
    // skipTrackSource: a track of this plugin's own does not ask it.
    assert_eq!(p.lyrics(&q("timed"), Some("testplugin")).await, None);
}
