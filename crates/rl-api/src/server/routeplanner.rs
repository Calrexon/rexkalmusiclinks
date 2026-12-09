//! `/v4/routeplanner/*` (only with the server password).

use hyper::StatusCode;
use serde_json::Value;
use tracing::info;

use crate::auth::Caller;

use super::{Reply, empty, error, json_reply};

/// Route planner endpoints change how the whole server connects: only with the password.
pub(super) fn route_forbidden(caller: &Caller, path: &str) -> Option<Reply> {
    caller.is_some().then(|| {
        error(
            StatusCode::FORBIDDEN,
            "The route planner is only available with the server password",
            path,
        )
    })
}

/// `GET /v4/routeplanner/status`: Lavalink's body, 204 when `ip_block` is not set.
pub(super) fn route_status(caller: &Caller, y: &str) -> Reply {
    if let Some(r) = route_forbidden(caller, y) {
        return r;
    }
    match rl_youtube::outbound::planner() {
        Some(p) => json_reply(StatusCode::OK, &p.status()),
        None => empty(StatusCode::NO_CONTENT),
    }
}

/// `POST /v4/routeplanner/free/address` (`{"address": "…"}`) and `/free/all`: 204.
pub(super) fn route_free(caller: &Caller, which: &str, body: &[u8], y: &str) -> Reply {
    if let Some(r) = route_forbidden(caller, y) {
        return r;
    }
    if which != "address" && which != "all" {
        return error(StatusCode::NOT_FOUND, "Not Found", y);
    }
    let Some(planner) = rl_youtube::outbound::planner() else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Can't access disabled route planner",
            y,
        );
    };
    if which == "all" {
        planner.free_all();
        info!("route planner: all failing addresses freed");
        return empty(StatusCode::NO_CONTENT);
    }
    let address = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["address"].as_str().map(str::to_owned));
    let Some(address) = address else {
        return error(
            StatusCode::BAD_REQUEST,
            "body must be {\"address\": \"…\"}",
            y,
        );
    };
    // Lavalink shows addresses as "/1.2.3.4"; take them back either way.
    match address
        .trim()
        .trim_start_matches('/')
        .parse::<std::net::IpAddr>()
    {
        Ok(ip) => {
            planner.free(ip);
            info!(address = %ip, "route planner: address freed");
            empty(StatusCode::NO_CONTENT)
        }
        Err(_) => error(
            StatusCode::BAD_REQUEST,
            &format!("{address:?} is not an IP address"),
            y,
        ),
    }
}
