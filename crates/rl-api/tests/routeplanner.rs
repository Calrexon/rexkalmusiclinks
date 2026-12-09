//! `/v4/routeplanner/*` (Lavalink's route planner API). Its own test binary: the outbound
//! settings are process-wide.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rl_api::fake::{FakeFactory, FakeSource};
use rl_api::{Config, Server};
use rl_youtube::outbound::{self, Settings};
use rl_youtube::route::{IpBlock, RoutePlanner, Strategy};
use serde_json::{Value, json};
use tokio::net::TcpStream;

const PASSWORD: &str = "secret-password";

async fn request(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(connection);
    let request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("authorization", PASSWORD)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        )))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let b = response.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&b).unwrap_or(Value::Null);
    (status, v)
}

#[tokio::test]
async fn route_planner_api() {
    let config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    let s = Server::start(
        config,
        Arc::new(FakeFactory::new()),
        Arc::new(FakeSource::new(vec![])),
    )
    .await
    .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());

    // Before anything is installed: as Lavalink without a route planner.
    let (status, _) = request(addr, "GET", "/v4/routeplanner/status", None).await;
    assert_eq!(status, 204);
    let (status, v) = request(addr, "POST", "/v4/routeplanner/free/all", None).await;
    assert_eq!(status, 500);
    assert_eq!(v["message"], "Can't access disabled route planner");

    let planner = RoutePlanner::new(
        IpBlock::parse("2001:db8:1::/64").unwrap(),
        Strategy::RotateOnBan,
    )
    .unwrap();
    let current = planner.pick();
    planner.mark_failing(current);
    outbound::install(Settings {
        proxy: None,
        planner: Some(planner),
        all_hosts: false,
    })
    .unwrap();

    let (status, v) = request(addr, "GET", "/v4/routeplanner/status", None).await;
    assert_eq!(status, 200);
    assert_eq!(v["class"], "RotatingIpRoutePlanner");
    assert_eq!(v["details"]["ipBlock"]["type"], "Inet6Address");
    assert_eq!(v["details"]["ipBlock"]["size"], "18446744073709551616");
    let failing = &v["details"]["failingAddresses"][0];
    assert_eq!(failing["failingAddress"], format!("/{current}"));
    assert!(failing["failingTimestamp"].is_u64());
    assert!(v["details"]["rotateIndex"].is_string());

    // Lavalink's "/addr" form is taken too.
    let (status, _) = request(
        addr,
        "POST",
        "/v4/routeplanner/free/address",
        Some(json!({ "address": format!("/{current}") })),
    )
    .await;
    assert_eq!(status, 204);
    let (_, v) = request(addr, "GET", "/v4/routeplanner/status", None).await;
    assert_eq!(v["details"]["failingAddresses"], json!([]));

    let (status, _) = request(
        addr,
        "POST",
        "/v4/routeplanner/free/address",
        Some(json!({ "address": "nope" })),
    )
    .await;
    assert_eq!(status, 400);
    let (status, _) = request(addr, "POST", "/v4/routeplanner/free/address", None).await;
    assert_eq!(status, 400);
    let (status, _) = request(addr, "POST", "/v4/routeplanner/free/all", None).await;
    assert_eq!(status, 204);
    let (status, _) = request(addr, "DELETE", "/v4/routeplanner/status", None).await;
    assert_eq!(status, 405);
    let (status, _) = request(addr, "POST", "/v4/routeplanner/free/other", None).await;
    assert_eq!(status, 404);
}
