//! `rl-tools yt --compare N` (M8): on the live player, compares our own signature solver
//! (`rl-signature`) with yt-cipher: `sts`, N random `n`/`sig` inputs (yt-cipher
//! `/decrypt_signature`) and the fully resolved URL of the video's real formats (`/resolve_url`).

use anyhow::bail;
use rl_youtube::cipher::Cipher;
use rl_youtube::innertube::{Client, InnerTube};
use rl_youtube::signature::LocalSolver;
use tracing::{info, warn};

/// Random `[A-Za-z0-9_-]` text (optionally with `=` too).
fn random(length: usize, with_equals: bool) -> String {
    use rand_core::RngCore;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_=";
    let n = if with_equals {
        ALPHABET.len()
    } else {
        ALPHABET.len() - 1
    };
    (0..length)
        .map(|_| ALPHABET[rand_core::OsRng.next_u32() as usize % n] as char)
        .collect()
}

#[derive(Default)]
struct Counter {
    same: usize,
    different: usize,
    both_failed: usize,
}

impl Counter {
    fn count(&mut self, equal: bool) {
        if equal {
            self.same += 1;
        } else {
            self.different += 1;
        }
    }
}

pub async fn compare(
    yt: &InnerTube,
    local: &LocalSolver,
    remote: &Cipher,
    count: usize,
    video: &str,
) -> anyhow::Result<()> {
    let script = yt.player_script_url().await.map_err(anyhow::Error::msg)?;
    let t = std::time::Instant::now();
    let key = local.prepare(&script).await.map_err(anyhow::Error::msg)?;
    info!(
        %script,
        %key,
        ms = t.elapsed().as_millis() as u64,
        "local solver ready (download + preprocessing)"
    );
    let mut c = Counter::default();

    let (sts_local, sts_remote) = (local.sts(&script).await, remote.sts(&script).await);
    let equal = matches!((&sts_local, &sts_remote), (Ok(a), Ok(b)) if a == b);
    c.count(equal);
    info!(equal, local = ?sts_local, yt_cipher = ?sts_remote, "sts");

    for i in 0..count {
        let n = random(16 + i % 5, false);
        let sig = random(100 + i % 12, true);
        let t = std::time::Instant::now();
        let l = local.decrypt(&script, &sig, &n).await;
        let local_us = t.elapsed().as_micros() as u64;
        let t = std::time::Instant::now();
        let r = remote.decrypt(&script, &sig, &n).await;
        let yt_cipher_us = t.elapsed().as_micros() as u64;
        match (&l, &r) {
            (Ok((ls, ln)), Ok((rs, rn))) => {
                c.count(ln == rn);
                c.count(ls == rs);
                if ln == rn && ls == rs {
                    info!(i, %n, local_us, yt_cipher_us, "n and sig SAME");
                } else {
                    warn!(i, %n, %sig, local_n = %ln, remote_n = %rn, local_sig = %ls, remote_sig = %rs, "DIFFERENT");
                }
            }
            // If random input failed in both it does not count as a difference (both rejected it).
            (Err(le), Err(re)) => {
                c.both_failed += 1;
                info!(i, %n, %sig, local = %le, yt_cipher = %re, "both failed");
            }
            _ => {
                c.count(false);
                warn!(i, %n, %sig, local = ?l, yt_cipher = ?r, "only one failed");
            }
        }
    }

    // Real formats: ciphered / n-carrying URLs of the clients that need the script, with both solvers.
    let sts = sts_local.ok();
    if let Err(e) = yt.ensure_visitor().await {
        warn!("visitor id: {e}");
    }
    for client in Client::ALL.into_iter().filter(|i| i.needs_player_script()) {
        let p = match yt.player(client, video, sts).await {
            Ok(p) => p,
            Err(e) => {
                warn!(client = client.name(), "player request: {e}");
                continue;
            }
        };
        let formats: Vec<_> = p
            .formats
            .iter()
            .filter(|f| f.cipher.is_some() || f.url.is_some())
            .take(4)
            .collect();
        if formats.is_empty() {
            info!(client = client.name(), status = %p.status, sabr = p.sabr, "no format with a URL");
        }
        for f in formats {
            let (l, r) = (
                local.resolve(f, &script).await,
                remote.resolve(f, &script).await,
            );
            let equal = matches!((&l, &r), (Ok(a), Ok(b)) if a == b);
            if l.is_err() && r.is_err() {
                c.both_failed += 1;
                info!(client = client.name(), itag = f.itag, local = ?l, yt_cipher = ?r, "full URL: both failed");
                continue;
            }
            c.count(equal);
            if equal {
                info!(
                    client = client.name(),
                    itag = f.itag,
                    ciphered = f.cipher.is_some(),
                    "full URL SAME"
                );
            } else {
                warn!(client = client.name(), itag = f.itag, local = ?l, yt_cipher = ?r, "full URL DIFFERENT");
            }
        }
    }
    info!(
        same = c.same,
        different = c.different,
        both_failed = c.both_failed,
        "comparison result"
    );
    if c.different > 0 {
        bail!("{} comparisons did not match", c.different);
    }
    Ok(())
}
