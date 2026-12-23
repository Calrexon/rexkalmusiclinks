//! Audio engine abstraction. The server uses the engine only through these two traits, so the
//! tests run with a fake engine (`crate::fake`). The real adapter wraps `rl_player::Player`.

use rl_player::{FrameStats, PlayerEvent, PlayerState, TrackSource, VoiceInfo};
use tokio::sync::mpsc::UnboundedSender;

/// The player of one guild; the methods match `rl_player::Player` one to one.
/// Commands must be queued without waiting (the server calls them under a lock).
///
/// Event contract (same as Lavalink): every `play` gets exactly one `TrackEnded` (`Replaced` if
/// interrupted, `LoadFailed` if it cannot load, …) and before it at most one `TrackStarted`.
/// The server matches tracks to events in this order.
pub trait Engine: Send {
    /// `channel`: voice channel id (DAVE group id; `voice.channelId`).
    fn voice_info(&self, info: VoiceInfo, channel: Option<u64>);
    fn play(&self, source: TrackSource, position_ms: u64);
    /// [`Engine::play`], looking the track up only after `delay` (a restored track).
    fn play_after(&self, source: TrackSource, position_ms: u64, delay: std::time::Duration) {
        let _ = delay;
        self.play(source, position_ms);
    }
    fn stop(&self);
    fn pause(&self, pause: bool);
    fn volume(&self, level: u16);
    fn seek(&self, position_ms: u64);
    fn filters(&self, filters: serde_json::Value);
    fn state(&self) -> PlayerState;
    fn frame_stats(&self) -> Option<FrameStats>;
    /// DAVE state: `None` not used (or unknown), `Some(frame key ready)`.
    fn dave(&self) -> Option<bool> {
        None
    }
    fn close(self: Box<Self>);
}

/// Creates players. `user`: WS `User-Id` (the bot's id, for DAVE).
pub trait PlayerFactory: Send + Sync + 'static {
    fn create(
        &self,
        guild_id: u64,
        user: u64,
        events: UnboundedSender<PlayerEvent>,
    ) -> Box<dyn Engine>;
}

impl Engine for rl_player::Player {
    fn voice_info(&self, info: VoiceInfo, channel: Option<u64>) {
        rl_player::Player::voice_info_with_channel(self, info, channel)
    }
    fn play(&self, source: TrackSource, position_ms: u64) {
        rl_player::Player::play(self, source, position_ms)
    }
    fn play_after(&self, source: TrackSource, position_ms: u64, delay: std::time::Duration) {
        rl_player::Player::play_after(self, source, position_ms, delay)
    }
    fn stop(&self) {
        rl_player::Player::stop(self)
    }
    fn pause(&self, pause: bool) {
        rl_player::Player::pause(self, pause)
    }
    fn volume(&self, level: u16) {
        rl_player::Player::volume(self, level)
    }
    fn seek(&self, position_ms: u64) {
        rl_player::Player::seek(self, position_ms)
    }
    fn filters(&self, filters: serde_json::Value) {
        rl_player::Player::filters(self, filters)
    }
    fn state(&self) -> PlayerState {
        rl_player::Player::state(self)
    }
    fn frame_stats(&self) -> Option<FrameStats> {
        rl_player::Player::frame_stats(self)
    }
    fn dave(&self) -> Option<bool> {
        rl_player::Player::dave(self)
    }
    fn close(self: Box<Self>) {
        rl_player::Player::close(*self)
    }
}

/// Real engine: one `rl_player::Player` per guild.
pub struct RealFactory {
    pub shared: rl_player::Shared,
}

impl RealFactory {
    pub fn new(shared: rl_player::Shared) -> Self {
        RealFactory { shared }
    }
}

impl PlayerFactory for RealFactory {
    fn create(
        &self,
        guild_id: u64,
        user: u64,
        events: UnboundedSender<PlayerEvent>,
    ) -> Box<dyn Engine> {
        Box::new(rl_player::Player::new(
            guild_id,
            user,
            self.shared.clone(),
            events,
        ))
    }
}
