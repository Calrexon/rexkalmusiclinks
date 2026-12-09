//! yt-cipher client (minipc `C:\yt-cipher`, `127.0.0.1:8001`): resolves `s` and `n` with the
//! player script. Since M8 the fallback path (the main path is `signature::LocalSolver`, see
//! `signature::Signer`). API (yt-cipher `server.ts`): `POST /get_sts {player_url}` → `{sts}`,
//! `POST /resolve_url {stream_url, player_url, encrypted_signature, signature_key}` →
//! `{resolved_url}`, `POST /decrypt_signature {player_url, encrypted_signature, n_param}` →
//! `{decrypted_signature, decrypted_n_sig}`. The authorization header is the raw key.

use std::path::Path;

use serde_json::json;

use crate::http::Http;
use crate::innertube::Format;

#[derive(Clone)]
pub struct Cipher {
    http: Http,
    base: String,
    key: Option<String>,
}

impl Cipher {
    pub fn new(http: Http, base: impl Into<String>, key: Option<String>) -> Self {
        Cipher {
            http,
            base: base.into().trim_end_matches('/').to_owned(),
            key,
        }
    }

    /// Reads `API_TOKEN` from yt-cipher's `.env` file (the value is never logged).
    pub fn read_key(path: &Path) -> Result<Option<String>, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("could not read {}: {e}", path.display()))?;
        Ok(text
            .trim_start_matches('\u{feff}')
            .lines()
            .find_map(|s| s.trim().strip_prefix("API_TOKEN="))
            .map(|d| d.trim().trim_matches('"').trim_matches('\'').to_owned())
            .filter(|d| !d.is_empty()))
    }

    async fn ask(&self, path: &str, body: serde_json::Value) -> Result<serde_json::Value, String> {
        let mut h: Vec<(&str, &str)> = vec![("user-agent", "rezaletlink")];
        if let Some(k) = &self.key {
            h.push(("authorization", k));
        }
        let c = self
            .http
            .post_json(&format!("{}{path}", self.base), &h, &body)
            .await
            .map_err(|e| format!("yt-cipher {path}: {e}"))?;
        if !c.status.is_success() {
            return Err(format!(
                "yt-cipher {path}: HTTP {} {}",
                c.status,
                c.text().chars().take(200).collect::<String>()
            ));
        }
        c.json()
    }

    /// signatureTimestamp of the player script.
    pub async fn sts(&self, player: &str) -> Result<u64, String> {
        let v = self
            .ask("/get_sts", json!({ "player_url": player }))
            .await?;
        v["sts"]
            .as_u64()
            .or_else(|| v["sts"].as_str().and_then(|s| s.parse().ok()))
            .ok_or_else(|| format!("yt-cipher: no sts: {v}"))
    }

    /// Playable url of the format: the signature is resolved if `s` exists, `n` if `n` exists.
    pub async fn resolve(&self, format: &Format, player: &str) -> Result<String, String> {
        let (url, s, sp) = match (&format.cipher, &format.url) {
            (Some((s, sp, u)), _) => (u.clone(), s.clone(), Some(sp.clone())),
            (None, Some(u)) => (u.clone(), String::new(), None),
            (None, None) => return Err("format has no url (SABR?)".into()),
        };
        let mut g = json!({ "stream_url": url, "player_url": player, "encrypted_signature": s });
        if let Some(sp) = sp {
            g["signature_key"] = json!(sp);
        }
        let v = self.ask("/resolve_url", g).await?;
        v["resolved_url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("yt-cipher: no resolved_url: {v}"))
    }

    /// Raw resolution (for comparison): (decrypted signature, decrypted n); empty input returns
    /// empty.
    pub async fn decrypt(
        &self,
        player: &str,
        s: &str,
        n: &str,
    ) -> Result<(String, String), String> {
        let v = self
            .ask(
                "/decrypt_signature",
                json!({ "player_url": player, "encrypted_signature": s, "n_param": n }),
            )
            .await?;
        let get = |k: &str| v[k].as_str().map(str::to_owned);
        match (get("decrypted_signature"), get("decrypted_n_sig")) {
            (Some(a), Some(b)) => Ok((a, b)),
            _ => Err(format!(
                "yt-cipher decrypt_signature: unexpected response: {v}"
            )),
        }
    }
}
