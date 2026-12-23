//! Sessions and resuming (§1, §9). A session is born with a WS connection; if `resuming` is on it
//! lives for `timeout` seconds after the socket closes (players keep playing, events are held),
//! and a connection arriving with the same `Session-Id` takes it over with `resumed:true`. If the
//! time runs out, or the socket closes while resuming is off, the players are closed.
//!
//! Lock order: `State.sessions` → `Session.inner` → `Player.inner`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use rand_core::{OsRng, RngCore};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::activity::Activity;
use crate::auth::{self, Auth, Caller, Principal};
use crate::engine::PlayerFactory;
use crate::loader::Source;
use crate::metrics::{Counters, Snapshot, WsCount};
use crate::player::{Outgoing, Player};

/// Maximum number of events held while the connection is down.
const MAX_PENDING: usize = 1000;
/// Messages waiting for a connected socket. A client that reads slower than this fills up is
/// treated as gone: the socket is let go and, with resuming on, the messages are held for it.
pub(crate) const SOCKET_QUEUE: usize = 1024;
/// Lavalink's default resume timeout (s).
const DEFAULT_TIMEOUT_SECS: u64 = 60;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|z| z.into_inner())
}

/// Shared state of the server.
pub(crate) struct State {
    pub auth: Auth,
    /// Separate password for the admin dashboard; `None`: dashboard off.
    pub dashboard_password: Option<crate::dashboard::DashboardPassword>,
    pub factory: Arc<dyn PlayerFactory>,
    pub source: Arc<dyn Source>,
    pub started: Instant,
    pub update_interval: Duration,
    pub stats_interval: Duration,
    pub spotify: Option<Arc<rl_sources::Spotify>>,
    pub soundcloud: Option<Arc<rl_sources::SoundCloud>>,
    pub bandcamp: Option<Arc<rl_sources::Bandcamp>>,
    pub twitch: Option<Arc<rl_sources::Twitch>>,
    pub http: Option<rl_youtube::download::Downloader>,
    /// Local files in one folder (set after [`State::new`]).
    pub local: Option<rl_youtube::download::Downloader>,
    /// Which `encoded` codes are given out (set after [`State::new`]).
    pub track_encoding: crate::track::TrackEncoding,
    /// A WebSocket send that takes longer ends the connection (set after [`State::new`]).
    pub ws_send_timeout: Duration,
    pub deezer: Option<Arc<rl_sources::Deezer>>,
    pub apple_music: Option<Arc<rl_sources::AppleMusic>>,
    pub plugins: Option<Arc<dyn crate::loader::PluginSource>>,
    /// Where lyrics are looked up; `None`: the lyrics endpoints answer 404.
    pub lyrics: Option<Arc<crate::lyrics::Finder>>,
    pub sponsorblock: Option<Arc<rl_sources::SponsorBlock>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Recently started tracks, for live statistics.
    pub(crate) activity: Arc<Activity>,
    /// `stats.cpu`: CPU load between two `stats`.
    cpu: Mutex<crate::system::CpuMeter>,
    /// The hosted report's own CPU meter ([`State::report_load`]).
    report_cpu: Mutex<crate::system::CpuMeter>,
    /// The dashboard's own CPU meter (so its polling does not shorten `stats` or hosted windows).
    dashboard_cpu: Mutex<crate::system::CpuMeter>,
    /// Counters for `/metrics`.
    pub(crate) counters: Arc<Counters>,
    /// Successors in recently loaded playlists, to prepare the next track.
    pub(crate) upnext: crate::upnext::UpNext,
    /// Recent `/v4/loadtracks` results.
    pub(crate) load_cache: crate::load_cache::LoadCache,
}

/// A `Client-Name` as kept for the key usage: printable characters only, at most 64.
fn client_label(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) struct Session {
    pub id: String,
    pub user: u64,
    /// The key that opened the session (`None` with a password); only it can reach the session.
    pub owner: Caller,
    activity: Arc<Activity>,
    counters: Arc<Counters>,
    inner: Mutex<SessionInner>,
    /// Brought back from the state file after a restart and not yet taken over by its client.
    restored: std::sync::atomic::AtomicBool,
    /// The client's `Client-Name` (usually the bot's name), for the hosted service's key usage.
    client: Mutex<String>,
}

/// The connected WS: its outgoing queue, kept under the session's lock so that a takeover moves
/// whatever is left in it in the same step.
struct Socket {
    queue: VecDeque<Outgoing>,
    /// Taken from the queue and being sent ([`Session::sent`] clears it). If the connection ends
    /// or is taken over first, it counts as not sent and goes back ahead of the queue (a client
    /// may then see it twice, but never loses it).
    in_flight: Option<Outgoing>,
    /// Wakes the connection's loop (a message was queued, or it has to stop).
    wake: Arc<tokio::sync::Notify>,
    /// The queue filled up (the client does not keep up): the loop stops, nothing more is queued,
    /// and the session can be taken over at once.
    full: bool,
}

/// What a connection's loop does next ([`Session::next_outgoing`]).
pub(crate) enum NextOutgoing {
    /// Send this; `more`: the queue has more after it.
    Send { message: Outgoing, more: bool },
    /// Nothing queued.
    Wait,
    /// The connection is over: its queue filled up, it was taken over, or the session ended.
    Stop,
}

struct SessionInner {
    /// The connected WS; `None`: no socket.
    socket: Option<Socket>,
    /// Incremented on every connect, so closing an old connection does not break the new one.
    generation: u64,
    resuming: bool,
    timeout_secs: u64,
    pending: VecDeque<String>,
    players: HashMap<u64, Arc<Player>>,
    closed: bool,
}

/// A new (or taken over) WS connection.
pub(crate) struct Connection {
    pub session: Arc<Session>,
    pub generation: u64,
    pub resumed: bool,
    /// Sent before the queue: `ready` (a resumed session's held events are in its queue).
    pub initial: Vec<Outgoing>,
    /// Woken when a message is queued ([`Session::next_outgoing`]).
    pub wake: Arc<tokio::sync::Notify>,
}

impl Socket {
    fn new() -> (Self, Arc<tokio::sync::Notify>) {
        let wake = Arc::new(tokio::sync::Notify::new());
        let s = Socket {
            queue: VecDeque::new(),
            in_flight: None,
            wake: wake.clone(),
            full: false,
        };
        (s, wake)
    }
}

impl SessionInner {
    /// Holds the events among `messages` (sent before anything held now) for a resuming client;
    /// the oldest are dropped past [`MAX_PENDING`].
    /// Returns how many were dropped.
    fn hold_first(&mut self, messages: impl IntoIterator<Item = Outgoing>) -> u64 {
        let mut held: VecDeque<String> = messages
            .into_iter()
            .filter(|(_, event)| *event)
            .map(|(m, _)| m)
            .collect();
        held.extend(self.pending.drain(..));
        let over = held.len().saturating_sub(MAX_PENDING);
        held.drain(..over);
        self.pending = held;
        over as u64
    }

    /// Whether the socket has a message whose send was not confirmed (it is put back, and may
    /// reach the client twice).
    fn has_in_flight(&self) -> bool {
        self.socket.as_ref().is_some_and(|s| s.in_flight.is_some())
    }

    /// Lets the socket go; its loop is woken to stop. Returns what it had not sent: the message
    /// being sent, then its queue.
    fn drop_socket(&mut self) -> VecDeque<Outgoing> {
        self.socket.take().map_or_else(VecDeque::new, |s| {
            s.wake.notify_one();
            let mut left = s.queue;
            if let Some(m) = s.in_flight {
                left.push_front(m);
            }
            left
        })
    }
}

fn session_id() -> String {
    const ABC: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut s = String::with_capacity(16);
    let (mut a, mut b) = (OsRng.next_u64(), OsRng.next_u64());
    for i in 0..16 {
        let x = if i < 8 { &mut a } else { &mut b };
        s.push(ABC[(*x % ABC.len() as u64) as usize] as char);
        *x /= ABC.len() as u64;
    }
    s
}

impl State {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        auth: Auth,
        factory: Arc<dyn PlayerFactory>,
        source: Arc<dyn Source>,
        update_interval: Duration,
        stats_interval: Duration,
        spotify: Option<Arc<rl_sources::Spotify>>,
        soundcloud: Option<Arc<rl_sources::SoundCloud>>,
        bandcamp: Option<Arc<rl_sources::Bandcamp>>,
        twitch: Option<Arc<rl_sources::Twitch>>,
        http: Option<rl_youtube::download::Downloader>,
        deezer: Option<Arc<rl_sources::Deezer>>,
        apple_music: Option<Arc<rl_sources::AppleMusic>>,
        plugins: Option<Arc<dyn crate::loader::PluginSource>>,
        lyrics: Option<Arc<rl_sources::LyricsClient>>,
        sponsorblock: Option<Arc<rl_sources::SponsorBlock>>,
    ) -> Self {
        State {
            auth,
            dashboard_password: None,
            factory,
            source,
            started: Instant::now(),
            update_interval,
            stats_interval,
            spotify,
            soundcloud,
            bandcamp,
            twitch,
            http,
            local: None,
            track_encoding: crate::track::TrackEncoding::Rl1,
            ws_send_timeout: Duration::from_secs(15),
            deezer,
            apple_music,
            lyrics: crate::lyrics::Finder::new(lyrics, plugins.clone()),
            plugins,
            sponsorblock,
            sessions: Mutex::new(HashMap::new()),
            activity: Arc::new(Activity::default()),
            cpu: Mutex::new(crate::system::CpuMeter::new()),
            report_cpu: Mutex::new(crate::system::CpuMeter::new()),
            dashboard_cpu: Mutex::new(crate::system::CpuMeter::new()),
            counters: Arc::new(Counters::default()),
            upnext: crate::upnext::UpNext::default(),
            load_cache: crate::load_cache::LoadCache::default(),
        }
    }

    /// Prepares the track that followed `current` in its playlist (see [`crate::upnext`]).
    /// Neither a load nor a play: no rate limit, no counter.
    pub fn prepare_next(&self, current: &crate::track::Track) {
        if let Some(next) = self.upnext.after(current) {
            debug!(after = %current.id, ?next, "preparing the next track");
            self.prepare(next, true);
        }
    }

    /// A playlist was loaded: the track it opens at (the one selected with `v=`, or the first)
    /// is most likely played right away, so it is prepared now (one unused lookup otherwise).
    pub fn prepare_first(&self, list: &crate::loader::Playlist) {
        let first = list
            .selected
            .and_then(|i| list.tracks.get(i))
            .or(list.tracks.first());
        if let Some(next) = first.and_then(crate::upnext::Next::of) {
            debug!(?next, "preparing the playlist's first track");
            self.prepare(next, false);
        }
    }

    /// Resolves a track's audio url (and its YouTube match) ahead of the play command.
    /// `later`: it plays after the current track, so the first seconds of its audio are fetched
    /// too ([`crate::Source::prepare`]); a track about to play only gets its url.
    fn prepare(&self, next: crate::upnext::Next, later: bool) {
        use crate::upnext::Next;
        let source = self.source.clone();
        let matched = move |t: &rl_sources::SpotifyTrack| {
            if later {
                source.prepare_match(t)
            } else {
                source.prefetch_match(t)
            }
        };
        match next {
            Next::YouTube(id) if later => self.source.prepare(&id),
            Next::YouTube(id) => self.source.prefetch(&id),
            Next::Spotify(t) => matched(&t),
            Next::Deezer(id, mut t) => {
                match (&t.isrc, &self.deezer) {
                    // Without an ISRC a title-only match would be cached and kept: read it first.
                    (None, Some(d)) => {
                        let (d, upnext) = (d.clone(), self.upnext.clone());
                        tokio::spawn(async move {
                            t.isrc = d.isrc(&id).await;
                            if let Some(isrc) = &t.isrc {
                                upnext.learned_isrc(&id, isrc);
                            }
                            matched(&t);
                        });
                    }
                    _ => matched(&t),
                }
            }
        }
    }

    /// The switched-on sources, for a load.
    pub fn sources(&self) -> crate::loader::Sources<'_> {
        crate::loader::Sources {
            spotify: self.spotify.as_deref(),
            soundcloud: self.soundcloud.as_deref(),
            bandcamp: self.bandcamp.as_deref(),
            twitch: self.twitch.as_deref(),
            deezer: self.deezer.as_deref(),
            apple_music: self.apple_music.as_deref(),
            http: self.http.as_ref(),
            local: self.local.as_ref(),
            plugins: self.plugins.as_deref(),
        }
    }

    /// The session, if it belongs to `caller` (another key gets `None`, as if it did not exist).
    pub fn session(&self, id: &str, caller: &Caller) -> Option<Arc<Session>> {
        lock(&self.sessions)
            .get(id)
            .filter(|s| auth::same(&s.owner, caller))
            .cloned()
    }

    /// Closes the sessions of revoked keys.
    pub fn close_revoked(&self) {
        let revoked: Vec<_> = lock(&self.sessions)
            .values()
            .filter(|s| s.owner.as_ref().is_some_and(|p| p.is_revoked()))
            .cloned()
            .collect();
        for s in revoked {
            let key = s.owner.as_ref().map_or(0, |p| p.key_id);
            info!(session = %s.id, key, "key revoked: closing session");
            self.destroy_session(&s);
        }
    }

    fn all_sessions(&self) -> Vec<Arc<Session>> {
        lock(&self.sessions).values().cloned().collect()
    }

    /// Called on the WS handshake. A known `Session-Id` without a socket is taken over;
    /// anything else gets a new session.
    /// `Err`: the key has reached its session limit.
    pub fn connect(
        &self,
        requested: Option<&str>,
        user: u64,
        caller: &Caller,
        client: &str,
    ) -> Result<Connection, &'static str> {
        let client = client_label(client);
        let (socket, wake) = Socket::new();
        let mut sessions = lock(&self.sessions);
        if let Some(s) = requested.and_then(|k| sessions.get(k)).cloned() {
            let mut inner = lock(&s.inner);
            let mine = s.user == user && auth::same(&s.owner, caller);
            // A socket whose queue filled up is let go already: taken over at once, with what
            // was left in its queue moved ahead of what was held since, in this same step.
            let free = inner.socket.as_ref().is_none_or(|s| s.full);
            if free && !inner.closed && mine {
                s.restored
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                *lock(&s.client) = client;
                let requeued = inner.has_in_flight();
                let left = inner.drop_socket();
                if inner.resuming {
                    self.counters.ws(WsCount::Requeued, u64::from(requeued));
                    let dropped = inner.hold_first(left);
                    self.counters.ws(WsCount::EventsDropped, dropped);
                }
                inner.generation += 1;
                // The held events go through the new socket's queue like any other message, so
                // they are kept (in flight, then queued) if this connection is lost or taken
                // over before they are sent. Its loop sends them right after `ready`.
                let mut socket = socket;
                socket
                    .queue
                    .extend(inner.pending.drain(..).map(|m| (m, true)));
                let held = socket.queue.len();
                inner.socket = Some(socket);
                let initial = vec![(
                    json!({"op": "ready", "resumed": true, "sessionId": s.id}).to_string(),
                    false,
                )];
                info!(session = %s.id, pending = held, "session resumed");
                let generation = inner.generation;
                drop(inner);
                return Ok(Connection {
                    session: s,
                    generation,
                    resumed: true,
                    initial,
                    wake,
                });
            }
            debug!(session = %s.id, "session cannot be taken over (connected or another user)");
        }
        if let Some(p) = caller {
            if !p.reserve_session() {
                return Err("session limit of this key reached");
            }
        }
        let mut id = session_id();
        while sessions.contains_key(&id) {
            id = session_id();
        }
        let s = Arc::new(Session {
            id: id.clone(),
            user,
            owner: caller.clone(),
            activity: self.activity.clone(),
            counters: self.counters.clone(),
            inner: Mutex::new(SessionInner {
                socket: Some(socket),
                generation: 1,
                resuming: false,
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                pending: VecDeque::new(),
                players: HashMap::new(),
                closed: false,
            }),
            restored: std::sync::atomic::AtomicBool::new(false),
            client: Mutex::new(client),
        });
        sessions.insert(id.clone(), s.clone());
        info!(session = %id, user, "new session");
        Ok(Connection {
            session: s,
            generation: 1,
            resumed: false,
            initial: vec![(
                json!({"op": "ready", "resumed": false, "sessionId": id}).to_string(),
                false,
            )],
            wake,
        })
    }

    /// The WS closed. If resuming is on a timer is set, otherwise the session is destroyed at once.
    /// `unsent`: messages that could not be sent; what is left in the queue is collected too,
    /// and events are held. Does nothing if the connection was taken over meanwhile (the
    /// takeover moved its queue already).
    pub fn disconnected(
        self: &Arc<Self>,
        s: &Arc<Session>,
        generation: u64,
        mut unsent: Vec<Outgoing>,
    ) {
        let mut inner = lock(&s.inner);
        if inner.generation != generation || inner.closed {
            return;
        }
        let requeued = inner.has_in_flight();
        unsent.extend(inner.drop_socket());
        if inner.resuming {
            self.counters.ws(WsCount::Requeued, u64::from(requeued));
            // Anything already held came after these (held once the queue was full).
            let dropped = inner.hold_first(unsent);
            self.counters.ws(WsCount::EventsDropped, dropped);
        }
        if !inner.resuming {
            drop(inner);
            info!(session = %s.id, "WS closed, resuming off: deleting session");
            self.destroy_session(s);
            return;
        }
        let timeout = Duration::from_secs(inner.timeout_secs);
        drop(inner);
        info!(session = %s.id, secs = timeout.as_secs(), "WS closed, holding session");
        self.hold(s.clone(), generation, timeout);
    }

    /// Destroys the session after `timeout` unless a client took it over meanwhile.
    fn hold(self: &Arc<Self>, s: Arc<Session>, generation: u64, timeout: Duration) {
        let state = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let Some(state) = state.upgrade() else { return };
            let expired = {
                let inner = lock(&s.inner);
                inner.generation == generation && inner.socket.is_none() && !inner.closed
            };
            if expired {
                info!(session = %s.id, "resume timeout expired: deleting session");
                state.destroy_session(&s);
            }
        });
    }

    /// A session from the state file ([`crate::persist`]): no socket, resuming on, destroyed after
    /// its timeout (counted from now) unless its client comes back with its `Session-Id`.
    /// `None` if the id is taken or the key has no session left.
    pub fn restore_session(
        self: &Arc<Self>,
        id: String,
        user: u64,
        owner: Caller,
        timeout_secs: u64,
    ) -> Option<Arc<Session>> {
        let mut sessions = lock(&self.sessions);
        if sessions.contains_key(&id) {
            return None;
        }
        if let Some(p) = &owner
            && !p.reserve_session()
        {
            return None;
        }
        let s = Arc::new(Session {
            id: id.clone(),
            user,
            owner,
            activity: self.activity.clone(),
            counters: self.counters.clone(),
            inner: Mutex::new(SessionInner {
                socket: None,
                generation: 0,
                resuming: true,
                timeout_secs,
                pending: VecDeque::new(),
                players: HashMap::new(),
                closed: false,
            }),
            restored: std::sync::atomic::AtomicBool::new(true),
            client: Mutex::new(String::new()),
        });
        sessions.insert(id, s.clone());
        drop(sessions);
        self.hold(s.clone(), 0, Duration::from_secs(timeout_secs));
        Some(s)
    }

    /// A client is making a player for `guild`: a restored session of the same bot that its client
    /// has not taken over (it connected anew instead) still plays there on the same voice session.
    /// Its player is closed so two engines never share one voice connection.
    pub fn drop_restored_orphans(&self, session: &Session, guild: u64) {
        for other in self.all_sessions() {
            if other.id != session.id
                && other.restored.load(std::sync::atomic::Ordering::Relaxed)
                && other.user == session.user
                && auth::same(&other.owner, &session.owner)
                && other.player(guild).is_some()
            {
                info!(session = %other.id, guild, "restored player replaced by a new session's");
                other.remove_player(guild);
            }
        }
    }

    /// Sessions worth restoring after a restart (resuming on), with their players
    /// ([`crate::persist`]).
    pub fn saved_sessions(&self) -> Vec<Value> {
        self.all_sessions()
            .iter()
            .filter_map(|s| {
                let (resuming, timeout, closed, players) = {
                    let inner = lock(&s.inner);
                    (
                        inner.resuming,
                        inner.timeout_secs,
                        inner.closed,
                        inner.players.values().cloned().collect::<Vec<_>>(),
                    )
                };
                (resuming && !closed).then(|| {
                    json!({
                        "id": s.id,
                        "user": s.user.to_string(),
                        "keyId": s.owner.as_ref().map(|p| p.key_id),
                        "timeout": timeout,
                        "players": players.iter().filter_map(|p| p.saved()).collect::<Vec<_>>(),
                    })
                })
            })
            .collect()
    }

    fn destroy_session(&self, s: &Arc<Session>) {
        if lock(&self.sessions).remove(&s.id).is_none() {
            return; // already destroyed (revoked and timed out at once)
        }
        let players: Vec<_> = {
            let mut inner = lock(&s.inner);
            inner.closed = true;
            // (Its loop is woken and stops: the session is closed.)
            inner.drop_socket();
            inner.pending.clear();
            inner.players.drain().map(|(_, p)| p).collect()
        };
        // `close` hands back the slot flag, so a PATCH racing this cannot count it twice.
        let filtered = players.iter().filter(|p| p.close()).count();
        if let Some(owner) = &s.owner {
            Principal::release(&owner.sessions, 1);
            Principal::release(&owner.players, players.len());
            Principal::release(&owner.filtered, filtered);
        }
    }

    /// Node report for the hosted service: counters, last-minute frames, voice ping and DAVE
    /// state over connected players, process numbers.
    pub fn node_metrics(&self) -> serde_json::Value {
        let s = self.metrics_snapshot();
        let (mut pings, mut dave) = (Vec::new(), [0u64; 3]);
        for session in self.all_sessions() {
            for p in session.players() {
                if let Some((ping, d)) = p.voice_status() {
                    if ping >= 0 {
                        pings.push(ping as u64);
                    }
                    dave[match d {
                        Some(true) => 0,
                        Some(false) => 1,
                        None => 2,
                    }] += 1;
                }
            }
        }
        let ping_avg = (!pings.is_empty()).then(|| pings.iter().sum::<u64>() / pings.len() as u64);
        let mut v = self.counters.json();
        v["version"] = env!("CARGO_PKG_VERSION").into();
        v["sessions"] = s.sessions.into();
        v["memoryAllocated"] = s.memory_allocated.into();
        v["cpuSeconds"] = s.cpu_seconds.into();
        v["frames"] =
            serde_json::json!({"sent": s.frames.0, "nulled": s.frames.1, "deficit": s.frames.2});
        v["ping"] =
            serde_json::json!({"avg": ping_avg, "max": pings.iter().max(), "players": pings.len()});
        v["dave"] = serde_json::json!({"encrypted": dave[0], "pending": dave[1], "off": dave[2]});
        v["ws"]["queued"] = s.ws_queued.0.into();
        v["ws"]["longestQueue"] = s.ws_queued.1.into();
        v["ws"]["held"] = s.ws_held.into();
        v
    }

    /// Values for `/metrics`.
    pub fn metrics_snapshot(&self) -> Snapshot {
        let sessions = self.all_sessions();
        let (mut players, mut playing) = (0, 0);
        let mut frames = (0u64, 0u64, 0i64);
        let (mut ws_queued, mut ws_held) = ((0, 0), 0);
        for s in &sessions {
            let (queued, held) = s.ws_levels();
            ws_queued = (ws_queued.0 + queued, ws_queued.1.max(queued));
            ws_held += held;
            for p in s.players() {
                players += 1;
                if p.is_playing() {
                    playing += 1;
                    if let Some(k) = p.frame_stats() {
                        frames.0 += k.sent;
                        frames.1 += k.nulled;
                        frames.2 += k.deficit;
                    }
                }
            }
        }
        let (_, used, allocated, _) = crate::system::memory();
        Snapshot {
            sessions: sessions.len(),
            players,
            playing,
            uptime_s: self.started.elapsed().as_secs_f64(),
            memory_used: used,
            memory_allocated: allocated,
            cpu_seconds: crate::system::process_cpu_seconds(),
            frames,
            ws_queued,
            ws_held,
        }
    }

    /// Everything the admin dashboard shows, read from process memory: CPU, memory, players,
    /// sessions with their players, recently started tracks, counters, YouTube health and cache
    /// entries. No voice token or user credential is included.
    pub fn dashboard_snapshot(&self) -> Value {
        let sessions = self.all_sessions();
        let snap = self.metrics_snapshot();
        let (process_load, system_load) = {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            lock(&self.dashboard_cpu).measure(cores)
        };
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let (free, used, allocated, reservable) = crate::system::memory();
        let recent: Vec<Value> = self.activity.snapshot().iter().map(|t| t.json()).collect();
        let session_views: Vec<Value> = sessions.iter().map(|s| s.dashboard_view()).collect();
        let counters = self.node_metrics();
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "sampledAt": crate::player::now_ms(),
            "uptime": self.started.elapsed().as_millis() as u64,
            "players": snap.players,
            "playingPlayers": snap.playing,
            "sessions": snap.sessions,
            "cpu": {
                "processLoad": process_load,
                "systemLoad": system_load,
                "cores": cores,
                "seconds": snap.cpu_seconds,
            },
            "memory": {
                "free": free,
                "used": used,
                "allocated": allocated,
                "reservable": reservable,
            },
            "frames": {
                "sent": snap.frames.0,
                "nulled": snap.frames.1,
                "deficit": snap.frames.2,
            },
            "ws": {
                "queued": snap.ws_queued.0,
                "longestQueue": snap.ws_queued.1,
                "held": snap.ws_held,
            },
            "cacheEntries": rl_sources::cache_entries(),
            "counters": counters,
            "recentTracks": recent,
            "sessionsDetail": session_views,
        })
    }

    /// Per hosted key, what is using it now: its sessions (the bot's user id, its `Client-Name`,
    /// whether its socket is connected) and its players. Keys with no session are left out;
    /// password sessions have no key and are not listed. Nothing about guilds or tracks.
    pub fn key_usage(&self) -> Vec<Value> {
        let mut keys: std::collections::BTreeMap<
            i64,
            (Arc<crate::auth::Principal>, Vec<Value>, usize),
        > = std::collections::BTreeMap::new();
        for s in self.all_sessions() {
            let Some(p) = &s.owner else { continue };
            let connected = lock(&s.inner).socket.as_ref().is_some_and(|s| !s.full);
            let playing = s.players().iter().filter(|x| x.is_playing()).count();
            let e = keys
                .entry(p.key_id)
                .or_insert_with(|| (p.clone(), Vec::new(), 0));
            e.1.push(json!({
                "bot": s.user.to_string(),
                "client": lock(&s.client).clone(),
                "connected": connected,
            }));
            e.2 += playing;
        }
        keys.into_iter()
            .map(|(id, (p, sessions, playing))| {
                json!({
                    "id": id,
                    "sessions": sessions,
                    "players": p.player_count(),
                    "playing": playing,
                    "filtered": p.filtered_count(),
                })
            })
            .collect()
    }

    /// This process's CPU share (0–1) since the last call, for a caller that asks at a steady
    /// pace (the hosted report every 10 s). `stats` shares its meter with every WS session's
    /// tick, so its window can be a second or two: on Windows, whose process times move in
    /// ~15.6 ms steps, a light load then reads as 0. This meter is not touched by anything else.
    pub fn report_load(&self) -> f64 {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        lock(&self.report_cpu).measure(cores).0
    }

    /// Players across all sessions and how many of them are playing (Lavalink `players`,
    /// `playingPlayers`).
    pub fn player_counts(&self) -> (usize, usize) {
        let mut players = 0usize;
        let mut playing = 0usize;
        for s in self.all_sessions() {
            for p in s.players() {
                players += 1;
                if p.is_playing() {
                    playing += 1;
                }
            }
        }
        (players, playing)
    }

    /// Lavalink `Stats`. `session`: for WS (that session's `frameStats`); `None` on REST →
    /// `frameStats: null`.
    pub fn stats(&self, session: Option<&Session>) -> Value {
        let (players, playing) = self.player_counts();
        // Like Lavalink: the average over players that have data.
        let frames = session.and_then(|s| {
            let v: Vec<_> = s
                .players()
                .iter()
                // Lavalink: only playing players (`frameStats` is null once the track ends).
                .filter(|p| p.is_playing())
                .filter_map(|p| p.frame_stats())
                .collect();
            if v.is_empty() {
                return None;
            }
            let n = v.len() as u64;
            Some(json!({
                "sent": v.iter().map(|k| k.sent).sum::<u64>() / n,
                "nulled": v.iter().map(|k| k.nulled).sum::<u64>() / n,
                "deficit": v.iter().map(|k| k.deficit).sum::<i64>() / n as i64,
            }))
        });
        let (free, used, allocated, reservable) = crate::system::memory();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let (process_load, system_load) = lock(&self.cpu).measure(cores);
        json!({
            "players": players,
            "playingPlayers": playing,
            "uptime": self.started.elapsed().as_millis() as u64,
            "memory": {
                "free": free,
                "used": used,
                "allocated": allocated,
                "reservable": reservable,
            },
            "cpu": {
                "cores": cores,
                "systemLoad": system_load,
                "lavalinkLoad": process_load,
            },
            "frameStats": frames,
        })
    }
}

impl Session {
    /// Messages now: in the socket's queue (in flight included), and held for resuming.
    pub(crate) fn ws_levels(&self) -> (usize, usize) {
        let inner = lock(&self.inner);
        let queued = inner
            .socket
            .as_ref()
            .map_or(0, |s| s.queue.len() + usize::from(s.in_flight.is_some()));
        (queued, inner.pending.len())
    }

    /// The next message for the loop of connection `generation`.
    pub(crate) fn next_outgoing(&self, generation: u64) -> NextOutgoing {
        let mut inner = lock(&self.inner);
        if inner.generation != generation || inner.closed {
            return NextOutgoing::Stop;
        }
        match inner.socket.as_mut() {
            Some(s) if !s.full && s.in_flight.is_none() => match s.queue.pop_front() {
                Some(message) => {
                    s.in_flight = Some(message.clone());
                    NextOutgoing::Send {
                        message,
                        more: !s.queue.is_empty(),
                    }
                }
                None => NextOutgoing::Wait,
            },
            // (A message still in flight: `sent` first.)
            Some(s) if !s.full => NextOutgoing::Wait,
            _ => NextOutgoing::Stop,
        }
    }

    /// The message from [`Session::next_outgoing`] reached the socket of connection
    /// `generation`.
    pub(crate) fn sent(&self, generation: u64) {
        let mut inner = lock(&self.inner);
        if inner.generation == generation
            && let Some(s) = inner.socket.as_mut()
        {
            s.in_flight = None;
        }
    }

    /// Sends to the WS. Without a socket, events are held if resuming is on; the rest is dropped.
    pub fn send(&self, text: String, event: bool) {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return;
        }
        if let Some(s) = inner.socket.as_mut().filter(|s| !s.full) {
            if s.queue.len() < SOCKET_QUEUE {
                s.queue.push_back((text, event));
                s.wake.notify_one();
                return;
            }
            // The client does not keep up: its loop stops, and this, like what follows, is held
            // after what is in the queue (moved by `disconnected` or a takeover).
            warn!(session = %self.id, "WS queue full: letting the socket go");
            s.full = true;
            s.wake.notify_one();
            self.counters.ws(WsCount::QueueFull, 1);
        }
        if event && inner.resuming {
            if inner.pending.len() >= MAX_PENDING {
                inner.pending.pop_front();
                self.counters.ws(WsCount::EventsDropped, 1);
            }
            inner.pending.push_back(text);
        }
    }

    pub fn player(&self, guild: u64) -> Option<Arc<Player>> {
        lock(&self.inner).players.get(&guild).cloned()
    }

    pub fn players(&self) -> Vec<Arc<Player>> {
        let mut v: Vec<_> = lock(&self.inner).players.values().cloned().collect();
        v.sort_by_key(|p| p.guild);
        v
    }

    /// Safe view for the admin dashboard: session id, client name, and its players
    /// (see [`Player::dashboard_view`]); no voice tokens.
    pub fn dashboard_view(&self) -> Value {
        let resuming = lock(&self.inner).resuming;
        let client = lock(&self.client).clone();
        let players: Vec<Value> = self.players().iter().map(|p| p.dashboard_view()).collect();
        json!({
            "id": self.id,
            "user": self.user.to_string(),
            "client": client,
            "resuming": resuming,
            "players": players,
        })
    }

    /// Returns the player; if missing, creates the engine and starts the event task.
    /// `Err`: the session is closed or the key has reached its player limit.
    pub fn get_or_create_player(
        self: &Arc<Self>,
        guild: u64,
        factory: &dyn PlayerFactory,
    ) -> Result<Arc<Player>, &'static str> {
        let mut inner = lock(&self.inner);
        if let Some(p) = inner.players.get(&guild) {
            return Ok(p.clone());
        }
        if inner.closed {
            return Err("session closed");
        }
        if let Some(owner) = &self.owner {
            if !owner.reserve_player() {
                return Err("player limit of this key reached");
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let player = Arc::new(Player::new(guild, factory.create(guild, self.user, tx)));
        inner.players.insert(guild, player.clone());
        drop(inner);
        debug!(session = %self.id, guild, "player created");
        // The task runs until the channel closes even if the player leaves the map, so the events
        // of `close` (`Cleanup`, `WebSocketClosedEvent`) reach the bot.
        let session: Weak<Session> = Arc::downgrade(self);
        let session_id = self.id.clone();
        let p = player.clone();
        let counters = self.counters.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                debug!(guild, ?event, "engine event");
                match &event {
                    rl_player::PlayerEvent::TrackStarted => {
                        if let Some(t) = p.current_track() {
                            info!(
                                session = %session_id,
                                guild = p.guild,
                                title = %t.title,
                                author = %t.author,
                                source = t.source.name(),
                                "player: track started"
                            );
                        }
                    }
                    rl_player::PlayerEvent::TrackEnded(reason) => {
                        let title = p.current_track().map_or_else(String::new, |t| t.title);
                        info!(session = %session_id, guild = p.guild, ?reason, title = %title, "player: track ended");
                    }
                    rl_player::PlayerEvent::TrackException {
                        message, severity, ..
                    } => {
                        warn!(session = %session_id, guild = p.guild, severity, %message, "player: track exception");
                    }
                    rl_player::PlayerEvent::TrackStuck { threshold_ms } => {
                        warn!(session = %session_id, guild = p.guild, threshold_ms, "player: track stuck");
                    }
                    rl_player::PlayerEvent::VoiceClosed {
                        code,
                        reason,
                        by_remote,
                    } => {
                        warn!(session = %session_id, guild = p.guild, code, %reason, by_remote, "player: voice closed");
                    }
                    rl_player::PlayerEvent::Connected => {
                        info!(session = %session_id, guild = p.guild, "player: voice connected");
                    }
                }
                counters.event(&event);
                if let rl_player::PlayerEvent::VoiceClosed {
                    code,
                    by_remote: true,
                    ..
                } = &event
                    && rl_player::waits_for_new_voice(*code)
                    && let Some(grace) = p.restored_voice_grace()
                {
                    remove_if_voice_not_renewed(session.clone(), p.clone(), *code, grace);
                }
                let started = matches!(event, rl_player::PlayerEvent::TrackStarted);
                // A restored track: it was counted before the restart.
                let restored = started && p.starts_quietly();
                let messages = p.handle_event(event);
                let started = if started { p.current_track() } else { None };
                match session.upgrade() {
                    Some(s) => {
                        for (m, is_event) in messages {
                            s.send(m, is_event);
                        }
                    }
                    None => warn!(guild, "no session, event dropped"),
                }
                // After TrackStartEvent went out: a cached lookup answers at once, and its
                // events must not reach the client before the track they belong to.
                if let (Some(t), Some(s)) = (started, session.upgrade()) {
                    if !restored {
                        s.activity.track_started(&t);
                    }
                    if let Some(c) = p.lyrics_client() {
                        crate::lyrics::follow(session.clone(), p.clone(), c, t.clone());
                    }
                    if let Some((c, _)) = p.sponsor() {
                        crate::sponsorblock::follow(session.clone(), p.clone(), c, t);
                    }
                }
            }
        });
        Ok(player)
    }

    /// Removes the player and closes the engine (does nothing if missing).
    pub fn remove_player(&self, guild: u64) {
        let p = lock(&self.inner).players.remove(&guild);
        if let Some(p) = p {
            let filtered = p.close();
            if let Some(owner) = &self.owner {
                Principal::release(&owner.players, 1);
                Principal::release(&owner.filtered, usize::from(filtered));
            }
        }
    }

    /// `PATCH /v4/sessions/{s}`; returns the new values.
    pub fn set_resuming(&self, resuming: Option<bool>, timeout: Option<u64>) -> (bool, u64) {
        let mut inner = lock(&self.inner);
        if let Some(r) = resuming {
            inner.resuming = r;
        }
        if let Some(t) = timeout {
            inner.timeout_secs = t;
        }
        (inner.resuming, inner.timeout_secs)
    }
}

/// A player restored after a restart lost the voice session it was saved with (Discord closed it
/// with `code`, which the engine does not retry): unless a client sends new voice info within
/// `grace`, it is removed. Otherwise it would stay silent, be saved and restored again at every
/// restart, and hold one of the key's player slots (08.12.2026: 10 of 13 restored players, of
/// guilds the bot had left long before).
fn remove_if_voice_not_renewed(
    session: Weak<Session>,
    player: Arc<Player>,
    code: u16,
    grace: Duration,
) {
    tokio::spawn(async move {
        tokio::time::sleep(grace).await;
        let Some(s) = session.upgrade() else { return };
        let same = s
            .player(player.guild)
            .is_some_and(|p| Arc::ptr_eq(&p, &player));
        if same && player.restored_voice_grace().is_some() {
            info!(
                session = %s.id,
                guild = player.guild,
                code,
                secs = grace.as_secs(),
                "restored player removed: its voice session ended and no new voice info came"
            );
            s.remove_player(player.guild);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Arc<State> {
        Arc::new(State::new(
            Auth::Password("p".into()),
            Arc::new(crate::fake::FakeFactory::new()),
            Arc::new(crate::fake::FakeSource::new(Vec::new())),
            Duration::from_secs(5),
            Duration::from_secs(60),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
    }

    /// A full queue (nobody reads it) and `extra` events after it, with resuming on.
    fn overflowed(state: &State, extra: usize) -> Connection {
        let c = state.connect(None, 1, &None, "test").unwrap();
        c.session.set_resuming(Some(true), None);
        for i in 0..SOCKET_QUEUE + extra {
            c.session.send(i.to_string(), true);
        }
        c
    }

    /// The events a resuming client should get: the last `MAX_PENDING` of all sent, in order.
    fn last_held(sent: usize) -> Vec<String> {
        (sent - MAX_PENDING..sent).map(|i| i.to_string()).collect()
    }

    /// A client that does not read its queue is let go: its loop is told to stop, and the queued
    /// messages and the ones that came after are held, in order, for when it resumes.
    #[tokio::test]
    async fn a_full_socket_queue_lets_the_socket_go() {
        let state = state();
        let extra = 5;
        let c = overflowed(&state, extra);
        assert!(matches!(
            c.session.next_outgoing(c.generation),
            NextOutgoing::Stop
        ));
        assert_eq!(lock(&c.session.inner).pending.len(), extra);
        state.disconnected(&c.session, c.generation, Vec::new());
        let held: Vec<String> = lock(&c.session.inner).pending.iter().cloned().collect();
        assert_eq!(held, last_held(SOCKET_QUEUE + extra));
    }

    /// Resumed before the old loop has ended: the takeover moves the old queue itself, so the
    /// new connection gets every held event in order, and the old loop's late `disconnected`
    /// changes nothing.
    #[tokio::test]
    async fn a_resume_before_the_old_loop_ends_keeps_the_queue() {
        let state = state();
        let extra = 5;
        let old = overflowed(&state, extra);
        let new = state
            .connect(Some(&old.session.id), 1, &None, "test")
            .unwrap();
        assert!(new.resumed);
        assert!(matches!(
            old.session.next_outgoing(old.generation),
            NextOutgoing::Stop
        ));
        state.disconnected(&old.session, old.generation, Vec::new());
        assert_eq!(new.initial.len(), 1, "only `ready`");
        // The new connection's queue: the held events, then its own.
        new.session.send("after".into(), true);
        let mut expected = last_held(SOCKET_QUEUE + extra);
        expected.push("after".into());
        assert_eq!(drain(&new), expected);
    }

    /// Everything the loop of `c` would send now, each reported sent.
    fn drain(c: &Connection) -> Vec<String> {
        let mut out = Vec::new();
        while let NextOutgoing::Send {
            message: (m, _), ..
        } = c.session.next_outgoing(c.generation)
        {
            c.session.sent(c.generation);
            out.push(m);
        }
        out
    }

    /// A held event being sent on a resumed connection when that one is taken over too (and its
    /// send fails) is not lost: the resumed events go through the session's queue as well.
    #[tokio::test]
    async fn a_resent_event_survives_a_second_takeover() {
        let state = state();
        let first = state.connect(None, 1, &None, "test").unwrap();
        first.session.set_resuming(Some(true), None);
        state.disconnected(&first.session, first.generation, Vec::new());
        first.session.send("critical-event".into(), true);
        let second = state
            .connect(Some(&first.session.id), 1, &None, "test")
            .unwrap();
        // `critical-event` is being sent on the second connection...
        assert!(matches!(
            second.session.next_outgoing(second.generation),
            NextOutgoing::Send { message: (m, true), .. } if m == "critical-event"
        ));
        // ...when its queue fills up and the client comes back once more.
        for _ in 0..=SOCKET_QUEUE {
            second.session.send("filler".into(), false);
        }
        second.session.send("later-event".into(), true);
        let third = state
            .connect(Some(&first.session.id), 1, &None, "test")
            .unwrap();
        state.disconnected(&second.session, second.generation, Vec::new());
        assert_eq!(drain(&third), ["critical-event", "later-event"]);
    }

    /// A message taken from the queue whose send on the old socket was still running when the
    /// session was taken over (and then failed) is not lost: it comes first on the new one.
    #[tokio::test]
    async fn the_message_in_flight_survives_a_takeover() {
        let state = state();
        let old = state.connect(None, 1, &None, "test").unwrap();
        old.session.set_resuming(Some(true), None);
        old.session.send("critical-event".into(), true);
        assert!(matches!(
            old.session.next_outgoing(old.generation),
            NextOutgoing::Send { .. }
        ));
        // While it is being sent the queue fills up and the client comes back.
        for _ in 0..=SOCKET_QUEUE {
            old.session.send("filler".into(), false);
        }
        old.session.send("later-event".into(), true);
        let new = state
            .connect(Some(&old.session.id), 1, &None, "test")
            .unwrap();
        // The old send fails; its loop's late calls change nothing.
        state.disconnected(&old.session, old.generation, Vec::new());
        old.session.sent(old.generation);
        assert_eq!(drain(&new), ["critical-event", "later-event"]);
    }

    /// A message that was sent is not held again when the connection drops afterwards.
    #[tokio::test]
    async fn a_sent_message_is_not_held_again() {
        let state = state();
        let c = state.connect(None, 1, &None, "test").unwrap();
        c.session.set_resuming(Some(true), None);
        c.session.send("delivered".into(), true);
        assert!(matches!(
            c.session.next_outgoing(c.generation),
            NextOutgoing::Send { .. }
        ));
        c.session.sent(c.generation);
        state.disconnected(&c.session, c.generation, Vec::new());
        assert!(lock(&c.session.inner).pending.is_empty());
    }
}
