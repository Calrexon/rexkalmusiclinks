//! Local files (`Downloader::local`): read only inside the folder, through the same probe and
//! source as HTTP audio.

use std::path::PathBuf;

use rl_youtube::direct::probe;
use rl_youtube::download::{Config, Downloader, file_url};
use rl_youtube::source::{Container, NetworkSource, SourceEvent};

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../rl-media/tests/data")
        .join(name)
}

/// A folder with a file whose name needs encoding, and a file next to the folder (outside it).
fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("rl-local-{tag}-{}", std::process::id()));
    let root = base.join("müzik klasörü");
    std::fs::create_dir_all(&root).unwrap();
    let inside = root.join("şarkı 1.mp3");
    std::fs::copy(data("mp3-sine.mp3"), &inside).unwrap();
    let outside = base.join("secret.mp3");
    std::fs::copy(data("mp3-sine.mp3"), &outside).unwrap();
    (root, inside, outside)
}

#[tokio::test]
async fn probes_and_plays_a_file_inside_the_folder() {
    let (root, inside, _) = setup("ok");
    let d = Downloader::local(&root).unwrap();
    let url = file_url(&inside);
    assert!(url.starts_with("file://localhost/"), "{url}");
    let p = probe(&d, &url).await.unwrap();
    assert_eq!(p.container, Container::Mp3);
    assert_eq!(p.title, "şarkı 1");
    assert!(!p.live);
    assert!(
        p.duration_ms.unwrap().abs_diff(3056) < 100,
        "{:?}",
        p.duration_ms
    );
    // The source plays it to the end.
    let stream = rl_youtube::direct::stream_url(&p.url).unwrap();
    let mut s = NetworkSource::open(d, stream, Container::Mp3, 0, None, p.size);
    let mut frames = 0;
    while let Some(e) = s.next_event().await {
        match e {
            SourceEvent::Frame { .. } => frames += 1,
            SourceEvent::Finished => break,
            SourceEvent::Error(e) => panic!("{e}"),
            _ => {}
        }
    }
    assert!(frames > 100, "{frames} frames");
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[tokio::test]
async fn refuses_files_outside_the_folder() {
    let (root, _, outside) = setup("out");
    let d = Downloader::local(&root).unwrap();
    for path in [
        outside.clone(),
        root.join("..").join("secret.mp3"),
        root.join("missing.mp3"),
        root.clone(),
    ] {
        let e = probe(&d, &file_url(&path)).await.unwrap_err();
        assert_eq!(e, "no such file in the local folder", "{path:?}");
    }
    // Not a local url at all.
    assert!(probe(&d, "https://example.com/a.mp3").await.is_err());
    // A network downloader never reads a file url.
    let net = Downloader::new(Config {
        retries: 0,
        ..Config::default()
    })
    .unwrap();
    assert!(probe(&net, &file_url(&outside)).await.is_err());
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn folder_must_exist() {
    assert!(Downloader::local(std::path::Path::new("/no/such/folder/anywhere")).is_err());
}
