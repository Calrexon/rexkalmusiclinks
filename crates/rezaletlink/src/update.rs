//! New-version notice: at startup and once a day, ask rezaletlink.com for the latest release and
//! log a warning if it is newer than this build. Off with `update_check = false`.
//!
//! The request goes to rezaletlink.com/latest.json (`{"version", "url"}`) with only a
//! `User-Agent: rezaletlink/<version>` header; nothing about the server or its users is sent.
//! Errors are logged at debug level and retried the next day.
use std::time::Duration;

use tracing::{debug, info, warn};

/// Served by the website from the release it offers for download (the GitHub repository is
/// offline, so its releases API is not asked any more).
const LATEST: &str = "https://rezaletlink.com/latest.json";
const FIRST_CHECK: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// `x.y.z` (a leading `v` and anything after `-` or `+` are ignored).
fn parse(version: &str) -> Option<(u64, u64, u64)> {
    let v = version.trim().trim_start_matches('v');
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// The latest release's version if it is newer than `current`.
pub fn newer(current: &str, latest_tag: &str) -> Option<String> {
    let (c, l) = (parse(current)?, parse(latest_tag)?);
    (l > c).then(|| latest_tag.trim().trim_start_matches('v').to_owned())
}

/// `(version, download page)` of the latest release.
pub(crate) async fn latest(http: &rl_youtube::http::Http) -> Result<(String, String), String> {
    let agent = concat!("rezaletlink/", env!("CARGO_PKG_VERSION"));
    let r = http
        .get(
            LATEST,
            &[("user-agent", agent), ("accept", "application/json")],
        )
        .await?;
    if !r.status.is_success() {
        return Err(format!("HTTP {}", r.status));
    }
    let v = r.json()?;
    let tag = v["version"].as_str().ok_or("no version")?.to_owned();
    let url = v["url"].as_str().unwrap_or_default().to_owned();
    Ok((tag, url))
}

pub fn start(http: rl_youtube::http::Http) {
    tokio::spawn(async move {
        let current = env!("CARGO_PKG_VERSION");
        let mut told: Option<String> = None;
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            match latest(&http).await {
                Ok((tag, url)) => match newer(current, &tag) {
                    // Once per new version, not every day.
                    Some(v) if told.as_deref() != Some(v.as_str()) => {
                        warn!(current, latest = %v, %url, "a newer RezaletLink is available");
                        told = Some(v);
                    }
                    Some(_) => {}
                    None => info!(current, latest = %tag, "RezaletLink is up to date"),
                },
                Err(e) => debug!("update check failed: {e}"),
            }
            tokio::time::sleep(INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert_eq!(newer("1.0.2", "v1.0.3"), Some("1.0.3".into()));
        assert_eq!(newer("1.0.2", "v1.1.0"), Some("1.1.0".into()));
        assert_eq!(newer("1.0.9", "v1.0.10"), Some("1.0.10".into()));
        assert_eq!(newer("1.0.2", "v2.0.0"), Some("2.0.0".into()));
        assert_eq!(newer("1.0.2", "v1.0.2"), None);
        assert_eq!(newer("1.0.2", "v1.0.1"), None);
        assert_eq!(newer("1.0.2", "1.0.3"), Some("1.0.3".into()));
        // Pre-release suffixes count as their base version; garbage is no notice.
        assert_eq!(newer("1.0.2", "v1.0.3-rc.1"), Some("1.0.3-rc.1".into()));
        assert_eq!(newer("1.0.2", "nightly"), None);
        assert_eq!(newer("1.0.2", "v1.0"), None);
        assert_eq!(newer("1.0.2", "v1.0.2.1"), None);
    }
}
