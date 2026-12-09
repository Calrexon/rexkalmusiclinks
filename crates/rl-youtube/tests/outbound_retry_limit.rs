//! Route planner with `ip_retry_limit = 0`: a 429 marks the address failing but is not sent again.
//! (Its own test binary: the outbound settings are process-wide.)

mod support_http;

use std::sync::atomic::Ordering;

use rl_youtube::http::Http;
use rl_youtube::outbound::{self, Settings};
use rl_youtube::route::{IpBlock, RoutePlanner, Strategy};

#[tokio::test]
async fn no_resend_with_a_zero_retry_limit() {
    let block = IpBlock::parse("127.0.0.1/32").unwrap();
    outbound::install(Settings {
        proxy: None,
        planner: Some(
            RoutePlanner::new(block, Strategy::RotateOnBan)
                .unwrap()
                .with_retry_limit(0),
        ),
        all_hosts: true,
    })
    .unwrap();
    let server = support_http::serve(&[429, 200]).await;
    let r = Http::new()
        .unwrap()
        .get(&format!("http://{}/x", server.addr), &[])
        .await
        .unwrap();
    assert_eq!(r.status.as_u16(), 429);
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    assert!(
        outbound::planner()
            .unwrap()
            .is_failing("127.0.0.1".parse().unwrap())
    );
}
