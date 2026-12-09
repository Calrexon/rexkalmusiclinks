//! Source requests through a SOCKS5 proxy, end to end. (Its own test binary: the outbound
//! settings are process-wide.)

mod support_http;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rl_youtube::download::{Config, Downloader};
use rl_youtube::http::Http;
use rl_youtube::outbound::{self, Proxy, Settings};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// SOCKS5 without authentication; only IPv4 and name targets. Counts the tunnels.
async fn socks5() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let tunnels = Arc::new(AtomicUsize::new(0));
    let t = tunnels.clone();
    tokio::spawn(async move {
        loop {
            let (mut c, _) = l.accept().await.unwrap();
            let t = t.clone();
            tokio::spawn(async move {
                let mut g = [0u8; 3];
                c.read_exact(&mut g).await.unwrap();
                c.write_all(&[5, 0]).await.unwrap();
                let mut req = [0u8; 4];
                c.read_exact(&mut req).await.unwrap();
                let target = match req[3] {
                    1 => {
                        let mut a = [0u8; 6];
                        c.read_exact(&mut a).await.unwrap();
                        format!(
                            "{}.{}.{}.{}:{}",
                            a[0],
                            a[1],
                            a[2],
                            a[3],
                            u16::from_be_bytes([a[4], a[5]])
                        )
                    }
                    3 => {
                        let n = c.read_u8().await.unwrap() as usize;
                        let mut a = vec![0u8; n + 2];
                        c.read_exact(&mut a).await.unwrap();
                        format!(
                            "{}:{}",
                            String::from_utf8_lossy(&a[..n]),
                            u16::from_be_bytes([a[n], a[n + 1]])
                        )
                    }
                    other => panic!("address type {other}"),
                };
                let mut up = TcpStream::connect(target).await.unwrap();
                c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                t.fetch_add(1, Ordering::SeqCst);
                tokio::io::copy_bidirectional(&mut c, &mut up).await.ok();
            });
        }
    });
    (addr, tunnels)
}

#[tokio::test]
async fn sources_go_through_the_proxy() {
    let (proxy, tunnels) = socks5().await;
    outbound::install(Settings {
        proxy: Some(Proxy::parse(&format!("socks5h://{proxy}")).unwrap()),
        planner: None,
        all_hosts: true,
    })
    .unwrap();
    let server = support_http::serve(&[200]).await;

    // InnerTube-style requests (the proxy resolves the name).
    let r = Http::new()
        .unwrap()
        .get(&format!("http://localhost:{}/a", server.addr.port()), &[])
        .await
        .unwrap();
    assert_eq!(r.text(), "ok");
    assert_eq!(tunnels.load(Ordering::SeqCst), 1);

    // Audio downloads too.
    let d = Downloader::new(Config::default()).unwrap();
    let mut s = d.stream(format!("http://{}/b", server.addr).parse().unwrap(), 0);
    let mut got = Vec::new();
    while let Some(c) = s.next_chunk().await {
        got.extend_from_slice(&c.unwrap());
    }
    assert_eq!(got, b"ok");
    assert_eq!(tunnels.load(Ordering::SeqCst), 2);
}
