//! Sessions and players: `PATCH /v4/sessions/…` and the parts of a player update that
//! restored players ([`crate::persist`]) share.

use std::sync::Arc;

use hyper::StatusCode;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::auth::Caller;
use crate::loader::LoadResult;
use crate::player::{PlayerUpdate, PlayingTrack, TrackAction, TrackRequest, undecodable_events};
use crate::session::State;
use crate::track;

use super::{RATE_LIMITED, Reply, counted_load, error, json_reply, may_load, query_param};

/// The player `g` of session `s`, or the error reply to give.
#[allow(clippy::type_complexity)]
pub(super) fn find_player(
    state: &State,
    caller: &Caller,
    s: &str,
    g: &str,
) -> Result<Arc<crate::player::Player>, fn(&str) -> Reply> {
    let Some(session) = state.session(s, caller) else {
        return Err(|y| error(StatusCode::NOT_FOUND, "Session not found", y));
    };
    g.parse::<u64>()
        .ok()
        .and_then(|g| session.player(g))
        .ok_or(|y| error(StatusCode::NOT_FOUND, "Player not found", y))
}

pub(super) fn update_session(
    state: &State,
    caller: &Caller,
    s: &str,
    body: &[u8],
    y: &str,
) -> Reply {
    let Some(session) = state.session(s, caller) else {
        return error(StatusCode::NOT_FOUND, "Session not found", y);
    };
    let g: Value = match serde_json::from_slice(body) {
        Ok(Value::Object(g)) => Value::Object(g),
        _ => return error(StatusCode::BAD_REQUEST, "body must be a JSON object", y),
    };
    let resuming = match &g["resuming"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => return error(StatusCode::BAD_REQUEST, "resuming must be true/false", y),
    };
    let timeout = match &g["timeout"] {
        Value::Null => None,
        v => match v.as_u64() {
            Some(t) => Some(t),
            None => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "timeout must be a positive integer",
                    y,
                );
            }
        },
    };
    let (resuming, timeout) = session.set_resuming(resuming, timeout);
    info!(session = %session.id, resuming, timeout, "session settings");
    json_reply(
        StatusCode::OK,
        &json!({"resuming": resuming, "timeout": timeout}),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn update_player(
    state: &State,
    caller: &Caller,
    encoding: track::TrackEncoding,
    s: &str,
    g: &str,
    query: &str,
    body: &[u8],
    y: &str,
) -> Reply {
    let Some(session) = state.session(s, caller) else {
        return error(StatusCode::NOT_FOUND, "Session not found", y);
    };
    let Ok(guild) = g.parse::<u64>() else {
        return error(StatusCode::BAD_REQUEST, "Invalid guild id", y);
    };
    let update = match serde_json::from_slice::<Value>(body) {
        Ok(v) => match PlayerUpdate::parse(&v) {
            Ok(u) => u,
            Err(e) => return error(StatusCode::BAD_REQUEST, &e, y),
        },
        Err(e) => return error(StatusCode::BAD_REQUEST, &format!("invalid JSON: {e}"), y),
    };
    let no_replace = query_param(query, "noReplace").is_some_and(|v| v == "true");
    let player = match prepare_player(state, caller, &session, guild, &update) {
        Ok(p) => p,
        Err((status, e)) => return error(status, &e, y),
    };
    let refuse = |status: StatusCode, e: &str| error(status, e, y);
    let action = match direct_action(&session, &player, guild, &update.track, no_replace) {
        Some(Ok(a)) => a,
        Some(Err(e)) => return refuse(StatusCode::BAD_REQUEST, &e),
        None => {
            let TrackRequest::Identifier {
                identifier,
                user_data,
            } = &update.track
            else {
                unreachable!("direct_action answers every other track request");
            };
            if !may_load(caller) {
                return refuse(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED);
            }
            match counted_load(state, identifier).await {
                LoadResult::Track(p) => TrackAction::Play(PlayingTrack {
                    encoded: track::encode_as(&p, encoding),
                    track: p,
                    user_data: user_data.clone(),
                }),
                LoadResult::Error(e) => return refuse(StatusCode::BAD_REQUEST, &e),
                _ => return refuse(StatusCode::BAD_REQUEST, "No matches found"),
            }
        }
    };
    if let Err(e) = apply_update(&session, &player, &update, action, no_replace) {
        return refuse(StatusCode::BAD_REQUEST, &e);
    }
    json_reply(StatusCode::OK, &player.object())
}

/// The first part of a PATCH (also of a restored player, [`crate::persist`]): the player is made
/// if missing, and a PATCH whose filters the key's limit would refuse is refused before any
/// loading. The slot itself is settled by [`crate::player::Player::apply`].
pub(crate) fn prepare_player(
    state: &State,
    caller: &Caller,
    session: &Arc<crate::session::Session>,
    guild: u64,
    update: &PlayerUpdate,
) -> Result<Arc<crate::player::Player>, (StatusCode, String)> {
    if session.player(guild).is_none() {
        state.drop_restored_orphans(session, guild);
    }
    let player = match session.get_or_create_player(guild, state.factory.as_ref()) {
        Ok(p) => p,
        Err(e) => {
            warn!(session = %session.id, guild, "player not created: {e}");
            return Err((StatusCode::FORBIDDEN, e.to_owned()));
        }
    };
    if let (Some(owner), Some(f)) = (caller, &update.filters)
        && let Some(e) = player.filter_limit_reached(owner, f)
    {
        warn!(session = %session.id, guild, "filters refused: {e}");
        return Err((StatusCode::BAD_REQUEST, e));
    }
    Ok(player)
}

/// The last part of a PATCH: the update is applied, or refused with 400 if its filters would
/// pass the key's limit.
pub(crate) fn apply_update(
    session: &crate::session::Session,
    player: &crate::player::Player,
    update: &PlayerUpdate,
    action: TrackAction,
    no_replace: bool,
) -> Result<(), String> {
    player
        .apply(
            update,
            action,
            no_replace,
            session.user,
            session.owner.as_deref(),
        )
        .inspect_err(|e| warn!(session = %session.id, guild = player.guild, "filters refused: {e}"))
}

/// The track action of a PATCH that needs no loading; `None` for an identifier. A code that does
/// not decode gives the bot `loadFailed` if it would have been played, so its queue moves on.
pub(crate) fn direct_action(
    session: &crate::session::Session,
    player: &crate::player::Player,
    guild: u64,
    request: &TrackRequest,
    no_replace: bool,
) -> Option<Result<TrackAction, String>> {
    Some(Ok(match request {
        TrackRequest::Unchanged => TrackAction::Unchanged,
        TrackRequest::Stop => TrackAction::Stop,
        TrackRequest::UserData(v) => TrackAction::UserData(v.clone()),
        TrackRequest::Encoded { encoded, user_data } => match track::decode(encoded) {
            Ok(p) => TrackAction::Play(PlayingTrack {
                encoded: encoded.clone(),
                track: p,
                user_data: user_data.clone(),
            }),
            Err(e) => {
                warn!(guild, encoded, "undecodable track: {e}");
                if !(no_replace && player.has_track()) {
                    for (m, event) in undecodable_events(guild, encoded, user_data, &e) {
                        session.send(m, event);
                    }
                }
                return Some(Err(e));
            }
        },
        TrackRequest::Identifier { .. } => return None,
    }))
}
