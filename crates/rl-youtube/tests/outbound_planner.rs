//! Route planner end to end: a 429 marks the address failing and the request is sent again on a
//! new connection. (Its own test binary: the outbound settings are process-wide.)

mod support_http;

use std::sync::atomic::Ordering;

use rl_youtube::http::Http;
use rl_youtube::outbound::{self, Settings};
use rl_youtube::route::{IpBlock, RoutePlanner, Strategy};

#[tokio::test]
async fn a_429_is_retried_from_a_new_connection() {
    let block = IpBlock::parse("127.0.0.1/32").unwrap();
    outbound::install(Settings {
        proxy: None,
        planner: Some(RoutePlanner::new(block, Strategy::RotateOnBan).unwrap()),
        all_hosts: true,
    })
    .unwrap();
    let server = support_http::serve(&[429, 200]).await;
    let http = Http::new().unwrap();
    let r = http
        .get(&format!("http://{}/x", server.addr), &[])
        .await
        .unwrap();
    assert_eq!(r.status.as_u16(), 200);
    assert_eq!(r.text(), "ok");
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    // The connection that got the 429 was not reused.
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    let planner = outbound::planner().unwrap();
    assert!(planner.is_failing("127.0.0.1".parse().unwrap()));
    let status = planner.status();
    assert_eq!(
        status["details"]["failingAddresses"][0]["failingAddress"],
        "/127.0.0.1"
    );
    planner.free_all();
    assert!(!planner.is_failing("127.0.0.1".parse().unwrap()));
    assert!(outbound::install(Settings::default()).is_err(), "only once");
}
