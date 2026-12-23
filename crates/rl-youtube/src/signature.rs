//! Signature solver choice (M8): our own solver (`rl-signature`, inside the program) or yt-cipher
//! (remote HTTP service). Both do the same two jobs: the player script's `sts` and the format's
//! playable url (`s` → signature, `n` → resolved `n`; the url is written exactly like yt-cipher
//! `resolveUrl`, see `rl_signature::url`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rl_signature::{Config, Player, Solver};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::cipher::Cipher;
use crate::http::Http;
use crate::innertube::Format;

/// Browser identity of the player script request.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";

/// The solver inside the program: downloads the script (optional disk cache), solves with
/// `rl-signature`.
#[derive(Clone)]
pub struct LocalSolver {
    http: Arc<Http>,
    solver: Solver,
    /// So the same player is not downloaded and prepared twice at the same time.
    lock: Arc<Mutex<()>>,
}

impl LocalSolver {
    /// `disk`: folder of raw player scripts (`<id>-<variant>.js`); `None` memory only.
    pub fn new(http: Http, disk: Option<PathBuf>) -> Self {
        Self::with_config(
            http,
            Config {
                disk,
                ..Config::default()
            },
        )
    }

    pub fn with_config(http: Http, config: Config) -> Self {
        LocalSolver {
            http: Arc::new(http),
            solver: Solver::new(config),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn solver(&self) -> &Solver {
        &self.solver
    }

    /// Prepares the player (from disk or the network if not in memory); returns the cache key.
    pub async fn prepare(&self, player: &str) -> Result<String, String> {
        let p = Player::from_url(player)?;
        let key = p.key();
        if self.solver.is_ready(&key) {
            return Ok(key);
        }
        let _l = self.lock.lock().await;
        if self.solver.is_ready(&key) {
            return Ok(key);
        }
        let t = Instant::now();
        let (script, source) = match self.solver.from_disk(&key) {
            Some(b) => (b, "disk"),
            None => {
                let url = p.url();
                let c = self.http.get(&url, &[("user-agent", USER_AGENT)]).await?;
                if !c.status.is_success() {
                    return Err(format!(
                        "could not download player script: HTTP {} {url}",
                        c.status
                    ));
                }
                (c.text(), "network")
            }
        };
        let download_ms = t.elapsed().as_millis() as u64;
        let s = self.solver.clone();
        let k = key.clone();
        let info = tokio::task::spawn_blocking(move || s.prepare(&k, &script))
            .await
            .map_err(|e| format!("preprocessing task: {e}"))??;
        info!(
            key,
            source,
            download_ms,
            preprocess_ms = info.preprocess_time.as_millis() as u64,
            sts = ?info.sts,
            candidates = info.candidates.len(),
            "local signature solver: player ready"
        );
        Ok(key)
    }

    pub async fn sts(&self, player: &str) -> Result<u64, String> {
        let k = self.prepare(player).await?;
        self.solver
            .sts(&k)
            .ok_or_else(|| "no signatureTimestamp in player script".into())
    }

    /// Raw resolution: empty input returns empty (like yt-cipher `decrypt_signature`).
    pub async fn decrypt(
        &self,
        player: &str,
        s: &str,
        n: &str,
    ) -> Result<(String, String), String> {
        let k = self.prepare(player).await?;
        let s = if s.is_empty() {
            String::new()
        } else {
            self.solver.sig(&k, s).await?
        };
        let n = if n.is_empty() {
            String::new()
        } else {
            self.solver.n(&k, n).await?
        };
        Ok((s, n))
    }

    /// Playable url; `url`/`s`/`sp` correspond to the yt-cipher `resolve_url` fields.
    pub async fn resolve_url(
        &self,
        player: &str,
        url: &str,
        s: &str,
        sp: Option<&str>,
    ) -> Result<String, String> {
        let k = self.prepare(player).await?;
        let signature = if s.is_empty() {
            None
        } else {
            Some(self.solver.sig(&k, s).await?)
        };
        let old_n = rl_signature::url::Url::parse(url)
            .get("n")
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        let n = match old_n {
            Some(n) => Some(self.solver.n(&k, &n).await?),
            None => None,
        };
        Ok(rl_signature::url::rewrite(
            url,
            signature.as_deref().map(|i| (i, sp)),
            n.as_deref(),
        ))
    }

    /// Playable url of the format (same request as the yt-cipher client `Cipher::resolve`).
    pub async fn resolve(&self, format: &Format, player: &str) -> Result<String, String> {
        match (&format.cipher, &format.url) {
            (Some((s, sp, u)), _) => self.resolve_url(player, u, s, Some(sp)).await,
            (None, Some(u)) => self.resolve_url(player, u, "", None).await,
            (None, None) => Err("format has no url (SABR?)".into()),
        }
    }
}

/// The signature solver to use.
#[derive(Clone)]
pub enum Signer {
    /// yt-cipher (remote HTTP).
    Remote(Cipher),
    /// Our own solver; if `fallback` is set, yt-cipher is asked when the local one fails.
    Local {
        local: LocalSolver,
        fallback: Option<Cipher>,
    },
}

impl Signer {
    pub fn local(local: LocalSolver) -> Self {
        Signer::Local {
            local,
            fallback: None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Signer::Remote(_) => "yt-cipher",
            Signer::Local { fallback: None, .. } => "local",
            Signer::Local {
                fallback: Some(_), ..
            } => "local (yt-cipher fallback)",
        }
    }

    /// Live signature engines of the local solver; `None` with yt-cipher only.
    pub fn engines(&self) -> Option<usize> {
        match self {
            Signer::Remote(_) => None,
            Signer::Local { local, .. } => Some(local.solver().engines()),
        }
    }

    pub async fn sts(&self, player: &str) -> Result<u64, String> {
        match self {
            Signer::Remote(c) => c.sts(player).await,
            Signer::Local { local, fallback } => match local.sts(player).await {
                Ok(s) => Ok(s),
                Err(e) => match fallback {
                    Some(c) => {
                        warn!("local solver could not give sts, asking yt-cipher: {e}");
                        c.sts(player).await
                    }
                    None => Err(e),
                },
            },
        }
    }

    pub async fn resolve(&self, format: &Format, player: &str) -> Result<String, String> {
        match self {
            Signer::Remote(c) => c.resolve(format, player).await,
            Signer::Local { local, fallback } => match local.resolve(format, player).await {
                Ok(u) => Ok(u),
                Err(e) => match fallback {
                    Some(c) => {
                        warn!("local solver could not resolve the url, asking yt-cipher: {e}");
                        c.resolve(format, player).await
                    }
                    None => Err(e),
                },
            },
        }
    }
}

impl From<Cipher> for Signer {
    fn from(c: Cipher) -> Self {
        Signer::Remote(c)
    }
}
