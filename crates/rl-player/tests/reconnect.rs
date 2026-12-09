//! A voice connection that drops is opened again with the same voice info, at most
//! `MAX_RECONNECTS` (3) times in a row, against a local gateway that accepts the WebSocket and
//! then drops it without a close frame.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rl_player::{Player, PlayerEvent, Shared};
use rl_voice::VoiceInfo;
use tokio::net::TcpListener;

#[tokio::test]
async fn a_dropped_connection_is_opened_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let opened = Arc::new(AtomicU32::new(0));
    let count = opened.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            // The upgrade succeeds, then the connection is dropped (no close frame).
            if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
                drop(ws);
            }
        }
    });
    let http = rl_youtube::http::Http::new().unwrap();
    let shared = Shared::new(rl_youtube::youtube::YouTube::new(http, None), 15)
        .with_voice_allow_private(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let player = Player::new(1, 2, shared, tx);
    player.voice_info_with_channel(
        VoiceInfo {
            guild_id: "1".into(),
            user_id: "2".into(),
            session_id: "s".into(),
            token: "t".into(),
            endpoint: format!("ws://127.0.0.1:{port}"),
        },
        Some(3),
    );
    // The first connection and three more (1 + 2 + 4 s apart), then no more.
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert_eq!(opened.load(Ordering::SeqCst), 4);
    // Every drop is still told to the bot (WebSocketClosedEvent 1006).
    let mut closes = 0;
    while let Ok(e) = rx.try_recv() {
        if let PlayerEvent::VoiceClosed {
            code, by_remote, ..
        } = e
        {
            assert_eq!((code, by_remote), (1006, true));
            closes += 1;
        }
    }
    assert_eq!(closes, 4);
    // New voice info from the bot starts over.
    player.voice_info(VoiceInfo {
        guild_id: "1".into(),
        user_id: "2".into(),
        session_id: "s2".into(),
        token: "t".into(),
        endpoint: format!("ws://127.0.0.1:{port}"),
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(opened.load(Ordering::SeqCst), 6);
}
