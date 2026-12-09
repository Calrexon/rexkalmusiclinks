//! The example plugins against the real services (network: `#[ignore]`d). Build them first
//! (`cargo build --release --target wasm32-wasip2` in `plugins/<name>`) and name the file:
//!
//! ```text
//! RL_IARCHIVE=…/iarchive.wasm cargo test -p rl-plugins --test example_plugins -- --ignored
//! ```

use std::path::PathBuf;

use rl_plugins::{Options, PluginAudio, PluginLoad, Plugins};

async fn open(var: &str) -> Plugins {
    let file = PathBuf::from(std::env::var_os(var).unwrap_or_else(|| panic!("set {var}")));
    let p = Plugins::load_files(
        &[file],
        Options {
            user_agent: "RezaletLink-test".into(),
            ..Options::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(p.failed(), &[]);
    p
}

/// The resolved url opens in RezaletLink's HTTP source (probed as the player does).
async fn playable(url: &str) {
    let d = rl_youtube::download::Downloader::new(Default::default()).unwrap();
    let probe = rl_youtube::direct::probe_for_play(&d, url).await.unwrap();
    println!("  {url} → {:?}, live {}", probe.container, probe.live);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "network: the Internet Archive"]
async fn iarchive_searches_and_resolves() {
    let p = open("RL_IARCHIVE").await;
    let info = &p.list()[0];
    assert!(info.resolves, "iarchive must export resolver");
    let i = p.claims("iasearch:duke ellington").unwrap();
    let PluginLoad::Search(found) = p.load(i, "iasearch:duke ellington").await else {
        panic!("no search results");
    };
    assert!(!found.is_empty());
    let PluginAudio::Url(token) = &found[0].audio else {
        panic!("not a url track");
    };
    assert!(token.starts_with("https://archive.org/details/"), "{token}");
    println!("search: {} items, first {token}", found.len());
    match p.resolve("iarchive", token).await {
        Ok(PluginAudio::Url(u)) => playable(&u).await,
        other => panic!("{other:?}"),
    }

    // An item as a playlist; one of its files resolves to that file.
    let id = token.trim_start_matches("https://archive.org/details/");
    let PluginLoad::Playlist { name, tracks, .. } = p.load(i, &format!("ia:{id}")).await else {
        panic!("no playlist");
    };
    println!("item {name:?}: {} files", tracks.len());
    let PluginAudio::Url(file_token) = &tracks[0].audio else {
        panic!("not a url track");
    };
    match p.resolve("iarchive", file_token).await {
        Ok(PluginAudio::Url(u)) => {
            assert!(u.starts_with("https://archive.org/download/"), "{u}");
            playable(&u).await;
        }
        other => panic!("{other:?}"),
    }

    // Tokens that are not the Archive's pages get an answer from the plugin, not a fetch.
    for bad in [
        "https://example.com/details/x",
        "https://archive.org/details/../../etc",
    ] {
        assert!(p.resolve("iarchive", bad).await.is_err(), "{bad}");
    }
}
