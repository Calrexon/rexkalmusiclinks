use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::warn;

use crate::http::Http;

const TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token";
const DEVICE_CODE_URL: &str = "https://www.youtube.com/o/oauth2/device/code";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthKind {
    Tv,
    AndroidVr,
}

impl OAuthKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tv" => Some(Self::Tv),
            "android-vr" | "androidvr" | "android_vr" | "vr" => Some(Self::AndroidVr),
            _ => None,
        }
    }

    pub fn config_key(self) -> &'static str {
        match self {
            Self::Tv => "youtube_tv_refresh_tokens",
            Self::AndroidVr => "youtube_android_vr_refresh_tokens",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tv => "TV",
            Self::AndroidVr => "AndroidVR",
        }
    }

    fn client_id(self) -> &'static str {
        match self {
            // Public embedded client IDs used by YouTube TV / VR apps.
            Self::Tv => "861556708454-d6dlm3lh05idd8npek18k6be8ba3oc68.apps.googleusercontent.com",
            Self::AndroidVr => {
                "652469312169-4lvs9bnhr9lpns9v451j5oivd81vjvu1.apps.googleusercontent.com"
            }
        }
    }

    fn client_secret(self) -> &'static str {
        match self {
            Self::Tv => "SboVhoG9s0rNafixCSGGKXAT",
            Self::AndroidVr => "3fTWrBJI5Uojm1TK7_iJCW5Z",
        }
    }

    fn scopes(self) -> &'static str {
        match self {
            Self::Tv => "http://gdata.youtube.com https://www.googleapis.com/auth/youtube",
            Self::AndroidVr => "https://www.googleapis.com/auth/youtube",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct YtAuthConfig {
    pub tv_refresh_tokens: Vec<String>,
    pub android_vr_refresh_tokens: Vec<String>,
    pub cookies: String,
    pub cookie_file: String,
}

#[derive(Default)]
struct TokenState {
    access_token: Option<String>,
    expires_at: Option<Instant>,
    next: usize,
}

struct OAuthClient {
    kind: OAuthKind,
    state: tokio::sync::Mutex<TokenState>,
}

impl OAuthClient {
    fn new(kind: OAuthKind) -> Self {
        Self {
            kind,
            state: tokio::sync::Mutex::new(TokenState::default()),
        }
    }

    async fn reset(&self) {
        *self.state.lock().await = TokenState::default();
    }

    async fn access_token(&self, http: &Http, refresh_tokens: &[String]) -> Option<String> {
        if refresh_tokens.is_empty() {
            return None;
        }
        let mut state = self.state.lock().await;
        if let (Some(token), Some(exp)) = (&state.access_token, state.expires_at) {
            if Instant::now() < exp {
                return Some(token.clone());
            }
        }
        let n = refresh_tokens.len();
        for _ in 0..n {
            let i = state.next % n;
            let refresh = refresh_tokens[i].clone();
            match exchange_refresh_token(http, self.kind, &refresh).await {
                Some((token, expires_in)) => {
                    state.access_token = Some(token.clone());
                    state.expires_at = Some(
                        Instant::now() + Duration::from_secs(expires_in.saturating_sub(30).max(1)),
                    );
                    state.next = i;
                    return Some(token);
                }
                None => state.next = (i + 1) % n,
            }
        }
        state.access_token = None;
        state.expires_at = None;
        None
    }

    async fn invalidate(&self, token_count: usize) {
        let mut state = self.state.lock().await;
        state.access_token = None;
        state.expires_at = None;
        if token_count > 0 {
            state.next = (state.next + 1) % token_count;
        }
    }
}

struct Shared {
    tv_tokens: Vec<String>,
    android_vr_tokens: Vec<String>,
    cookie_header: Option<Arc<str>>,
}

pub struct YtAuth {
    tv: OAuthClient,
    android_vr: OAuthClient,
    shared: std::sync::RwLock<Shared>,
}

impl std::fmt::Debug for YtAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("YtAuth")
            .field("tv_tokens", &s.tv_tokens.len())
            .field("android_vr_tokens", &s.android_vr_tokens.len())
            .field("cookies", &s.cookie_header.is_some())
            .finish()
    }
}

impl Default for YtAuth {
    fn default() -> Self {
        Self::from_config(&YtAuthConfig::default())
    }
}

fn filter_refresh_tokens(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .map(|t| t.trim().to_string())
        .filter(|t| t.starts_with("1//"))
        .collect()
}

fn read_cookie_header(config: &YtAuthConfig) -> Option<Arc<str>> {
    let raw = config.cookies.trim();
    if !raw.is_empty() {
        return Some(Arc::from(raw));
    }
    let path = config.cookie_file.trim();
    if path.is_empty() {
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match cookie_header_from_netscape(&text) {
            Some(h) => Some(Arc::from(h.as_str())),
            None => {
                warn!("no youtube.com/google.com cookies found in {path}; cookie auth disabled");
                None
            }
        },
        Err(e) => {
            warn!("could not read cookie file {path} ({e}); cookie auth disabled");
            None
        }
    }
}

fn shared_from_config(config: &YtAuthConfig) -> Shared {
    Shared {
        tv_tokens: filter_refresh_tokens(&config.tv_refresh_tokens),
        android_vr_tokens: filter_refresh_tokens(&config.android_vr_refresh_tokens),
        cookie_header: read_cookie_header(config),
    }
}

impl YtAuth {
    pub fn from_config(config: &YtAuthConfig) -> Self {
        Self {
            tv: OAuthClient::new(OAuthKind::Tv),
            android_vr: OAuthClient::new(OAuthKind::AndroidVr),
            shared: std::sync::RwLock::new(shared_from_config(config)),
        }
    }

    pub async fn reload(&self, config: &YtAuthConfig) -> String {
        let shared = shared_from_config(config);
        let desc = describe_parts(
            &shared.tv_tokens,
            &shared.android_vr_tokens,
            shared.cookie_header.is_some(),
        );
        *self.shared.write().unwrap_or_else(|e| e.into_inner()) = shared;
        self.tv.reset().await;
        self.android_vr.reset().await;
        desc
    }

    pub fn is_configured(&self) -> bool {
        let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
        !s.tv_tokens.is_empty() || !s.android_vr_tokens.is_empty() || s.cookie_header.is_some()
    }

    pub fn oauth_configured(&self) -> bool {
        let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
        !s.tv_tokens.is_empty() || !s.android_vr_tokens.is_empty()
    }

    pub fn describe(&self) -> String {
        let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
        describe_parts(
            &s.tv_tokens,
            &s.android_vr_tokens,
            s.cookie_header.is_some(),
        )
    }

    pub fn cookie_header(&self) -> Option<Arc<str>> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cookie_header
            .clone()
    }

    pub fn has_token(&self, kind: OAuthKind) -> bool {
        let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
        match kind {
            OAuthKind::Tv => !s.tv_tokens.is_empty(),
            OAuthKind::AndroidVr => !s.android_vr_tokens.is_empty(),
        }
    }

    pub async fn bearer(&self, http: &Http, kind: OAuthKind) -> Option<String> {
        let tokens = {
            let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
            match kind {
                OAuthKind::Tv => s.tv_tokens.clone(),
                OAuthKind::AndroidVr => s.android_vr_tokens.clone(),
            }
        };
        match kind {
            OAuthKind::Tv => self.tv.access_token(http, &tokens).await,
            OAuthKind::AndroidVr => self.android_vr.access_token(http, &tokens).await,
        }
    }

    pub async fn invalidate(&self, kind: OAuthKind) {
        let n = {
            let s = self.shared.read().unwrap_or_else(|e| e.into_inner());
            match kind {
                OAuthKind::Tv => s.tv_tokens.len(),
                OAuthKind::AndroidVr => s.android_vr_tokens.len(),
            }
        };
        match kind {
            OAuthKind::Tv => self.tv.invalidate(n).await,
            OAuthKind::AndroidVr => self.android_vr.invalidate(n).await,
        }
    }
}

fn describe_parts(tv: &[String], vr: &[String], cookies: bool) -> String {
    let mut parts = Vec::new();
    if !tv.is_empty() {
        parts.push(format!("TV OAuth ({} token(s))", tv.len()));
    }
    if !vr.is_empty() {
        parts.push(format!("AndroidVR OAuth ({} token(s))", vr.len()));
    }
    if cookies {
        parts.push("cookies".into());
    }
    if parts.is_empty() {
        "none".into()
    } else {
        parts.join(", ")
    }
}

pub fn parse_token_response(body: &Value) -> Option<(String, u64)> {
    let token = body.get("access_token")?.as_str()?.to_string();
    if token.is_empty() {
        return None;
    }
    let expires_in = body
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(3600);
    Some((token, expires_in))
}

fn form_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xF) as usize] as char);
            }
        }
    }
    out
}

pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn exchange_refresh_token(
    http: &Http,
    kind: OAuthKind,
    refresh_token: &str,
) -> Option<(String, u64)> {
    let body = form_body(&[
        ("grant_type", "refresh_token"),
        ("client_id", kind.client_id()),
        ("client_secret", kind.client_secret()),
        ("refresh_token", refresh_token),
    ]);
    let r = http.post_form(TOKEN_URL, &body).await.ok()?;
    if !r.status.is_success() {
        return None;
    }
    parse_token_response(&r.json().ok()?)
}

/// Parse Netscape cookies.txt into `Cookie` header value (youtube/google only).
pub fn cookie_header_from_netscape(text: &str) -> Option<String> {
    let mut pairs = Vec::new();
    for raw in text.lines() {
        let line = raw.strip_prefix("#HttpOnly_").unwrap_or(raw).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 7 {
            continue;
        }
        let domain = fields[0];
        if !domain.contains("youtube.com") && !domain.contains("google.com") {
            continue;
        }
        let (name, value) = (fields[5], fields[6]);
        if !name.is_empty() {
            pairs.push(format!("{name}={value}"));
        }
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

#[derive(Debug, Clone)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub async fn request_device_code(http: &Http, kind: OAuthKind) -> Result<DeviceCode, String> {
    let body = form_body(&[
        ("client_id", kind.client_id()),
        (
            "device_id",
            &format!(
                "rezaletlink-{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
        ),
        ("device_model", "ytlr::"),
        ("scope", kind.scopes()),
    ]);
    let r = http.post_form(DEVICE_CODE_URL, &body).await?;
    if !r.status.is_success() {
        return Err(format!("device code request failed: HTTP {}", r.status));
    }
    let v = r.json()?;
    let device_code = v
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or("missing device_code")?
        .to_string();
    let user_code = v
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or("missing user_code")?
        .to_string();
    let verification_url = v
        .get("verification_url")
        .or_else(|| v.get("verification_uri"))
        .and_then(Value::as_str)
        .unwrap_or("https://www.google.com/device")
        .to_string();
    let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(1800);
    let interval = v
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(1);
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_url,
        expires_in,
        interval,
    })
}

#[derive(Debug)]
pub enum PollResult {
    Pending,
    SlowDown,
    Done(String),
    Failed(String),
}

pub fn classify_poll(v: &Value) -> PollResult {
    if let Some(refresh) = v.get("refresh_token").and_then(Value::as_str) {
        if !refresh.is_empty() {
            return PollResult::Done(refresh.to_string());
        }
    }
    match v.get("error").and_then(Value::as_str).unwrap_or("") {
        "authorization_pending" => PollResult::Pending,
        "slow_down" => PollResult::SlowDown,
        "" => PollResult::Failed("missing refresh_token".into()),
        e => PollResult::Failed(e.into()),
    }
}

pub async fn poll_device_code_once(
    http: &Http,
    kind: OAuthKind,
    device_code: &str,
) -> Result<PollResult, String> {
    let body = form_body(&[
        ("client_id", kind.client_id()),
        ("client_secret", kind.client_secret()),
        ("code", device_code),
        ("grant_type", "http://oauth.net/grant_type/device/1.0"),
    ]);
    let r = http.post_form(TOKEN_URL, &body).await?;
    let v = r.json().unwrap_or_else(|_| Value::Null);
    Ok(classify_poll(&v))
}

/// Interactive CLI flow: prints code, polls until authorized/expired.
pub async fn acquire_oauth_refresh_token(http: &Http, kind: OAuthKind) -> Result<String, String> {
    let dc = request_device_code(http, kind).await?;
    let url = format!("{}?user_code={}", dc.verification_url, dc.user_code);
    println!();
    println!("Authorize RezaletLink for YouTube ({})", kind.label());
    println!("  1. Open:  {}", dc.verification_url);
    println!("  2. Enter: {}", dc.user_code);
    println!("  Direct:   {url}");
    println!("  (code expires in {}s)", dc.expires_in);
    println!();

    let deadline = Instant::now() + Duration::from_secs(dc.expires_in);
    let mut interval = Duration::from_secs(dc.interval);
    while Instant::now() < deadline {
        tokio::time::sleep(interval).await;
        match poll_device_code_once(http, kind, &dc.device_code).await? {
            PollResult::Done(token) => return Ok(token),
            PollResult::Pending => {}
            PollResult::SlowDown => interval += Duration::from_secs(5),
            PollResult::Failed(e) => return Err(format!("authorization failed: {e}")),
        }
    }
    Err("authorization timed out (code expired)".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn token_parse() {
        assert_eq!(
            parse_token_response(&json!({"access_token":"ya29.x","expires_in":3599})),
            Some(("ya29.x".into(), 3599))
        );
        assert_eq!(
            parse_token_response(&json!({"access_token":"ya29.x"})),
            Some(("ya29.x".into(), 3600))
        );
        assert_eq!(
            parse_token_response(&json!({"error":"invalid_grant"})),
            None
        );
        assert_eq!(parse_token_response(&json!({"access_token":""})), None);
    }

    #[test]
    fn form_encode_works() {
        assert_eq!(form_encode("a b+c/d=e&f"), "a%20b%2Bc%2Fd%3De%26f");
        assert_eq!(form_body(&[("a", "1 2"), ("b", "x")]), "a=1%202&b=x");
    }

    #[test]
    fn poll_classify() {
        assert!(matches!(
            classify_poll(&json!({"error":"authorization_pending"})),
            PollResult::Pending
        ));
        assert!(matches!(
            classify_poll(&json!({"error":"slow_down"})),
            PollResult::SlowDown
        ));
        assert!(
            matches!(classify_poll(&json!({"refresh_token":"1//abc"})), PollResult::Done(t) if t=="1//abc")
        );
        assert!(
            matches!(classify_poll(&json!({"error":"access_denied"})), PollResult::Failed(e) if e=="access_denied")
        );
    }

    #[test]
    fn cookie_parse() {
        let t = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t4102444800\tSID\tabc\n#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t4102444800\t__Secure-1PSID\txyz\n.example.com\tTRUE\t/\tFALSE\t4102444800\tother\tnope\n.google.com\tTRUE\t/\tFALSE\t4102444800\tNID\t=nid;\n";
        assert_eq!(
            cookie_header_from_netscape(t).as_deref(),
            Some("SID=abc; __Secure-1PSID=xyz; NID==nid;")
        );
        assert_eq!(cookie_header_from_netscape("# only\n"), None);
    }

    #[test]
    fn config_filter() {
        let cfg = YtAuthConfig {
            tv_refresh_tokens: vec!["bad".into(), "1//ok".into()],
            android_vr_refresh_tokens: vec!["1//vr".into()],
            ..Default::default()
        };
        let a = YtAuth::from_config(&cfg);
        assert!(a.oauth_configured());
        assert!(a.has_token(OAuthKind::Tv));
        assert!(a.has_token(OAuthKind::AndroidVr));
        let d = a.describe();
        assert!(d.contains("TV OAuth (1 token(s))"));
        assert!(!d.contains("1//ok"));
    }
}
