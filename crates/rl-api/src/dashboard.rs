//! Built-in admin dashboard (optional `dashboard_password`): an embedded HTML page, a small JSON
//! API over live process memory and a ring buffer of recent log lines.
//!
//! The dashboard has its own password (`dashboard_password`), separate from the node password
//! (which the bot uses): the node password cannot open the dashboard and the dashboard password
//! cannot call the Lavalink API. Password comparison is constant-time and the password is never
//! logged. With no `dashboard_password` set, every dashboard path answers 404.
//!
//! Pages served: `/` or `/dashboard` (the page itself, no data until the password is sent),
//! `GET /dashboard/api/stats` and `GET /dashboard/api/logs` (both need `Authorization: <password>`).
//! Everything the dashboard shows comes from process memory ([`crate::session::State`]) and the
//! log ring buffer below; nothing is read from disk or sent anywhere else.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};

use crate::session::State;

use crate::server::{Reply, error as api_error, json_reply, query_param};

/// The embedded page.
const PAGE: &str = include_str!("dashboard.html");

/// The most log lines kept in memory.
const LOG_CAP: usize = 1500;
/// The longest message kept per log line (characters).
const LOG_MESSAGE_MAX: usize = 4000;

/// The dashboard password. Its `Debug` never shows the password.
#[derive(Clone)]
pub struct DashboardPassword(String);

impl DashboardPassword {
    pub fn new(password: impl Into<String>) -> Self {
        DashboardPassword(password.into())
    }

    /// Constant-time comparison with a candidate password.
    pub fn matches(&self, candidate: &str) -> bool {
        let a = self.0.as_bytes();
        let b = candidate.as_bytes();
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
    }
}

impl fmt::Debug for DashboardPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DashboardPassword(..)")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One log line kept in memory.
struct LogEntry {
    seq: u64,
    time_ms: u64,
    level: String,
    target: String,
    message: String,
}

struct LogStore {
    next_seq: u64,
    entries: VecDeque<LogEntry>,
}

static LOGS: LazyLock<Mutex<LogStore>> = LazyLock::new(|| {
    Mutex::new(LogStore {
        next_seq: 1,
        entries: VecDeque::with_capacity(LOG_CAP),
    })
});

fn clip(text: &str) -> String {
    if text.chars().count() <= LOG_MESSAGE_MAX {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(LOG_MESSAGE_MAX).collect();
    out.push('…');
    out
}

/// Adds one log line to the in-memory ring buffer (called from the tracing layer).
pub fn push_log(level: &str, target: &str, message: String) {
    let mut store = LOGS.lock().unwrap_or_else(|z| z.into_inner());
    let seq = store.next_seq;
    store.next_seq += 1;
    if store.entries.len() >= LOG_CAP {
        store.entries.pop_front();
    }
    store.entries.push_back(LogEntry {
        seq,
        time_ms: now_ms(),
        level: level.to_owned(),
        target: target.to_owned(),
        message: clip(&message),
    });
}

/// Log lines after `after` (or the newest `limit` when `after` is `None`), with the newest seq.
fn logs_json(after: Option<u64>, limit: usize) -> Value {
    let store = LOGS.lock().unwrap_or_else(|z| z.into_inner());
    let mut entries: Vec<&LogEntry> = match after {
        Some(after) => store.entries.iter().filter(|e| e.seq > after).collect(),
        None => store.entries.iter().collect(),
    };
    if after.is_none() && entries.len() > limit {
        entries.drain(..entries.len() - limit);
    } else if after.is_some() && entries.len() > limit {
        entries.drain(..entries.len() - limit);
    }
    let logs: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "seq": e.seq,
                "time": e.time_ms,
                "level": e.level,
                "target": e.target,
                "message": e.message,
            })
        })
        .collect();
    json!({
        "seq": store.next_seq.saturating_sub(1),
        "logs": logs,
    })
}

fn html_page(head_only: bool) -> Reply {
    let body = if head_only {
        Bytes::new()
    } else {
        Bytes::from_static(PAGE.as_bytes())
    };
    let mut r = Response::new(Full::new(body));
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
             connect-src 'self'; img-src data:",
        ),
    );
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    h.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn secure_api(mut r: Reply) -> Reply {
    let h = r.headers_mut();
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn authorized(request: &Request<Incoming>, password: &DashboardPassword) -> bool {
    let Some(value) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    if password.matches(value) {
        return true;
    }
    value
        .strip_prefix("Bearer ")
        .is_some_and(|rest| password.matches(rest))
}

/// Handles `/`, `/dashboard` and `/dashboard/api/*`. Called before the Lavalink authorization:
/// the dashboard uses its own password, not the node password.
pub(crate) fn handle(state: &State, request: Request<Incoming>, path: &str) -> Reply {
    let Some(password) = &state.dashboard_password else {
        return api_error(StatusCode::NOT_FOUND, "Not Found", path);
    };
    let method = request.method().clone();
    let query = request.uri().query().unwrap_or("").to_owned();
    match path {
        "/" | "/dashboard" => match method {
            Method::GET => html_page(false),
            Method::HEAD => html_page(true),
            _ => secure_api(api_error(
                StatusCode::METHOD_NOT_ALLOWED,
                "Method Not Allowed",
                path,
            )),
        },
        "/dashboard/api/stats" => {
            if method != Method::GET && method != Method::HEAD {
                return secure_api(api_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "Method Not Allowed",
                    path,
                ));
            }
            if !authorized(&request, password) {
                return secure_api(api_error(StatusCode::UNAUTHORIZED, "Unauthorized", path));
            }
            let stats = state.dashboard_snapshot();
            if method == Method::HEAD {
                let mut r = secure_api(json_reply(StatusCode::OK, &Value::Null));
                *r.body_mut() = Full::new(Bytes::new());
                r
            } else {
                secure_api(json_reply(StatusCode::OK, &stats))
            }
        }
        "/dashboard/api/logs" => {
            if method != Method::GET {
                return secure_api(api_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "Method Not Allowed",
                    path,
                ));
            }
            if !authorized(&request, password) {
                return secure_api(api_error(StatusCode::UNAUTHORIZED, "Unauthorized", path));
            }
            let after = query_param(&query, "after").and_then(|v| v.parse::<u64>().ok());
            let limit = query_param(&query, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(300)
                .clamp(1, 1000);
            secure_api(json_reply(StatusCode::OK, &logs_json(after, limit)))
        }
        _ => api_error(StatusCode::NOT_FOUND, "Not Found", path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_compare_and_debug() {
        let p = DashboardPassword::new("dashboard-secret");
        assert!(p.matches("dashboard-secret"));
        assert!(!p.matches("dashboard-secre"));
        assert!(!p.matches("dashboard-secret "));
        assert!(!p.matches(""));
        assert_eq!(format!("{p:?}"), "DashboardPassword(..)");
    }

    #[test]
    fn log_ring_and_since() {
        let target = format!("dashboard-test-{}", std::process::id());
        let before = {
            let s = LOGS.lock().unwrap();
            s.next_seq.saturating_sub(1)
        };
        push_log("INFO", &target, "first line".into());
        push_log("WARN", &target, "second line".into());
        let v = logs_json(Some(before), 100);
        let lines: Vec<&Value> = v["logs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["target"] == target.as_str())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["level"], "INFO");
        assert_eq!(lines[1]["message"], "second line");
        assert!(lines[1]["seq"].as_u64().unwrap() > lines[0]["seq"].as_u64().unwrap());

        let last = v["seq"].as_u64().unwrap();
        let empty = logs_json(Some(last), 100);
        assert!(
            empty["logs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l["target"] != target.as_str())
        );
    }
}
