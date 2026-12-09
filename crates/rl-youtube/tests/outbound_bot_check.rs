//! Route planner end to end: YouTube's bot check on the player endpoint marks the address
//! failing like a 429, and the request is sent again from a new connection. (Its own test
//! binary: the outbound settings are process-wide.)

mod support_http;

use std::sync::atomic::Ordering;

use rl_youtube::http::Http;
use rl_youtube::outbound::{self, Settings};
use rl_youtube::route::{IpBlock, RoutePlanner, Strategy};

const BOT: &str = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you're not a bot"}}"#;
const OK: &str = r#"{"playabilityStatus":{"status":"OK"}}"#;

#[tokio::test]
async fn a_bot_check_is_retried_from_a_new_connection() {
    let block = IpBlock::parse("127.0.0.1/32").unwrap();
    outbound::install(Settings {
        proxy: None,
        planner: Some(RoutePlanner::new(block, Strategy::RotateOnBan).unwrap()),
        all_hosts: true,
    })
    .unwrap();
    let http = Http::new().unwrap();
    let url = |s: &support_http::Server| format!("http://{}/youtubei/v1/player", s.addr);
    let body = serde_json::json!({ "videoId": "dQw4w9WgXcQ" });

    let server = support_http::serve_replies(vec![(200, BOT.into()), (200, OK.into())]).await;
    let r = http.post_player(&url(&server), &[], &body).await.unwrap();
    assert_eq!(r.text(), OK);
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    let planner = outbound::planner().unwrap();
    assert!(planner.is_failing("127.0.0.1".parse().unwrap()));
    planner.free_all();

    // Other requests read the same text as an ordinary answer.
    let server = support_http::serve_replies(vec![(200, BOT.into()), (200, OK.into())]).await;
    let r = http.post_json(&url(&server), &[], &body).await.unwrap();
    assert_eq!(r.text(), BOT);
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    assert!(!planner.is_failing("127.0.0.1".parse().unwrap()));
}
