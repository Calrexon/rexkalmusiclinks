//! Lavalink player: meaning of the PATCH body (§2.2), the player object and translating engine
//! events into Lavalink events (§3).

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_player::{EndReason, PlayerEvent, VoiceInfo};
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::engine::Engine;
use crate::track::{self, Track};

/// A track given (or requested) to the player: its code, info and the bot's `userData`.
#[derive(Debug, Clone)]
pub(crate) struct PlayingTrack {
    pub encoded: String,
    pub track: Track,
    pub user_data: Value,
}

impl PlayingTrack {
    fn object(&self, position_ms: u64) -> Value {
        track::object(&self.encoded, &self.track, &self.user_data, position_ms)
    }
}

/// A track given to the engine whose `TrackEnded` has not arrived yet.
struct TrackedTrack {
    track: PlayingTrack,
    error_reported: bool,
}

/// The track request in the PATCH body (before resolving).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TrackRequest {
    Unchanged,
    Stop,
    Encoded {
        encoded: String,
        user_data: Value,
    },
    Identifier {
        identifier: String,
        user_data: Value,
    },
    /// Only `userData` (that of the playing track changes).
    UserData(Value),
}

/// The track action in the PATCH body (after resolving).
pub(crate) enum TrackAction {
    Unchanged,
    Stop,
    Play(PlayingTrack),
    UserData(Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Voice {
    pub token: String,
    pub endpoint: String,
    pub session_id: String,
    /// `voice.channelId` (not in the v4 schema but the bot sends it): DAVE group id.
    pub channel: Option<u64>,
}

/// `PATCH /v4/sessions/{s}/players/{g}` body. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlayerUpdate {
    pub track: TrackRequest,
    pub position: Option<u64>,
    pub paused: Option<bool>,
    pub volume: Option<u16>,
    pub filters: Option<Value>,
    pub voice: Option<Voice>,
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
}

impl PlayerUpdate {
    pub fn parse(g: &Value) -> Result<Self, String> {
        let g = g.as_object().ok_or("body must be a JSON object")?;
        let user_data = |t: &serde_json::Map<String, Value>| {
            t.get("userData")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}))
        };
        let track = match (g.get("track"), g.get("encodedTrack")) {
            (Some(Value::Object(t)), _) => match (t.get("encoded"), t.get("identifier")) {
                (Some(Value::Null), _) => TrackRequest::Stop,
                (Some(Value::String(k)), _) => TrackRequest::Encoded {
                    encoded: k.clone(),
                    user_data: user_data(t),
                },
                (Some(_), _) => return Err("track.encoded must be a string or null".into()),
                (None, Some(Value::String(i))) => TrackRequest::Identifier {
                    identifier: i.clone(),
                    user_data: user_data(t),
                },
                (None, Some(_)) => return Err("track.identifier must be a string".into()),
                (None, None) => match t.get("userData") {
                    Some(v) if !v.is_null() => TrackRequest::UserData(v.clone()),
                    _ => TrackRequest::Unchanged,
                },
            },
            (Some(Value::Null) | None, Some(Value::Null)) => TrackRequest::Stop,
            (Some(Value::Null) | None, Some(Value::String(k))) => TrackRequest::Encoded {
                encoded: k.clone(),
                user_data: json!({}),
            },
            (Some(Value::Null) | None, None) => TrackRequest::Unchanged,
            (Some(_), _) => return Err("track must be an object".into()),
            (_, Some(_)) => return Err("encodedTrack must be a string or null".into()),
        };
        let position = match g.get("position") {
            None | Some(Value::Null) => None,
            Some(v) => Some(number(v).ok_or("position must be a number")?.max(0.0) as u64),
        };
        let paused = match g.get("paused") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_bool().ok_or("paused must be true/false")?),
        };
        let volume = match g.get("volume") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                number(v)
                    .ok_or("volume must be a number")?
                    .clamp(0.0, 1000.0) as u16,
            ),
        };
        let filters = match g.get("filters") {
            None | Some(Value::Null) => None,
            Some(Value::Object(f)) => Some(clean_filters(f)),
            Some(_) => return Err("filters must be an object".into()),
        };
        let voice = match g.get("voice") {
            None | Some(Value::Null) => None,
            Some(Value::Object(v)) => {
                let get = |name: &str| v.get(name).and_then(Value::as_str).map(str::to_owned);
                match (get("token"), get("endpoint"), get("sessionId")) {
                    (Some(token), Some(endpoint), Some(session_id)) => Some(Voice {
                        token,
                        endpoint,
                        session_id,
                        channel: v.get("channelId").and_then(|c| {
                            c.as_u64()
                                .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
                        }),
                    }),
                    _ => return Err("Partial Lavalink voice state".into()),
                }
            }
            Some(_) => return Err("voice must be an object".into()),
        };
        Ok(PlayerUpdate {
            track,
            position,
            paused,
            volume,
            filters,
            voice,
        })
    }
}

/// Prepares filters for storing: `null`s in the sparse `equalizer` array are skipped
/// (the bot sends it like that, §9).
fn clean_filters(f: &serde_json::Map<String, Value>) -> Value {
    let mut f = f.clone();
    if let Some(Value::Array(bands)) = f.get_mut("equalizer") {
        bands.retain(|b| !b.is_null());
    }
    Value::Object(f)
}

fn filter_limit_error(owner: &crate::auth::Principal) -> String {
    format!(
        "Filter limit of this key reached: at most {} players with filters at once",
        owner.limits().max_filtered_players
    )
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A WS message to send: text and "is it an event" (only events are held while disconnected).
pub(crate) type Outgoing = (String, bool);

pub(crate) struct Player {
    pub guild: u64,
    inner: Mutex<PlayerInner>,
    filter_slot: std::sync::atomic::AtomicBool,
    /// Lyrics subscription (`POST …/lyrics/subscribe`): the client to look them up with.
    lyrics: Mutex<Option<crate::lyrics::Subscription>>,
    /// Changes on every track start and end: a lyrics follower of an older track stops.
    lyrics_generation: std::sync::atomic::AtomicU64,
    /// SponsorBlock (`PUT …/sponsorblock/categories`): the client and the categories to skip.
    sponsor: Mutex<Option<(std::sync::Arc<rl_sources::SponsorBlock>, Vec<String>)>>,
    /// Changes on every track start and end and categories change.
    sponsor_generation: std::sync::atomic::AtomicU64,
    /// Restored after a restart: the bot already had `TrackStartEvent` for the track playing, so
    /// the next start sends none.
    quiet_start: std::sync::atomic::AtomicBool,
    /// Restored after a restart with the saved voice info, and no client has sent new voice info
    /// since: how long (ms) to wait for some after Discord ends that voice session before the
    /// player is removed ([`crate::persist`]). 0: not such a player.
    restored_voice_grace_ms: std::sync::atomic::AtomicU64,
    /// The next `play` waits this long (ms) before the track is looked up: restored players
    /// start one after another ([`crate::persist`]). Used once.
    next_play_delay_ms: std::sync::atomic::AtomicU64,
}

struct PlayerInner {
    /// `None`: the player was closed.
    engine: Option<Box<dyn Engine>>,
    /// The `track` on REST: filled at once on `play`, cleared at once on `stop`.
    current: Option<PlayingTrack>,
    /// Event matching order (see the `Engine` contract).
    queue: VecDeque<TrackedTrack>,
    volume: u16,
    paused: bool,
    filters: Value,
    voice: Option<Voice>,
    /// The next track was prepared early in the track playing now ([`Player::next_due`]).
    next_early: bool,
    /// … and when, last, near its end.
    next_late: Option<std::time::Instant>,
    /// The queue's front started (its `TrackStarted` arrived) and has not ended.
    started: bool,
}

impl Player {
    pub fn new(guild: u64, engine: Box<dyn Engine>) -> Self {
        Player {
            guild,
            filter_slot: std::sync::atomic::AtomicBool::new(false),
            lyrics: Mutex::new(None),
            lyrics_generation: std::sync::atomic::AtomicU64::new(0),
            sponsor: Mutex::new(None),
            sponsor_generation: std::sync::atomic::AtomicU64::new(0),
            quiet_start: std::sync::atomic::AtomicBool::new(false),
            restored_voice_grace_ms: std::sync::atomic::AtomicU64::new(0),
            next_play_delay_ms: std::sync::atomic::AtomicU64::new(0),
            inner: Mutex::new(PlayerInner {
                engine: Some(engine),
                current: None,
                queue: VecDeque::new(),
                volume: 100,
                paused: false,
                filters: json!({}),
                voice: None,
                next_early: false,
                next_late: None,
                started: false,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PlayerInner> {
        self.inner.lock().unwrap_or_else(|z| z.into_inner())
    }

    /// Closes the engine (once). Events (`Cleanup`, `VoiceClosed`) flow from the event task.
    /// Returns whether this player held a filtered-player slot, which the caller gives back to
    /// the key: after this no PATCH takes or gives one ([`Player::apply`] stops at a closed
    /// player), so the slot is given back exactly once.
    pub fn close(&self) -> bool {
        let (engine, slot) = {
            let mut inner = self.lock();
            let slot = self
                .filter_slot
                .swap(false, std::sync::atomic::Ordering::AcqRel);
            (inner.engine.take(), slot)
        };
        if let Some(e) = engine {
            e.close();
        }
        slot
    }

    /// Applies the PATCH. Order as in Lavalink: voice info, filters, volume, track
    /// (or position alone), pause.
    ///
    /// `owner`: the key whose players with filters on are limited
    /// ([`crate::auth::Limits::max_filtered_players`]). The slot is settled here, under the
    /// player's lock and from the filters actually applied: turning filters on takes one,
    /// turning them off gives it back. Over the limit nothing is applied and the error is
    /// returned (the PATCH is refused with 400, the way Lavalink refuses filters disabled in
    /// its config).
    pub fn apply(
        &self,
        g: &PlayerUpdate,
        action: TrackAction,
        no_replace: bool,
        user: u64,
        owner: Option<&crate::auth::Principal>,
    ) -> Result<(), String> {
        let mut inner = self.lock();
        let PlayerInner {
            engine,
            current,
            queue,
            volume,
            paused,
            filters,
            voice,
            next_early: _,
            next_late: _,
            started: _,
        } = &mut *inner;
        let Some(engine) = engine.as_ref() else {
            warn!(guild = self.guild, "PATCH to a closed player");
            return Ok(());
        };
        if let (Some(owner), Some(f)) = (owner, &g.filters) {
            self.settle_filter_slot(owner, f)?;
        }
        if let Some(v) = &g.voice {
            // If the same voice info arrives again the connection is not rebuilt for nothing.
            if voice.as_ref() != Some(v) {
                self.restored_voice_grace_ms
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                engine.voice_info(
                    VoiceInfo {
                        guild_id: self.guild.to_string(),
                        user_id: user.to_string(),
                        session_id: v.session_id.clone(),
                        token: v.token.clone(),
                        endpoint: v.endpoint.clone(),
                    },
                    v.channel,
                );
                *voice = Some(v.clone());
            }
        }
        if let Some(f) = &g.filters {
            engine.filters(f.clone());
            *filters = f.clone();
        }
        if let Some(s) = g.volume {
            engine.volume(s);
            *volume = s;
        }
        match action {
            TrackAction::Play(c) => {
                if no_replace && current.is_some() {
                    debug!(
                        guild = self.guild,
                        "noReplace: playing track not interrupted"
                    );
                } else {
                    // A Spotify track is matched to YouTube inside the engine; the `track` in the
                    // events still carries the Spotify info (like LavaSrc).
                    let delay = self
                        .next_play_delay_ms
                        .swap(0, std::sync::atomic::Ordering::Relaxed);
                    engine.play_after(
                        c.track.to_source(),
                        g.position.unwrap_or(0),
                        std::time::Duration::from_millis(delay),
                    );
                    queue.push_back(TrackedTrack {
                        track: c.clone(),
                        error_reported: false,
                    });
                    *current = Some(c);
                }
            }
            TrackAction::Stop => {
                *current = None;
                engine.stop();
            }
            TrackAction::UserData(v) => {
                if let Some(c) = current.as_mut() {
                    c.user_data = v.clone();
                    if let Some(last) = queue.back_mut()
                        && last.track.encoded == c.encoded
                    {
                        last.track.user_data = v;
                    }
                }
            }
            TrackAction::Unchanged => {
                if let Some(k) = g.position
                    && current.is_some()
                {
                    engine.seek(k);
                }
            }
        }
        if let Some(d) = g.paused {
            engine.pause(d);
            *paused = d;
        }
        Ok(())
    }

    /// Takes or gives back the key's slot for `filters`; called with the player's lock held, so
    /// two PATCHes of one player, and [`Player::close`], see each other's result.
    fn settle_filter_slot(
        &self,
        owner: &crate::auth::Principal,
        filters: &Value,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let wanted = rl_media::filter::FilterConfig::parse(filters).0.is_active();
        let held = self.filter_slot.load(Ordering::Acquire);
        if wanted && !held {
            if !owner.reserve_filtered() {
                return Err(filter_limit_error(owner));
            }
            self.filter_slot.store(true, Ordering::Release);
        } else if !wanted && held {
            self.filter_slot.store(false, Ordering::Release);
            crate::auth::Principal::release(&owner.filtered, 1);
        }
        Ok(())
    }

    /// Whether a PATCH with `filters` would be refused for the key's filter limit, checked
    /// before any loading so that a refused PATCH costs nothing; [`Player::apply`] decides.
    pub fn filter_limit_reached(
        &self,
        owner: &crate::auth::Principal,
        filters: &Value,
    ) -> Option<String> {
        use std::sync::atomic::Ordering;
        let wanted = rl_media::filter::FilterConfig::parse(filters).0.is_active();
        let max = owner.limits().max_filtered_players as usize;
        let full = max != 0 && owner.filtered.load(Ordering::Relaxed) >= max;
        (wanted && full && !self.filter_slot.load(Ordering::Acquire))
            .then(|| filter_limit_error(owner))
    }

    /// `state`: `{time, position, connected, ping}`.
    fn state_object(inner: &PlayerInner) -> (Value, u64) {
        let d = inner.engine.as_ref().map(|e| e.state()).unwrap_or_default();
        let position = if inner.current.is_some() {
            d.position_ms
        } else {
            0
        };
        (
            json!({
                "time": now_ms(),
                "position": position,
                "connected": d.connected,
                "ping": d.ping_ms,
            }),
            position,
        )
    }

    /// Safe view for the admin dashboard: track metadata, state, volume, filters and frames.
    /// Never includes the voice token or voice session id.
    pub fn dashboard_view(&self) -> Value {
        let inner = self.lock();
        let d = inner.engine.as_ref().map(|e| e.state()).unwrap_or_default();
        let position = if inner.current.is_some() {
            d.position_ms
        } else {
            0
        };
        let track = inner.current.as_ref().map(|c| {
            json!({
                "title": c.track.title,
                "author": c.track.author,
                "source": c.track.source.name(),
                "uri": c.track.url(),
                "durationMs": c.track.duration_ms,
                "live": c.track.live,
            })
        });
        let filters: Vec<String> = inner
            .filters
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| !v.is_null())
                    .filter(|(_, v)| match v {
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
                        Value::String(s) => !s.is_empty(),
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(o) => !o.is_empty(),
                        Value::Null => false,
                    })
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        let frames = (inner.current.is_some() && !inner.paused)
            .then(|| inner.engine.as_ref().and_then(|e| e.frame_stats()))
            .flatten()
            .map(|f| json!({"sent": f.sent, "nulled": f.nulled, "deficit": f.deficit}));
        json!({
            "guildId": self.guild.to_string(),
            "track": track,
            "volume": inner.volume,
            "paused": inner.paused,
            "started": inner.started,
            "state": {
                "position": position,
                "connected": d.connected,
                "ping": d.ping_ms,
            },
            "filters": filters,
            "frames": frames,
        })
    }

    /// Lavalink `Player` object. No `connected` inside `voice` (§2.2).
    pub fn object(&self) -> Value {
        let inner = self.lock();
        let (state, position) = Self::state_object(&inner);
        let voice = inner.voice.as_ref().map_or_else(
            || json!({"token": "", "endpoint": "", "sessionId": ""}),
            |v| json!({"token": v.token, "endpoint": v.endpoint, "sessionId": v.session_id}),
        );
        json!({
            "guildId": self.guild.to_string(),
            "track": inner.current.as_ref().map(|c| c.object(position)),
            "volume": inner.volume,
            "paused": inner.paused,
            "state": state,
            "voice": voice,
            "filters": inner.filters,
        })
    }

    /// What a restart needs to bring the player back ([`crate::persist`]); `None` without voice
    /// info (nothing to reconnect).
    pub fn saved(&self) -> Option<Value> {
        let inner = self.lock();
        let v = inner.voice.as_ref()?;
        // Restored by seeking there, so in the track's own time: with timescale the Lavalink
        // position (the audio given out) would bring it back too early.
        let position = if inner.current.is_some() {
            inner.engine.as_ref().map_or(0, |e| e.state().source_ms)
        } else {
            0
        };
        Some(json!({
            "guild": self.guild.to_string(),
            "track": inner.current.as_ref().map(|c| json!({"encoded": c.encoded, "userData": c.user_data})),
            "position": position,
            "paused": inner.paused,
            "volume": inner.volume,
            "filters": inner.filters,
            "voice": {"token": v.token, "endpoint": v.endpoint, "sessionId": v.session_id, "channelId": v.channel.map(|c| c.to_string())},
            "lyrics": self.lyrics_subscribed(),
            "sponsorblock": self.sponsor().map(|(_, c)| c),
        }))
    }

    /// Whether the next `TrackStarted` is a restored track's ([`Player::start_quietly`]).
    pub fn starts_quietly(&self) -> bool {
        self.quiet_start.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The next `TrackStarted` sends no `TrackStartEvent` (a restored track).
    pub fn start_quietly(&self) {
        self.quiet_start
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The next track played is looked up only after `delay` (a restored player's).
    pub fn delay_next_play(&self, delay: std::time::Duration) {
        let ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self.next_play_delay_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// The player plays on the voice info saved before a restart: if Discord ends that voice
    /// session and no client sends new voice info within `grace`, the player is removed.
    pub fn expect_new_voice(&self, grace: std::time::Duration) {
        let ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX).max(1);
        self.restored_voice_grace_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// [`Player::expect_new_voice`]'s grace while no client has sent voice info since.
    pub fn restored_voice_grace(&self) -> Option<std::time::Duration> {
        match self
            .restored_voice_grace_ms
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            ms => Some(std::time::Duration::from_millis(ms)),
        }
    }

    pub fn player_update(&self) -> String {
        let inner = self.lock();
        Self::update_text(self.guild, &inner)
    }

    /// Beside Lavalink's fields, `frameStats` (not in Lavalink): this player's audio frames of
    /// the last full minute, while it plays, in the shape of `stats.frameStats` (which averages
    /// all players and so cannot say which guild lost audio). Clients ignore fields they do not
    /// know.
    fn update_text(guild: u64, inner: &PlayerInner) -> String {
        let mut m = json!({
            "op": "playerUpdate",
            "guildId": guild.to_string(),
            "state": Self::state_object(inner).0,
        });
        let frames = (inner.current.is_some() && !inner.paused)
            .then(|| inner.engine.as_ref().and_then(|e| e.frame_stats()))
            .flatten();
        if let Some(f) = frames {
            m["frameStats"] = json!({"sent": f.sent, "nulled": f.nulled, "deficit": f.deficit});
        }
        m.to_string()
    }

    /// Subscribes to lyrics events (`None`: unsubscribes).
    pub fn set_lyrics(&self, sub: Option<crate::lyrics::Subscription>) {
        *self.lyrics.lock().unwrap_or_else(|z| z.into_inner()) = sub;
        self.lyrics_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The lyrics subscription, if the player is subscribed.
    pub fn lyrics_client(&self) -> Option<crate::lyrics::Subscription> {
        self.lyrics
            .lock()
            .unwrap_or_else(|z| z.into_inner())
            .clone()
    }

    pub fn lyrics_subscribed(&self) -> bool {
        self.lyrics_client().is_some()
    }

    pub fn lyrics_generation(&self) -> u64 {
        self.lyrics_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the SponsorBlock categories (`None`: off).
    pub fn set_sponsor(&self, v: Option<(std::sync::Arc<rl_sources::SponsorBlock>, Vec<String>)>) {
        *self.sponsor.lock().unwrap_or_else(|z| z.into_inner()) = v;
        self.sponsor_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The SponsorBlock client and categories, if set.
    pub fn sponsor(&self) -> Option<(std::sync::Arc<rl_sources::SponsorBlock>, Vec<String>)> {
        self.sponsor
            .lock()
            .unwrap_or_else(|z| z.into_inner())
            .clone()
    }

    pub fn sponsor_categories(&self) -> Vec<String> {
        self.sponsor().map(|(_, c)| c).unwrap_or_default()
    }

    pub fn sponsor_generation(&self) -> u64 {
        self.sponsor_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Seeks the current track (SponsorBlock skips).
    pub fn seek(&self, ms: u64) {
        let inner = self.lock();
        if inner.current.is_some()
            && let Some(e) = inner.engine.as_ref()
        {
            e.seek(ms);
        }
    }

    /// `(source ms, paused)` while a track is set: how far into the track's own audio it is.
    /// The Lavalink position counts the audio given out instead, so with timescale it differs;
    /// times measured in the track (SponsorBlock segments, lyric lines, a seek target) go with
    /// this one.
    pub fn source_position(&self) -> Option<(u64, bool)> {
        let inner = self.lock();
        inner.current.as_ref()?;
        let source = inner.engine.as_ref().map_or(0, |e| e.state().source_ms);
        Some((source, inner.paused))
    }

    /// Whether the `track` on REST is set (noReplace asks this).
    pub fn has_track(&self) -> bool {
        self.lock().current.is_some()
    }

    /// There is a track and it is not paused (Lavalink `playingPlayers`).
    pub fn is_playing(&self) -> bool {
        let inner = self.lock();
        inner.current.is_some() && !inner.paused
    }

    /// The track playing now (or about to start).
    pub fn current_track(&self) -> Option<crate::track::Track> {
        self.lock().queue.front().map(|p| p.track.track.clone())
    }

    /// The track playing now, once it started (its `TrackStarted` arrived; until then it may
    /// still be loading, and its start event sets lyrics and SponsorBlock going).
    pub fn started_track(&self) -> Option<crate::track::Track> {
        let inner = self.lock();
        if !inner.started {
            return None;
        }
        inner.queue.front().map(|p| p.track.track.clone())
    }

    /// The track playing now when it is time to prepare the track after it (`upnext`): once it
    /// has played [`upnext::EARLY_MS`](crate::upnext::EARLY_MS) (for a skip), and again when
    /// [`upnext::LEAD_MS`](crate::upnext::LEAD_MS) of it is left — every
    /// [`upnext::LATE_REPEAT`](crate::upnext::LATE_REPEAT) while that lasts (a slowed timescale,
    /// a pause, a seek back). These cost no lookup while the preparation is still fresh: the
    /// prefetch caches replace an entry only when it would expire before the track plays
    /// ([`rl_youtube::youtube::PREPARE_MAX_AGE`]) or when it failed. They also cover a first one
    /// that found nothing to do (the playlist was loaded later). Not for streams or a paused
    /// player; a track shorter than `LEAD_MS` is prepared from its end window only.
    pub fn next_due(&self) -> Option<crate::track::Track> {
        use crate::upnext::{EARLY_MS, LATE_REPEAT, LEAD_MS};
        let mut inner = self.lock();
        if inner.paused || !inner.started || inner.current.is_none() {
            return None;
        }
        let track = inner.queue.front()?.track.track.clone();
        if track.live || track.duration_ms == 0 {
            return None;
        }
        let position = Self::state_object(&inner).1;
        // Not before `EARLY_MS`, also for a short track: one skipped at once costs no lookup.
        if position < EARLY_MS {
            return None;
        }
        // The time left in source time: the position counts the audio given out, so with
        // nightcore it ends at 0.8 × the duration and would never come within `LEAD_MS` of it.
        // (With timescale `LEAD_MS` of source lasts `LEAD_MS / speed` — still seconds ahead.)
        let source = inner
            .engine
            .as_ref()
            .map_or(position, |e| e.state().source_ms);
        if track.duration_ms.saturating_sub(source) <= LEAD_MS {
            if inner.next_late.is_some_and(|t| t.elapsed() < LATE_REPEAT) {
                return None;
            }
            inner.next_late = Some(std::time::Instant::now());
            inner.next_early = true;
            return Some(track);
        }
        if inner.next_early {
            return None;
        }
        inner.next_early = true;
        Some(track)
    }

    /// Voice connection for node metrics: `(ping ms, -1 if unknown; DAVE state)`, `None` if
    /// not connected.
    pub fn voice_status(&self) -> Option<(i64, Option<bool>)> {
        let inner = self.lock();
        let e = inner.engine.as_ref()?;
        let s = e.state();
        s.connected.then(|| (s.ping_ms, e.dave()))
    }

    pub fn frame_stats(&self) -> Option<rl_player::FrameStats> {
        self.lock().engine.as_ref().and_then(|e| e.frame_stats())
    }

    /// Translates an engine event into Lavalink messages and advances the track state.
    pub fn handle_event(&self, event: PlayerEvent) -> Vec<Outgoing> {
        let mut inner = self.lock();
        let guild = self.guild;
        let event_message = |kind: &str, extra: Value| {
            let mut m = json!({"op": "event", "type": kind, "guildId": guild.to_string()});
            if let (Some(m), Value::Object(extra)) = (m.as_object_mut(), extra) {
                m.extend(extra);
            }
            (m.to_string(), true)
        };
        // A new track: its successor is prepared again (`next_due`).
        if matches!(event, PlayerEvent::TrackStarted) {
            inner.next_early = false;
            inner.next_late = None;
            inner.started = true;
        }
        if matches!(event, PlayerEvent::TrackEnded(_)) {
            inner.started = false;
            // A restored track that ended without starting: the next start is a new track.
            self.quiet_start
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if matches!(
            event,
            PlayerEvent::TrackStarted | PlayerEvent::TrackEnded(_)
        ) {
            self.lyrics_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.sponsor_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if matches!(event, PlayerEvent::TrackStarted)
            && self
                .quiet_start
                .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Vec::new();
        }
        match event {
            PlayerEvent::TrackStarted => match inner.queue.front() {
                Some(p) => vec![event_message(
                    "TrackStartEvent",
                    json!({"track": p.track.object(0)}),
                )],
                None => {
                    warn!(guild, "TrackStarted arrived but no tracked track");
                    Vec::new()
                }
            },
            PlayerEvent::TrackEnded(reason) => {
                let Some(p) = inner.queue.pop_front() else {
                    warn!(guild, ?reason, "TrackEnded arrived but no tracked track");
                    return Vec::new();
                };
                if inner.queue.is_empty() {
                    inner.current = None;
                }
                let track = p.track.object(0);
                let mut v = Vec::new();
                // Lavalink always sends an exception before `loadFailed` for a track that failed
                // to load.
                if reason == EndReason::LoadFailed && !p.error_reported {
                    v.push(event_message(
                        "TrackExceptionEvent",
                        json!({
                            "track": track,
                            "exception": {
                                "message": "Track failed to load",
                                "severity": "common",
                                "cause": "Track failed to load",
                            },
                        }),
                    ));
                }
                v.push(event_message(
                    "TrackEndEvent",
                    json!({"track": track, "reason": end_reason(reason)}),
                ));
                v
            }
            PlayerEvent::TrackException {
                message,
                severity,
                cause,
            } => match inner.queue.front_mut() {
                Some(p) => {
                    p.error_reported = true;
                    vec![event_message(
                        "TrackExceptionEvent",
                        json!({
                            "track": p.track.object(0),
                            "exception": {
                                "message": message,
                                "severity": severity_name(severity),
                                "cause": cause,
                            },
                        }),
                    )]
                }
                None => {
                    warn!(
                        guild,
                        message, "TrackException arrived but no tracked track"
                    );
                    Vec::new()
                }
            },
            PlayerEvent::TrackStuck { threshold_ms } => match inner.queue.front() {
                Some(p) => vec![event_message(
                    "TrackStuckEvent",
                    json!({"track": p.track.object(0), "thresholdMs": threshold_ms}),
                )],
                None => Vec::new(),
            },
            PlayerEvent::VoiceClosed {
                code,
                reason,
                by_remote,
            } => vec![event_message(
                "WebSocketClosedEvent",
                json!({"code": code, "reason": reason, "byRemote": by_remote}),
            )],
            // The bot waits for `connected:true`; report it at once instead of waiting 5 s.
            PlayerEvent::Connected => vec![(Self::update_text(guild, &inner), false)],
        }
    }
}

/// Events for an `encoded` that cannot be decoded, so the bot can advance its queue with
/// `loadFailed` (old Lavalink codes end up here during the migration, §0).
pub(crate) fn undecodable_events(
    guild: u64,
    encoded: &str,
    user_data: &Value,
    error: &str,
) -> [Outgoing; 2] {
    let track = json!({
        "encoded": encoded,
        "info": {
            "identifier": "",
            "isSeekable": false,
            "author": "",
            "length": 0,
            "isStream": false,
            "position": 0,
            "title": "",
            "uri": Value::Null,
            "artworkUrl": Value::Null,
            "isrc": Value::Null,
            "sourceName": "youtube",
        },
        "pluginInfo": {},
        "userData": user_data,
    });
    let g = guild.to_string();
    [
        (
            json!({
                "op": "event", "type": "TrackExceptionEvent", "guildId": g, "track": track,
                "exception": {"message": error, "severity": "common", "cause": error},
            })
            .to_string(),
            true,
        ),
        (
            json!({
                "op": "event", "type": "TrackEndEvent", "guildId": g, "track": track,
                "reason": "loadFailed",
            })
            .to_string(),
            true,
        ),
    ]
}

pub fn end_reason(n: EndReason) -> &'static str {
    match n {
        EndReason::Finished => "finished",
        EndReason::LoadFailed => "loadFailed",
        EndReason::Stopped => "stopped",
        EndReason::Replaced => "replaced",
        EndReason::Cleanup => "cleanup",
    }
}

/// Lavalink severity names: `common`, `suspicious`, `fault`.
fn severity_name(c: &str) -> &'static str {
    match c.to_ascii_lowercase().as_str() {
        "common" => "common",
        "suspicious" => "suspicious",
        _ => "fault",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The filter slot is settled under the player's lock: refused over the limit with nothing
    /// applied, given back once by `close`, never taken by a PATCH to a closed player.
    #[test]
    fn filter_slot_follows_apply_and_close() {
        use crate::engine::PlayerFactory;
        let limits = crate::auth::Limits {
            max_sessions: 0,
            max_players: 0,
            loads_per_minute: 0,
            max_filtered_players: 1,
        };
        let owner = crate::auth::Principal::new(1, 1, limits);
        let factory = crate::fake::FakeFactory::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let new = |g| Player::new(g, factory.create(g, 1, tx.clone()));
        let (a, b) = (new(1), new(2));
        let on = PlayerUpdate::parse(&json!({"filters": {"timescale": {"speed": 1.25}}})).unwrap();
        let off = PlayerUpdate::parse(&json!({"filters": {}, "volume": 50})).unwrap();
        let patch = |p: &Player, u: &PlayerUpdate| {
            p.apply(u, TrackAction::Unchanged, false, 1, Some(&owner))
        };

        patch(&a, &on).unwrap();
        patch(&a, &on).unwrap();
        assert_eq!(owner.filtered_count(), 1);
        assert!(
            b.filter_limit_reached(&owner, on.filters.as_ref().unwrap())
                .is_some()
        );
        assert!(patch(&b, &on).is_err());
        assert_eq!(b.object()["filters"], json!({}));

        patch(&a, &off).unwrap();
        assert_eq!(owner.filtered_count(), 0);
        patch(&b, &on).unwrap();
        assert!(b.close());
        assert!(!b.close());
        crate::auth::Principal::release(&owner.filtered, 1);
        patch(&b, &on).unwrap();
        assert_eq!(owner.filtered_count(), 0);
    }

    #[test]
    fn patch_bodies() {
        let g = |v: Value| PlayerUpdate::parse(&v).unwrap();
        assert_eq!(
            g(json!({"track": {"encoded": null}, "paused": false})).track,
            TrackRequest::Stop
        );
        let c = g(json!({
            "track": {"encoded": "RL1x", "userData": {"requester": {"id": "5"}}, "extra": 1},
            "volume": 2000, "position": 0
        }));
        assert_eq!(
            c.track,
            TrackRequest::Encoded {
                encoded: "RL1x".into(),
                user_data: json!({"requester": {"id": "5"}})
            }
        );
        assert_eq!(c.volume, Some(1000));
        assert_eq!(c.position, Some(0));
        let v = g(
            json!({"voice": {"token": "t", "endpoint": "e", "sessionId": "s", "channelId": "1"}}),
        );
        assert_eq!(v.voice.unwrap().session_id, "s");
        assert!(PlayerUpdate::parse(&json!({"voice": {"token": "t"}})).is_err());
        let f = g(json!({"filters": {"equalizer": [null, null, {"band": 2, "gain": 0.1}]}}));
        assert_eq!(
            f.filters.unwrap(),
            json!({"equalizer": [{"band": 2, "gain": 0.1}]})
        );
        assert_eq!(g(json!({"encodedTrack": null})).track, TrackRequest::Stop);
        assert_eq!(g(json!({})).track, TrackRequest::Unchanged);
        assert!(PlayerUpdate::parse(&json!([])).is_err());
        assert!(PlayerUpdate::parse(&json!({"volume": "loud"})).is_err());
    }

    #[test]
    fn reasons() {
        assert_eq!(end_reason(EndReason::Finished), "finished");
        assert_eq!(end_reason(EndReason::LoadFailed), "loadFailed");
        assert_eq!(end_reason(EndReason::Stopped), "stopped");
        assert_eq!(end_reason(EndReason::Replaced), "replaced");
        assert_eq!(end_reason(EndReason::Cleanup), "cleanup");
    }
}
