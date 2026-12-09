//! Local signature solver (M8) end to end, without network: the player script is read from the
//! disk cache (`records/player-scripts/74edf1a3-main`, ejs corpus; the test is skipped if missing), the
//! url is rewritten like yt-cipher `resolve_url`.

use std::path::PathBuf;

use rl_youtube::http::Http;
use rl_youtube::innertube::Format;
use rl_youtube::signature::{LocalSolver, Signer};

const PLAYER: &str = "https://www.youtube.com/s/player/74edf1a3/player_ias.vflset/en_US/base.js";

fn format(url: &str, cipher: Option<(&str, &str)>) -> Format {
    Format {
        itag: 251,
        mime: "audio/webm; codecs=\"opus\"".into(),
        bitrate: 0,
        content_length: None,
        duration_ms: None,
        url: cipher.is_none().then(|| url.to_owned()),
        cipher: cipher.map(|(s, sp)| (s.to_owned(), sp.to_owned(), url.to_owned())),
        loudness_db: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_solver_writes_url() {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../records/player-scripts/74edf1a3-main");
    let Ok(script) = std::fs::read(&source) else {
        eprintln!("SKIPPED (file missing): {}", source.display());
        return;
    };
    let disk = std::env::temp_dir().join(format!("rl-signature-{}", std::process::id()));
    std::fs::create_dir_all(&disk).unwrap();
    std::fs::write(disk.join("74edf1a3-main.js"), script).unwrap();

    let local = LocalSolver::new(Http::new().unwrap(), Some(disk.clone()));
    let signer = Signer::local(local.clone());
    assert_eq!(signer.sts(PLAYER).await.unwrap(), 20522);

    let stream = "https://rr1---sn-x.googlevideo.com/videoplayback?expire=1&n=IlLiA21ny7gqA2m4p37&sparams=expire,n&mime=audio%2Fwebm";
    let s = "NJAJEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyyPRt=BM8-XO5tm5hlMCSVpAiEAv7eP3CURqZNSPow8BXXAoazVoXgeMP7gH9BdylHCwgw=gwzz";
    let resolved = signer
        .resolve(&format(stream, Some((s, "sig"))), PLAYER)
        .await
        .unwrap();
    assert_eq!(
        resolved,
        "https://rr1---sn-x.googlevideo.com/videoplayback?expire=1&n=9nRTxrbM1f0yHg&sparams=expire%2Cn&mime=audio%2Fwebm&sig=NJAJEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyyPRt%3DBM8-XO5tm5hzMCSVpAiEAv7eP3CURqZNSPow8BXXAoazVoXgeMP7gH9BdylHCwgw%3Dgwzl"
    );
    // Plain url: only n.
    let plain = signer.resolve(&format(stream, None), PLAYER).await.unwrap();
    assert!(plain.contains("&n=9nRTxrbM1f0yHg&"), "{plain}");
    // Raw resolution (counterpart of yt-cipher decrypt_signature).
    let (sig, n) = local
        .decrypt(PLAYER, "", "eabGFpsUKuWHXGh6FR4")
        .await
        .unwrap();
    assert_eq!((sig.as_str(), n.as_str()), ("", "izmYqDEY6kl7Sg"));
    let _ = std::fs::remove_dir_all(&disk);
}
