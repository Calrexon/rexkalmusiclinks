//! Players survive a restart (`state_file`): sessions with resuming on and their players are
//! written to a file every few seconds and on shutdown; at startup they are brought back. Each
//! player reconnects to Discord with the voice info it had (a fresh Identify with the same token
//! and session id, as after a dropped voice connection) and plays its track on from where it was.
//! The client then takes the session over with its `Session-Id` as after any disconnect
//! (`resumed: true`); if it does not within the session's timeout, the session is destroyed as
//! usual.
//!
//! Nothing here is a second code path for players: a restored player is a PATCH built from the
//! saved fields, run through the same steps as the REST one.
//!
//! The file holds voice tokens and the bots' `userData`: it is written owner-only on Unix, replaced
//! atomically, never logged, deleted once read, and ignored when older than [`MAX_AGE`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{info, warn};

use crate::player::{PlayerUpdate, now_ms};
use crate::session::State;

/// Format of the file.
const VERSION: u64 = 1;
/// A file older than this is ignored: its voice sessions are long gone.
pub const MAX_AGE: Duration = Duration::from_secs(10 * 60);
/// How often the file is written while running.
pub const INTERVAL: Duration = Duration::from_secs(5);
/// Restored tracks are looked up this far apart, not all at once: a burst of lookups at startup
/// made YouTube ask "confirm you're not a bot" for some of them (08.12.2026, 3 of 14 at a switch).
const START_GAP: Duration = Duration::from_millis(400);
/// ... and all within this time, however many there are.
const START_SPREAD: Duration = Duration::from_secs(20);

/// The current state as the file holds it.
pub(crate) fn snapshot(state: &State) -> Value {
    json!({
        "version": VERSION,
        "savedAt": now_ms(),
        "sessions": state.saved_sessions(),
    })
}

/// Writes the state (or removes the file when there is nothing to restore).
pub(crate) fn save(state: &State, path: &Path) -> std::io::Result<()> {
    let v = snapshot(state);
    if v["sessions"].as_array().is_none_or(Vec::is_empty) {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = path.with_extension("tmp");
    write_private(&tmp, v.to_string().as_bytes())?;
    std::fs::rename(&tmp, path)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Reads and deletes the file. `None` if there is none, or it is unreadable, of another version or
/// too old.
pub(crate) fn take(path: &Path) -> Option<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!(path = %path.display(), "state file not read: {e}");
            return None;
        }
    };
    if let Err(e) = std::fs::remove_file(path) {
        warn!(path = %path.display(), "state file not removed: {e}");
    }
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        warn!(path = %path.display(), "state file is not valid JSON; ignored");
        return None;
    };
    if v["version"].as_u64() != Some(VERSION) {
        warn!(path = %path.display(), "state file of another version; ignored");
        return None;
    }
    let age = now_ms().saturating_sub(v["savedAt"].as_u64().unwrap_or(0));
    if age > MAX_AGE.as_millis() as u64 {
        info!(age_s = age / 1000, "state file too old; nothing restored");
        return None;
    }
    Some(v)
}

/// Brings the saved sessions and players back. Returns (sessions, players) restored.
/// `grace`: how long a player whose saved voice session Discord ends waits for new voice info.
pub(crate) fn restore(state: &Arc<State>, v: &Value, grace: Duration) -> (usize, usize) {
    let (mut sessions, mut players) = (0, 0);
    let tracks = v["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["players"].as_array().into_iter().flatten())
        .filter(|p| p["track"].is_object())
        .count();
    let gap = START_GAP.min(START_SPREAD / u32::try_from(tracks.max(1)).unwrap_or(u32::MAX));
    let mut started = 0u32;
    for s in v["sessions"].as_array().into_iter().flatten() {
        let (Some(id), Some(user)) = (
            s["id"].as_str(),
            s["user"].as_str().and_then(|u| u.parse::<u64>().ok()),
        ) else {
            continue;
        };
        let Some(caller) = state.auth.caller_by_key_id(s["keyId"].as_i64()) else {
            info!(session = id, "not restored: its key is gone");
            continue;
        };
        let timeout = s["timeout"].as_u64().unwrap_or(60);
        let Some(session) = state.restore_session(id.to_owned(), user, caller.clone(), timeout)
        else {
            warn!(
                session = id,
                "not restored: id taken or session limit reached"
            );
            continue;
        };
        sessions += 1;
        for p in s["players"].as_array().into_iter().flatten() {
            let delay = gap * started;
            if p["track"].is_object() {
                started += 1;
            }
            match restore_player(state, &caller, &session, p, grace, delay) {
                Ok(()) => players += 1,
                Err(e) => warn!(session = id, guild = %p["guild"], "player not restored: {e}"),
            }
        }
    }
    (sessions, players)
}

fn restore_player(
    state: &State,
    caller: &crate::auth::Caller,
    session: &Arc<crate::session::Session>,
    p: &Value,
    grace: Duration,
    delay: Duration,
) -> Result<(), String> {
    let guild = p["guild"]
        .as_str()
        .and_then(|g| g.parse::<u64>().ok())
        .ok_or("no guild")?;
    // The PATCH a client would send to bring this player back.
    let mut body = json!({
        "voice": p["voice"],
        "volume": p["volume"],
        "paused": p["paused"],
        "filters": p["filters"],
    });
    let track_delay = p["track"].is_object().then_some(delay);
    if track_delay.is_some() {
        body["track"] = p["track"].clone();
        body["position"] = p["position"].clone();
    }
    let update = PlayerUpdate::parse(&body)?;
    let restored = restore_into(state, caller, session, guild, p, &update, track_delay);
    if restored.is_err() {
        // A player that could not be brought back is not left behind empty (it would hold one
        // of the key's player slots and answer GETs with nothing playing).
        session.remove_player(guild);
    } else if let Some(player) = session.player(guild) {
        // Set after the saved voice info went in (new voice info clears it). If Discord already
        // closed that voice session meanwhile, the check after `grace` still finds it set.
        player.expect_new_voice(grace);
    }
    restored
}

/// The PATCH part of [`restore_player`]; an error leaves a player for the caller to remove.
fn restore_into(
    state: &State,
    caller: &crate::auth::Caller,
    session: &Arc<crate::session::Session>,
    guild: u64,
    p: &Value,
    update: &PlayerUpdate,
    track_delay: Option<Duration>,
) -> Result<(), String> {
    let player =
        crate::server::prepare_player(state, caller, session, guild, update).map_err(|(_, e)| e)?;
    if p["lyrics"] == true {
        player.set_lyrics(
            state
                .lyrics
                .clone()
                .map(|finder| crate::lyrics::Subscription {
                    finder,
                    skip_track_source: false,
                }),
        );
    }
    if let (Some(client), Some(categories)) = (&state.sponsorblock, p["sponsorblock"].as_array()) {
        let categories: Vec<String> = categories
            .iter()
            .filter_map(|c| c.as_str().map(str::to_owned))
            .collect();
        if !categories.is_empty() {
            player.set_sponsor(Some((client.clone(), categories)));
        }
    }
    let action = crate::server::direct_action(session, &player, guild, &update.track, false)
        .ok_or_else(|| "saved track is not a code".to_owned())
        .and_then(|a| a)?;
    if let Some(delay) = track_delay {
        player.start_quietly();
        player.delay_next_play(delay);
    }
    crate::server::apply_update(session, &player, update, action, false)
}
