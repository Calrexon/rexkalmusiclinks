//! `Http::get` (InnerTube helpers and the audio url probe) follows redirects, like the download.

mod common;

use common::{Behaviour, data, server};
use rl_youtube::http::Http;

#[tokio::test]
async fn get_follows_redirects() {
    let s = server(
        data(200_000),
        Behaviour {
            redirect: 1,
            redirect_depth: 2,
            ..Default::default()
        },
    )
    .await;
    // As the probe asks: a closed range in the middle of the file.
    let r = Http::new()
        .unwrap()
        .get(&s.url, &[("range", "bytes=100000-165535")])
        .await
        .unwrap();
    assert_eq!(r.status.as_u16(), 206);
    assert_eq!(r.body.len(), 65_536);
    let a = s.ranges.lock().unwrap().clone();
    assert_eq!(
        a,
        [
            "302 /audio.webm",
            "302 /moved/audio.webm",
            "bytes=100000-165535"
        ]
    );
}

#[tokio::test]
async fn get_follows_an_absolute_redirect() {
    let target = server(data(1_000), Behaviour::default()).await;
    let s = server(
        data(1_000),
        Behaviour {
            redirect: 1,
            redirect_status: 307,
            redirect_base: Some(target.url.trim_end_matches("/audio.webm").to_owned()),
            ..Default::default()
        },
    )
    .await;
    let r = Http::new()
        .unwrap()
        .get(&s.url, &[("range", "bytes=0-99")])
        .await
        .unwrap();
    assert_eq!(r.status.as_u16(), 206);
    assert_eq!(target.ranges.lock().unwrap().clone(), ["bytes=0-99"]);
}

#[tokio::test]
async fn get_gives_up_after_five_hops() {
    let s = server(
        data(1_000),
        Behaviour {
            redirect: usize::MAX - 1,
            redirect_depth: 10,
            ..Default::default()
        },
    )
    .await;
    let e = Http::new().unwrap().get(&s.url, &[]).await.unwrap_err();
    assert_eq!(e, "more than 5 redirects");
    // The first request and five redirects followed.
    assert_eq!(s.ranges.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn get_returns_a_redirect_without_location() {
    // Nothing to follow: the caller sees the 302 (the probe then reports "does not stream").
    let s = server(
        data(1_000),
        Behaviour {
            redirect: 1,
            redirect_without_location: true,
            ..Default::default()
        },
    )
    .await;
    let r = Http::new().unwrap().get(&s.url, &[]).await.unwrap();
    assert_eq!(r.status.as_u16(), 302);
}
