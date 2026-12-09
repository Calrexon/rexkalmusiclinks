//! Playback state of one track: source (in-memory Opus packets or WebM/MP4 over the network),
//! seeking, volume and filters, position. Moved from `rl-tools` M3–M6; pause, volume and filters
//! are player level (as in Lavalink they carry over from track to track) and are only applied
//! here.
//!
//! Two paths: with no filter and volume 100 the source packets pass through **as is** (no
//! decoding). Otherwise [`FilterPath`]: decode → filters → volume → encode. With timescale, 0, 1
//! or several source frames are pulled for one output frame.
//!
//! **Position** ([`Playback::position_ms`]) is Lavaplayer's: the last seek target (or open
//! position) + the audio given out since (+20 per frame). Without timescale that is the source's
//! media time; with timescale it is not — with nightcore a 200 s track ends at 160 s, as on
//! Lavalink (bots draw their progress bars from it). How far into the source it is, for the time
//! left of a track, is [`Playback::source_ms`].

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use rl_media::celt_gain::PacketGain;
use rl_media::filter::{FilterConfig, FilterPath, volume_gain};
use rl_youtube::download::Downloader;
use rl_youtube::source::{Container, NetworkSource, SourceEvent, SourceInfo, StreamUrl};
use tracing::info;

/// The source being played (one per track; the size difference does not matter).
#[allow(clippy::large_enum_variant)]
pub enum Source {
    /// Opus packets read into memory (20 ms frames; Ogg Opus file, M3).
    Memory { packets: Vec<Vec<u8>>, index: usize },
    /// WebM/Opus or MP4/AAC over the network (M5–M6).
    Network {
        downloader: Downloader,
        url: Arc<StreamUrl>,
        container: Container,
        size: Option<u64>,
        source: NetworkSource,
        info: Option<SourceInfo>,
    },
}

/// The next thing from the source.
pub enum Next {
    Frame {
        data: Vec<u8>,
        time_ms: u64,
    },
    /// Not yet arrived from the network.
    Wait,
    Finished,
    Error(String),
}

impl Source {
    /// In-memory packets, from `position_ms`.
    pub fn memory(packets: Vec<Vec<u8>>, position_ms: u64) -> Self {
        let mut s = Source::Memory { packets, index: 0 };
        s.seek(position_ms);
        s
    }

    /// Opens the file over the network from `target_ms` (`container`: WebM/Opus or MP4/AAC;
    /// `size` if known). Needs a tokio runtime (the download task starts).
    pub fn network(
        downloader: Downloader,
        url: Arc<StreamUrl>,
        container: Container,
        size: Option<u64>,
        target_ms: u64,
    ) -> Self {
        let source = NetworkSource::open(
            downloader.clone(),
            url.clone(),
            container,
            target_ms,
            None,
            size,
        );
        Source::Network {
            downloader,
            url,
            container,
            size,
            source,
            info: None,
        }
    }

    fn next_item(&mut self) -> Next {
        match self {
            Source::Memory { packets, index } => {
                if *index >= packets.len() {
                    return Next::Finished;
                }
                *index += 1;
                Next::Frame {
                    data: packets[*index - 1].clone(),
                    time_ms: (*index as u64 - 1) * 20,
                }
            }
            Source::Network {
                container,
                source,
                info,
                ..
            } => loop {
                match source.try_event() {
                    None => return Next::Wait,
                    Some(SourceEvent::Info(i)) => {
                        info!(
                            duration_s = i.duration_ms().map(|m| m / 1000),
                            seek_points = i.seek_points(),
                            container = ?container,
                            "source header"
                        );
                        *info = Some(*i);
                    }
                    Some(SourceEvent::Frame { data, time_ms }) => {
                        return Next::Frame { data, time_ms };
                    }
                    Some(SourceEvent::Finished) => return Next::Finished,
                    Some(SourceEvent::Error(e)) => return Next::Error(e),
                }
            },
        }
    }

    fn seek(&mut self, ms: u64) {
        match self {
            Source::Memory { packets, index } => *index = ((ms / 20) as usize).min(packets.len()),
            Source::Network {
                downloader,
                url,
                container,
                size,
                source,
                info,
            } => {
                *source = NetworkSource::open(
                    downloader.clone(),
                    url.clone(),
                    *container,
                    ms,
                    info.clone(),
                    *size,
                )
            }
        }
    }

    /// Frames ready in the read-ahead (network source).
    pub fn ready(&self) -> Option<usize> {
        match self {
            Source::Memory { .. } => None,
            Source::Network { source, .. } => Some(source.ready()),
        }
    }
}

/// An audio frame given out, for [`Playback::rewind`].
#[derive(Debug, Clone, Copy)]
struct Out {
    /// The time of the source frame it was made from; `None` where that is not one frame
    /// (timescale, a fade, the end of the filter path).
    source_ms: Option<u64>,
    /// It went through the packet path, at this level (what the listener hears after it).
    packet: Option<f32>,
}

/// The next thing to send.
#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// Opus frame (to be encrypted with DAVE).
    Audio(Vec<u8>),
    /// Silence frame (waiting for the first frame after opening / seeking).
    Silence,
    /// No data from the network: nothing is queued on this tick (the sender counts "nulled").
    Empty,
    /// The source finished.
    Finished,
    /// Source error (download could not be recovered, volume could not be encoded…).
    Error(String),
}

/// Number of last source packets kept to warm up the decoder when switching from passthrough to
/// the filter path.
const WARMUP: usize = 3;
/// Source frames (and output frames) remembered for [`Playback::rewind`]: more than the send
/// queue holds (15 frames by default, at most 64 is useful).
const HISTORY: usize = 64;

pub struct Playback {
    pub source: Source,
    path: FilterPath,
    /// Last `WARMUP` source packets (oldest first).
    last_packets: VecDeque<Vec<u8>>,
    /// The source finished; frames waiting in the filter path are being given out.
    source_finished: bool,
    /// Lavalink `position`, by Lavaplayer's definition (`FinalPcmAudioFilter`): last seek point
    /// (or open position) + audio **output** since then (+20 per 20 ms frame). On the unfiltered
    /// path it equals the source time; with timescale it departs from the source time (with
    /// nightcore ~160 s at the end of a 200 s track) — the bot builds its progress bar from this,
    /// so it matches Lavalink.
    pub position_ms: u64,
    /// How far into the source it is: the end of the last source frame pulled (the open or seek
    /// point before the first). Unlike [`Self::position_ms`] it follows the source with timescale
    /// too, so the time left of the track is `duration - source_ms` (in source time).
    pub source_ms: u64,
    /// The first frame after opening / seeking has not arrived yet.
    loading: bool,
    seeking: Option<(Instant, u64)>,
    pub audio_frames: u64,
    /// The gain of the last audio the listener was sent before this track (1: none, or silence
    /// since); the engine keeps it current until the first frame.
    pub heard: f32,
    pub reencoded: u64,
    /// Loudness normalization of this track (linear, 1 = none), multiplied into the volume.
    track_gain: f32,
    /// Fading out (stop / skip): output frames left, the last one reaching zero gain.
    fade: Option<u8>,
    /// Experimental (`with_packet_volume`): with no filter and a gain of at most 1 the volume is
    /// changed inside the source packets instead of on the filter path. `None`: off, not built
    /// in, or the track has packets it cannot handle.
    packet: Option<PacketGain>,
    /// The packet path is in use: the listener's decoder follows its output.
    packet_open: bool,
    /// The `volume` filter's factor in the last block the filter path made (its chain applies it,
    /// apart from the player gain).
    path_filter_volume: f32,
    /// The listener's level the filter path was opened at from the packet path, until its first
    /// block: if the `volume` filter changes before then (the source was waiting), the player
    /// gain it starts from is worked out again from this.
    path_level: Option<f32>,
    /// The level the last audio frame went out at (the `volume` filter and loudness in it, not a
    /// fade; 1 when it passed through as it was).
    out_gain: f32,
    /// Checks only: the source gives nothing for this many calls.
    #[cfg(test)]
    pub(crate) stall: u32,
    /// Frames whose volume was changed inside the packet.
    pub packet_frames: u64,
    /// Checks only: the last frame given went through the packet path.
    pub last_in_packet: bool,
    /// The last source frames pulled (time, packet; oldest first), for [`Playback::rewind`].
    history: VecDeque<(u64, Vec<u8>)>,
    /// Source frames to give again before the source (taken back by a rewind).
    replay: VecDeque<(u64, Vec<u8>)>,
    /// The audio frames given out (oldest first).
    outputs: VecDeque<Out>,
    /// The time of the source frame last fed to the filter path.
    fed_ms: u64,
    /// Every filter path output since it was opened is one source frame (no timescale).
    fed_exact: bool,
}

/// The player gain at which the filter path goes on from `level` (what the listener hears, the
/// `volume` filter in it): its chain multiplies by `filter_volume` again. Only when that
/// division gives no usable gain (a factor of 0, or so small the quotient is past
/// [`MAX_PLAYER_GAIN`] or not finite) does the gain start where it is going (`target`); a
/// small but real factor still divides, so the level ramps on from what the listener hears
/// instead of jumping.
fn player_gain(level: f32, filter_volume: f32, target: f32) -> f32 {
    let q = level / filter_volume;
    if filter_volume > 0.0 && q.is_finite() && q <= MAX_PLAYER_GAIN {
        q
    } else {
        target
    }
}

/// Above this [`player_gain`] gives up dividing (the ramp's arithmetic stays in range).
const MAX_PLAYER_GAIN: f32 = 1e6;

/// Frames of a fade-out (20 ms; the gain ramps 1 → 0 across it). Two frames (40 ms) until
/// 07.12.2026: one is heard ~15 ms sooner on skip / stop, and no click was heard on a real Discord
/// client (four skips, loud parts).
pub const FADE_FRAMES: u8 = 1;

impl Playback {
    /// `position_ms`: the position the source was opened at (shown as the position until the
    /// first frame arrives).
    pub fn new(source: Source, position_ms: u64) -> Result<Self, String> {
        Ok(Playback {
            source,
            path: FilterPath::new()?,
            last_packets: VecDeque::with_capacity(WARMUP),
            source_finished: false,
            position_ms,
            source_ms: position_ms,
            loading: true,
            seeking: None,
            audio_frames: 0,
            heard: 1.0,
            reencoded: 0,
            track_gain: 1.0,
            fade: None,
            packet: None,
            packet_open: false,
            path_filter_volume: 1.0,
            path_level: None,
            out_gain: 1.0,
            #[cfg(test)]
            stall: 0,
            packet_frames: 0,
            last_in_packet: false,
            history: VecDeque::with_capacity(HISTORY),
            replay: VecDeque::new(),
            outputs: VecDeque::with_capacity(HISTORY),
            fed_ms: 0,
            fed_exact: true,
        })
    }

    /// The next source frame: first the frames a rewind took back, then the source. Every frame
    /// is remembered for the next rewind.
    fn next_source(&mut self) -> Next {
        let (time_ms, data) = match self.replay.pop_front() {
            Some(f) => f,
            None => match self.source.next_item() {
                Next::Frame { data, time_ms } => (time_ms, data),
                other => return other,
            },
        };
        if self.history.len() >= HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((time_ms, data.clone()));
        Next::Frame { data, time_ms }
    }

    fn output(&mut self, source_ms: Option<u64>, packet: Option<f32>) {
        if self.outputs.len() >= HISTORY {
            self.outputs.pop_front();
        }
        self.outputs.push_back(Out { source_ms, packet });
    }

    /// Timescale is on, so frames cannot be made again from the source: after a volume change
    /// only, the filter path makes the last `frames` again from its chain output at the new
    /// `volume` (see [`FilterPath::regain`]). `false` (nothing changed) if it cannot.
    pub fn regain(&mut self, frames: usize, volume: u16) -> bool {
        if frames == 0 {
            return true;
        }
        if self.fade.is_some()
            || self.source_finished
            || self.packet_open
            || frames > self.outputs.len()
        {
            return false;
        }
        let to = volume_gain(volume) * self.track_gain;
        if !self.path.regain(frames, self.path.current_gain(), to) {
            return false;
        }
        self.outputs.truncate(self.outputs.len() - frames);
        self.position_ms = self.position_ms.saturating_sub(20 * frames as u64);
        info!(
            frames,
            position_ms = self.position_ms,
            "regained at the new volume"
        );
        true
    }

    /// Takes back the last `frames` audio frames given out (they were dropped from the send queue
    /// unheard): they are made again from their source frames, with the volume and filters as they
    /// are then. `false` (nothing changed) when that cannot be done exactly: they are not all from
    /// this track's source frames one to one (timescale, a fade, the end of the track), they
    /// moved onto or off the packet path, or they are no longer remembered.
    ///
    /// On the packet path, which follows the listener's decoder: it starts again from the frames
    /// before the first one taken back, at the level the listener heard after the last one sent,
    /// and its first frame is coded without prediction (the decoder's state is then not needed).
    pub fn rewind(&mut self, frames: usize) -> bool {
        if frames == 0 {
            return true;
        }
        if self.fade.is_some() || self.source_finished || self.loading {
            return false;
        }
        let Some(first) = self.outputs.len().checked_sub(frames) else {
            return false;
        };
        let taken: Vec<_> = self.outputs.range(first..).copied().collect();
        if taken.iter().any(|o| o.source_ms.is_none()) {
            return false;
        }
        // All of them, and the last one sent, on the path that is in use now.
        let previous = first.checked_sub(1).map(|i| self.outputs[i]);
        let on_packet = |o: &Out| o.packet.is_some() == self.packet_open;
        if !taken.iter().all(on_packet) || !previous.as_ref().is_none_or(on_packet) {
            return false;
        }
        let heard = match previous.and_then(|o| o.packet) {
            Some(level) => level,
            None if self.packet_open => return false,
            None => 1.0,
        };
        if self.packet_open && self.path.is_open() {
            return false;
        }
        let Some(from) = taken.first().and_then(|o| o.source_ms) else {
            return false;
        };
        let Some(at) = self.history.iter().position(|(t, _)| *t == from) else {
            return false;
        };
        let mut again: VecDeque<_> = self.history.drain(at..).collect();
        again.extend(self.replay.drain(..));
        self.replay = again;
        self.outputs.truncate(first);
        self.last_packets = self
            .history
            .iter()
            .skip(at.saturating_sub(WARMUP))
            .map(|(_, p)| p.clone())
            .collect();
        if self.path.is_open() {
            // Decoder and filters start again from the frames before the first one taken back
            // (the gain reached is kept: it is what the listener heard).
            if self
                .path
                .open(self.last_packets.iter().map(Vec::as_slice))
                .is_err()
            {
                return false;
            }
            self.fed_exact = true;
        }
        if self.packet_open
            && let Some(p) = self.packet.as_mut()
        {
            p.open(self.last_packets.iter().map(Vec::as_slice), heard, false);
        }
        self.position_ms = from;
        self.source_ms = from;
        info!(frames, position_ms = from, "rewound");
        true
    }

    /// Experimental: change the volume inside the packets where that is possible (no filter but
    /// `volume`, a gain of at most 1 with that filter in it, CELT packets) instead of decoding and encoding again. Without the
    /// `packet-gain` feature this does nothing.
    pub fn with_packet_volume(mut self, on: bool) -> Self {
        self.packet = if on { PacketGain::new() } else { None };
        self
    }

    /// Checks only: while the packet path is open, the gain of its last frame and the range
    /// coder's final states (as read, as written).
    #[cfg(all(test, feature = "packet-gain"))]
    pub(crate) fn packet_probe(&self) -> Option<(f32, (u32, u32))> {
        self.packet
            .as_ref()
            .filter(|_| self.packet_open)
            .map(|p| (p.current_gain(), p.final_ranges()))
    }

    /// A silence frame was sent in place of this track's audio (paused, or no key yet).
    pub fn silence_sent(&mut self) {
        if let Some(p) = self.packet.as_mut().filter(|_| self.packet_open) {
            p.silence_sent();
        }
    }

    /// Stop / skip: the next [`FADE_FRAMES`] frames ramp down to silence, then `Finished`.
    pub fn start_fade(&mut self) {
        self.fade = Some(FADE_FRAMES);
    }

    /// Loudness normalization gain for this track (1 = none; anything else re-encodes).
    pub fn with_track_gain(mut self, gain: f32) -> Self {
        self.track_gain = gain;
        self
    }

    pub fn seek(&mut self, ms: u64) {
        info!(target_ms = ms, position_ms = self.position_ms, "seek");
        self.source.seek(ms);
        self.position_ms = ms;
        self.source_ms = ms;
        self.loading = true;
        self.seeking = Some((Instant::now(), ms));
        // The packet path keeps its state: a listener's decoder goes on from the frames before
        // the seek too.
        self.path.reset();
        self.last_packets.clear();
        self.source_finished = false;
        self.history.clear();
        self.replay.clear();
        self.outputs.clear();
        self.fed_exact = true;
    }

    /// The next frame; `volume` is Lavalink `volume` (0–1000, 100 = unchanged), `filter` Lavalink
    /// `filters`.
    pub fn next_output(&mut self, volume: u16, filter: &FilterConfig) -> Output {
        self.last_in_packet = false;
        // (The packet path sets its own, ramping, gain below.)
        self.out_gain = volume_gain(volume) * self.track_gain * filter.volume_factor();
        if self.source_finished {
            // Frames left in the filter path, then the end.
            return match self.path.next_frame() {
                Ok(Some(p)) => self.reencoded_frame(p),
                Ok(None) => Output::Finished,
                Err(e) => Output::Error(e),
            };
        }
        let fade = match self.fade {
            Some(0) => return Output::Finished,
            Some(left) => f32::from(left - 1) / f32::from(FADE_FRAMES),
            None => 1.0,
        };
        let gain = volume_gain(volume) * self.track_gain * fade;
        // The packet path takes the `volume` filter with the player gain; the filter path leaves
        // it to its chain.
        let filter_volume = filter.volume_factor();
        let in_packet = match self.packet_path(gain, filter) {
            Ok(on) => on,
            Err(output) => return output,
        };
        // While the gain returns to 1 the path also stays open until it reaches 1. A fade always
        // goes through it: only a re-encoded frame counts a fade frame down (with the volume
        // at 200 the first fade frame's gain is exactly 1, and passing it through would hold the
        // fade there for good).
        let mut long = !in_packet
            && (filter.is_active()
                || gain != 1.0
                || self.fade.is_some()
                || self.path.current_gain() != 1.0);
        if !long && self.path.is_open() {
            // Back to passthrough: first the ready frames (already passed in the source), then
            // passthrough.
            match self.path.next_frame() {
                Ok(Some(p)) => return self.reencoded_frame(p),
                Ok(None) => {}
                Err(e) => return Output::Error(e),
            }
            info!(
                position_ms = self.position_ms,
                "filter path closed, frames pass through"
            );
            self.path.close();
            self.path_level = None;
        }
        if long && !self.path.is_open() {
            info!(position_ms = self.position_ms, "filter path opened");
            if let Err(e) = self.path.open(self.last_packets.iter().map(Vec::as_slice)) {
                return Output::Error(format!("filter path: {e}"));
            }
            self.path_filter_volume = 1.0;
            self.path_level = None;
            self.fed_exact = true;
        }
        loop {
            if long {
                match self.path.next_frame() {
                    Ok(Some(p)) => return self.reencoded_frame(p),
                    Ok(None) => {}
                    Err(e) => return Output::Error(e),
                }
            }
            #[cfg(test)]
            if self.stall > 0 {
                // The source has nothing yet (as `Next::Wait`).
                self.stall -= 1;
                return if self.loading {
                    Output::Silence
                } else {
                    Output::Empty
                };
            }
            let (data, time_ms) = match self.next_source() {
                Next::Wait if self.loading => return Output::Silence,
                Next::Wait => return Output::Empty,
                Next::Finished => {
                    info!(position_ms = self.position_ms, "track finished");
                    if !long {
                        return Output::Finished;
                    }
                    self.source_finished = true;
                    self.path.drain(gain);
                    return self.next_output(volume, filter);
                }
                Next::Error(e) => {
                    tracing::warn!(%e, position_ms = self.position_ms, "source error");
                    return Output::Error(e);
                }
                Next::Frame { data, time_ms } => (data, time_ms),
            };
            self.source_ms = time_ms + 20;
            if self.loading {
                self.loading = false;
                // Base: the time of the first source frame after opening/seeking.
                self.position_ms = time_ms;
                if let Some((at, target)) = self.seeking.take() {
                    info!(
                        target_ms = target,
                        first_frame_ms = time_ms,
                        delay_ms = at.elapsed().as_millis() as u64,
                        "seek: first frame ready"
                    );
                }
            }
            self.audio_frames += 1;
            if in_packet && !long {
                if let Some(out) = self
                    .packet
                    .as_mut()
                    .and_then(|p| p.apply(&data, gain * filter_volume))
                {
                    self.keep(&data);
                    let level = self.packet.as_ref().map_or(1.0, |p| p.current_gain());
                    self.output(Some(time_ms), Some(level));
                    self.packet_frames += 1;
                    self.last_in_packet = true;
                    self.position_ms += 20;
                    self.out_gain = self.packet.as_ref().map_or(1.0, |p| p.current_gain());
                    return Output::Audio(out);
                }
                // A packet it cannot handle: the filter path takes over for the rest of the track,
                // from the level the listener hears now.
                let level = self.packet.take().map_or(1.0, |p| p.current_gain());
                self.packet_open = false;
                info!(
                    position_ms = self.position_ms,
                    "packet volume: unsupported packet, filter path opened"
                );
                if let Err(e) = self.path.open_at(
                    self.last_packets.iter().map(Vec::as_slice),
                    level,
                    player_gain(level, filter_volume, gain),
                ) {
                    return Output::Error(format!("filter path: {e}"));
                }
                self.path_filter_volume = filter_volume;
                // Worked out from this frame's `volume` filter already: an older level left from
                // a packet-path close must not replace it.
                self.path_level = None;
                self.fed_exact = true;
                long = true;
            }
            if !long {
                self.keep(&data);
                self.output(Some(time_ms), None);
                self.position_ms += 20;
                return Output::Audio(data);
            }
            if let Some(level) = self.path_level.take() {
                // Opened from the packet path with no block since: start from the listener's
                // level with the `volume` filter as it is now.
                self.path
                    .start_gain(player_gain(level, filter_volume, gain));
            }
            if let Err(e) = self.path.feed(&data, filter, gain) {
                return Output::Error(format!("filter path: {e}"));
            }
            self.fed_ms = time_ms;
            if filter.timescale.is_active() {
                self.fed_exact = false;
            }
            self.path_filter_volume = filter_volume;
            self.keep(&data);
        }
    }

    /// Decides whether this frame's volume is changed inside the packet, moving between the three
    /// ways a frame can go out (as it is, through the packet path, through the filter path) as
    /// needed. `Err`: a frame the filter path still held, to send first.
    fn packet_path(&mut self, gain: f32, filter: &FilterConfig) -> Result<bool, Output> {
        let Some(packet) = &mut self.packet else {
            return Ok(false);
        };
        // From here on `gain` has the `volume` filter in it, as `level` (what the listener hears).
        let (player, filter_volume) = (gain, filter.volume_factor());
        let gain = player * filter_volume;
        let wanted = self.fade.is_none() && !filter.effects_active() && gain <= 1.0;
        if self.packet_open {
            let level = packet.current_gain();
            if wanted && (gain != 1.0 || level != 1.0) {
                return Ok(true);
            }
            self.packet_open = false;
            // (A `volume` filter that brings a louder player back to exactly 1 re-encodes, as it
            // does today.)
            if wanted && filter_volume == 1.0 {
                info!(
                    position_ms = self.position_ms,
                    "packet volume closed, frames pass through"
                );
                return Ok(false);
            }
            // A filter, a volume above 100 or the stop fade: the filter path goes on from the
            // level the listener hears.
            info!(
                position_ms = self.position_ms,
                "packet volume closed, filter path opened"
            );
            self.path
                .open_at(
                    self.last_packets.iter().map(Vec::as_slice),
                    level,
                    player_gain(level, filter_volume, player),
                )
                .map_err(|e| Output::Error(format!("filter path: {e}")))?;
            self.path_filter_volume = filter_volume;
            self.path_level = Some(level);
            self.fed_exact = true;
            return Ok(false);
        }
        if !wanted || gain == 1.0 {
            return Ok(false);
        }
        let mut level = 1.0;
        let from_source = !self.path.is_open();
        if self.path.is_open() {
            // From the filter path (the filter was switched off, or the volume came back under
            // 100): once its gain is within reach, its ready frames go out first.
            level = self.path.current_gain() * self.path_filter_volume;
            if level > 1.0 {
                return Ok(false);
            }
            match self.path.next_frame() {
                Ok(Some(p)) => return Err(self.reencoded_frame(p)),
                Ok(None) => {}
                Err(e) => return Err(Output::Error(e)),
            }
            self.path.hand_over();
            self.path_level = None;
        }
        info!(position_ms = self.position_ms, "packet volume opened");
        let Some(packet) = &mut self.packet else {
            return Ok(false);
        };
        if from_source && self.audio_frames == 0 {
            // Nothing of this track has been heard yet: it starts at its level.
            level = gain;
        }
        packet.open(
            self.last_packets.iter().map(Vec::as_slice),
            level,
            from_source,
        );
        if from_source && self.audio_frames == 0 {
            packet.listener_heard(self.heard);
        }
        self.packet_open = true;
        Ok(true)
    }

    fn reencoded_frame(&mut self, p: Vec<u8>) -> Output {
        let one_frame = self.fed_exact && self.fade.is_none() && !self.source_finished;
        self.output(one_frame.then_some(self.fed_ms), None);
        if let Some(left) = &mut self.fade {
            *left = left.saturating_sub(1);
        }
        self.reencoded += 1;
        self.position_ms += 20;
        Output::Audio(p)
    }

    /// The level the last audio frame went out at: the player volume, the `volume` filter and the
    /// loudness normalization in it (1: it passed through unchanged). A stop fade is left out:
    /// the next track goes on from the level the listener's decoder was at before it.
    pub fn last_gain(&self) -> f32 {
        self.out_gain
    }

    /// Keeps the last source packets for warmup (allocations are reused).
    fn keep(&mut self, data: &[u8]) {
        let mut v = if self.last_packets.len() >= WARMUP {
            self.last_packets.pop_front().unwrap_or_default()
        } else {
            Vec::new()
        };
        v.clear();
        v.extend_from_slice(data);
        self.last_packets.push_back(v);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Opus packets of the test WebM file (rl-media test data).
    pub(crate) fn packets() -> Vec<Vec<u8>> {
        let mut a = rl_media::webm::Parser::new();
        a.feed(include_bytes!("../../rl-media/tests/data/webm-back.webm"));
        std::iter::from_fn(|| a.next_block().unwrap().map(|b| b.data)).collect()
    }

    fn audio(o: Output) -> Vec<u8> {
        match o {
            Output::Audio(v) => v,
            other => panic!("expected audio, got {other:?}"),
        }
    }

    #[test]
    fn rewind_gives_the_same_frames_again() {
        let packets = packets();
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets.clone(), 0), 0).unwrap();
        for expected in &packets[..20] {
            assert_eq!(&audio(p.next_output(100, &none)), expected);
        }
        // The last 15 were dropped from the queue: they come again, then the source goes on.
        assert!(p.rewind(15));
        assert_eq!(p.position_ms, 100);
        for (i, expected) in packets.iter().enumerate().take(25).skip(5) {
            assert_eq!(&audio(p.next_output(100, &none)), expected, "frame {i}");
        }
        assert_eq!(p.position_ms, 500);
        // Twice in a row, part of it still being given again.
        for _ in 0..3 {
            p.next_output(100, &none);
        }
        assert!(p.rewind(10));
        assert_eq!(audio(p.next_output(100, &none)), packets[18]);
        // More than was given out: refused, nothing changes.
        assert!(!p.rewind(1000));
        assert_eq!(audio(p.next_output(100, &none)), packets[19]);
    }

    #[test]
    fn rewind_makes_the_frames_again_with_new_settings() {
        let packets = packets();
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets.clone(), 0), 0).unwrap();
        for _ in 0..20 {
            p.next_output(100, &none);
        }
        // Volume 50 for the frames not heard yet: re-encoded from frame 5 on.
        assert!(p.rewind(15));
        let v = audio(p.next_output(50, &none));
        assert_ne!(v, packets[5]);
        assert_eq!(p.position_ms, 120);
        for _ in 0..10 {
            p.next_output(50, &none);
        }
        // On the filter path too: back by 5 and on, position following the source.
        assert!(p.rewind(5));
        assert_eq!(p.position_ms, 220);
        p.next_output(50, &none);
        assert_eq!(p.position_ms, 240);
    }

    #[test]
    fn rewind_refused_where_frames_are_not_one_to_one() {
        let packets = packets();
        let nightcore: FilterConfig =
            FilterConfig::parse(&serde_json::json!({"timescale": {"speed": 1.25, "pitch": 1.25}}))
                .0;
        let mut p = Playback::new(Source::memory(packets.clone(), 0), 0).unwrap();
        for _ in 0..30 {
            p.next_output(100, &nightcore);
        }
        assert!(
            !p.rewind(5),
            "timescale: output frames are not one source frame each"
        );
        // A fade-out is not made again either.
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets, 0), 0).unwrap();
        for _ in 0..10 {
            p.next_output(100, &none);
        }
        p.start_fade();
        assert!(!p.rewind(3));
    }

    #[test]
    fn memory_source_seek_and_volume() {
        let packets = packets();
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets.clone(), 0), 0).unwrap();
        assert!(matches!(p.next_output(100, &none), Output::Audio(v) if v == packets[0]));
        p.seek(3000);
        assert!(matches!(p.next_output(100, &none), Output::Audio(v) if v == packets[150]));
        assert_eq!(p.position_ms, 3020);
        assert!(matches!(p.next_output(50, &none), Output::Audio(v) if v != packets[151]));
        // While the gain slides to 1 one more frame is re-encoded, then passthrough.
        assert!(matches!(p.next_output(100, &none), Output::Audio(v) if v != packets[152]));
        assert!(matches!(p.next_output(100, &none), Output::Audio(v) if v == packets[153]));
        assert_eq!(p.reencoded, 2);
        p.seek(10_000);
        assert_eq!(p.next_output(100, &none), Output::Finished);
    }

    /// A fade frame whose gain works out to exactly 1 (with two frames: volume 200 × 0.5) is still
    /// re-encoded and counts down, so the fade ends after its frames instead of passing the track
    /// through.
    #[test]
    fn fade_at_volume_200_ends() {
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets(), 0), 0).unwrap();
        for _ in 0..5 {
            assert!(matches!(p.next_output(100, &none), Output::Audio(_)));
        }
        p.start_fade();
        for _ in 0..FADE_FRAMES {
            assert!(matches!(p.next_output(200, &none), Output::Audio(_)));
        }
        assert_eq!(p.next_output(200, &none), Output::Finished);
    }

    /// A small `volume` filter is still divided by (the level ramps on from what is heard);
    /// only a factor that gives no usable gain falls back to the player gain.
    #[test]
    fn tiny_filter_volume_gives_a_finite_gain() {
        assert_eq!(player_gain(0.5, 0.5, 2.0), 1.0);
        assert!((player_gain(5e-4, 5e-4, 0.3) - 1.0).abs() < 1e-6);
        assert_eq!(player_gain(0.5, 1e-37, 0.5), 0.5);
        assert_eq!(player_gain(0.5, 0.0, 0.7), 0.7);
        assert_eq!(player_gain(0.0, 0.0, 0.7), 0.7);
    }

    #[test]
    fn fade_out_ramps_to_silence() {
        let packets = packets();
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets.clone(), 0), 0).unwrap();
        let mut out = Vec::new();
        for _ in 0..20 {
            let Output::Audio(v) = p.next_output(100, &none) else {
                panic!("audio expected");
            };
            out.push(v);
        }
        p.start_fade();
        for _ in 0..FADE_FRAMES {
            let Output::Audio(v) = p.next_output(100, &none) else {
                panic!("fade frame expected");
            };
            out.push(v);
        }
        assert_eq!(p.next_output(100, &none), Output::Finished);
        // The level of each half frame (10 ms): the fade frame goes down across it.
        let mut d = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2];
        let rms = |x: &[f32]| (x.iter().map(|x| x * x).sum::<f32>() / x.len() as f32).sqrt();
        let halves: Vec<(f32, f32)> = out
            .iter()
            .map(|f| {
                let n = d.decode_float(f, &mut pcm, false).unwrap();
                (rms(&pcm[..n]), rms(&pcm[n..n * 2]))
            })
            .collect();
        let before = halves[19].1;
        let (first, second) = halves[20];
        assert!(before > 0.01, "test audio is not silent");
        assert!(
            first < before && second < first * 0.7,
            "{before} {first} {second}"
        );
    }

    #[test]
    fn memory_source_opens_at_position() {
        let packets = packets();
        let none = FilterConfig::default();
        let mut p = Playback::new(Source::memory(packets.clone(), 1000), 1000).unwrap();
        assert_eq!(p.position_ms, 1000);
        assert!(matches!(p.next_output(100, &none), Output::Audio(v) if v == packets[50]));
        assert_eq!(p.position_ms, 1020);
    }

    fn config(v: serde_json::Value) -> FilterConfig {
        FilterConfig::parse(&v).0
    }

    fn nightcore() -> FilterConfig {
        let mut eq: Vec<serde_json::Value> = (0..15)
            .map(|b| serde_json::json!({"band": b, "gain": 0.0}))
            .collect();
        for (b, g) in [(10, 0.1), (11, 0.15), (12, 0.2), (13, 0.15), (14, 0.1)] {
            eq[b] = serde_json::json!({"band": b, "gain": g});
        }
        config(serde_json::json!({
            "equalizer": eq,
            "timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1.0}
        }))
    }

    /// Plays to the end: (number of audio frames, position at each frame).
    fn to_the_end(p: &mut Playback, volume: u16, f: &FilterConfig) -> (usize, Vec<u64>) {
        let mut frames = 0;
        let mut positions = Vec::new();
        loop {
            match p.next_output(volume, f) {
                Output::Audio(a) => {
                    assert_eq!(rl_media::ogg::packet_samples(&a), Some(960));
                    frames += 1;
                    positions.push(p.position_ms);
                }
                Output::Finished => return (frames, positions),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn timescale_volume_change_is_regained() {
        let packets = packets();
        let nc = nightcore();
        let mut p = Playback::new(Source::memory(packets, 0), 0).unwrap();
        for _ in 0..60 {
            audio(p.next_output(100, &nc));
        }
        let position = p.position_ms;
        // Not from the source (frames are not one source frame each), but from the chain output.
        assert!(!p.rewind(10));
        assert!(p.regain(10, 50));
        assert_eq!(p.position_ms, position - 200);
        for _ in 0..12 {
            audio(p.next_output(50, &nc));
        }
        assert_eq!(p.position_ms, position + 40);
        // More than is kept: refused.
        assert!(!p.regain(30, 100));
    }

    #[test]
    fn nightcore_frame_count_and_output_time() {
        let packets = packets();
        let n = packets.len();
        let mut p = Playback::new(Source::memory(packets, 0), 0).unwrap();
        let (frames, positions) = to_the_end(&mut p, 100, &nightcore());
        // 1/1.25 as many output frames (+ the half frame at the end).
        let expected = n as f64 / 1.25;
        assert!(
            (frames as f64 - expected).abs() <= 2.0,
            "{frames} frames, expected {expected}"
        );
        // Position like Lavaplayer, the audio output: 20 ms per frame, at the end frames × 20
        // (track duration/1.25).
        assert_eq!(p.position_ms, frames as u64 * 20);
        let mid = positions.len() / 2;
        assert_eq!(positions[mid + 100] - positions[mid], 2000);
        assert_eq!(p.reencoded, frames as u64);
        // The source time is the whole track: the time left is worked out from it.
        assert_eq!(p.source_ms, n as u64 * 20);
        // Asked again after Finished, still Finished.
        assert_eq!(p.next_output(100, &nightcore()), Output::Finished);
    }

    #[test]
    fn vaporwave_and_8d_frame_count() {
        let n = packets().len();
        for (f, ratio) in [
            (
                config(serde_json::json!({"timescale": {"speed": 0.85, "pitch": 0.85, "rate": 1}})),
                1.0 / 0.85,
            ),
            (
                config(serde_json::json!({"rotation": {"rotationHz": 0.125}})),
                1.0,
            ),
        ] {
            let mut p = Playback::new(Source::memory(packets(), 0), 0).unwrap();
            let (frames, _) = to_the_end(&mut p, 100, &f);
            assert_eq!(p.position_ms, frames as u64 * 20);
            let expected = n as f64 * ratio;
            assert!(
                (frames as f64 - expected).abs() <= 2.0,
                "{frames} frames, expected {expected}"
            );
        }
    }

    #[test]
    fn filter_on_then_off_returns_to_passthrough() {
        let packets = packets();
        let none = FilterConfig::default();
        let nc = nightcore();
        let mut p = Playback::new(Source::memory(packets.clone(), 0), 0).unwrap();
        for k in &packets[..10] {
            assert_eq!(p.next_output(100, &none), Output::Audio(k.clone()));
        }
        // Nightcore: 20 output frames → position advances 20 × 20 ms (Lavaplayer: audio output).
        for _ in 0..20 {
            assert!(matches!(p.next_output(100, &nc), Output::Audio(_)));
        }
        assert_eq!(p.position_ms, 10 * 20 + 20 * 20);
        // `{}`: waiting frames are given out, then source packets as is.
        let mut passthrough = None;
        for _ in 0..5 {
            if let Output::Audio(v) = p.next_output(100, &none)
                && let Some(i) = packets.iter().position(|k| *k == v)
            {
                passthrough = Some(i);
                break;
            }
        }
        let i = passthrough.expect("did not return to passthrough");
        let k = p.position_ms;
        assert_eq!(
            p.next_output(100, &none),
            Output::Audio(packets[i + 1].clone())
        );
        assert_eq!(p.position_ms, k + 20);
        // Seeking resets the filter state; the base is the seek point.
        let _ = p.next_output(100, &nc);
        p.seek(2000);
        assert!(matches!(p.next_output(100, &nc), Output::Audio(_)));
        assert!((2000..2200).contains(&p.position_ms), "{}", p.position_ms);
    }
}

/// The packet path at `Playback` level: scripted volume changes, decoded by one continuous
/// decoder as a Discord client would, against the source decoded the same way.
#[cfg(all(test, feature = "packet-gain"))]
mod packet_volume_tests {
    use super::tests::packets;
    use super::*;

    /// RMS of each 20 ms frame, decoded in one go.
    fn levels(frames: &[Vec<u8>]) -> Vec<f32> {
        let mut d = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 5760 * 2];
        frames
            .iter()
            .map(|f| {
                let n = d.decode_float(f, &mut pcm, false).unwrap();
                (pcm[..n * 2].iter().map(|x| x * x).sum::<f32>() / (n * 2) as f32).sqrt()
            })
            .collect()
    }

    fn playback(source: Vec<Vec<u8>>) -> Playback {
        let p = Playback::new(Source::memory(source, 0), 0)
            .unwrap()
            .with_packet_volume(true);
        assert!(p.packet.is_some(), "built with the packet-gain feature");
        p
    }

    fn frame(p: &mut Playback, volume: u16, filter: &FilterConfig) -> Vec<u8> {
        match p.next_output(volume, filter) {
            Output::Audio(v) => v,
            o => panic!("audio expected, got {o:?}"),
        }
    }

    /// Output level over source level, frame by frame.
    fn ratios(out: &[Vec<u8>], source: &[Vec<u8>]) -> Vec<f32> {
        levels(out)
            .iter()
            .zip(levels(source))
            .map(|(o, s)| if s > 1e-3 { o / s } else { f32::NAN })
            .collect()
    }

    fn close(r: f32, expected: f32, tolerance: f32) -> bool {
        r.is_nan() || (r / expected > 1.0 - tolerance && r / expected < 1.0 + tolerance)
    }

    /// A volume change while the packet path is in use, with the last 15 frames taken back: what
    /// the listener hears goes on from the level it had, through the packets, with no frame
    /// skipped or repeated.
    #[test]
    fn rewind_on_the_packet_path_keeps_the_level() {
        let source = packets();
        let none = FilterConfig::default();
        let mut p = playback(source.clone());
        let mut heard: Vec<_> = (0..60).map(|_| frame(&mut p, 30, &none)).collect();
        assert_eq!(p.packet_frames, 60);
        // The last 15 never went out; the volume goes to 60.
        heard.truncate(45);
        assert!(p.rewind(15));
        assert_eq!(p.position_ms, 45 * 20);
        heard.extend((0..60).map(|_| frame(&mut p, 60, &none)));
        assert_eq!(p.reencoded, 0, "it stays inside the packets");
        let r = ratios(&heard, &source[..105]);
        for (i, r) in r.iter().enumerate().skip(1) {
            let expected = match i {
                ..45 => 0.3,
                // 6 dB a frame at most: 0.3 → 0.6 in one step.
                _ => 0.6,
            };
            // The step's own frame may sit between the two levels.
            let tolerance = if i == 45 { 0.55 } else { 0.12 };
            assert!(
                close(*r, expected, tolerance),
                "frame {i}: {r}, expected {expected}"
            );
        }
        // Not when the frame before the first one taken back was not on the packet path.
        let mut p = playback(source);
        for _ in 0..10 {
            frame(&mut p, 100, &none);
        }
        for _ in 0..5 {
            frame(&mut p, 30, &none);
        }
        assert!(!p.rewind(10));
    }

    #[test]
    fn test_file_is_of_the_handled_kind() {
        let source = packets();
        assert!(source.len() >= 200, "{}", source.len());
        assert!(source.iter().all(|p| rl_media::celt_gain::handles(p)));
    }

    #[test]
    fn volume_changes_stay_inside_the_packets() {
        let source = packets();
        let none = FilterConfig::default();
        let mut p = playback(source.clone());
        let volume = |i: usize| match i {
            0..30 => 100,
            30..80 => 30,
            80..120 => 6,
            _ => 100,
        };
        let out: Vec<_> = (0..170).map(|i| frame(&mut p, volume(i), &none)).collect();
        assert_eq!(p.reencoded, 0);
        // 30 → 6 dB a frame: 100 → 50 → 30, 30 → 15 → 7.5 → 6, 6 → 12 → 24 → 48 → 96 → 100.
        assert_eq!(p.packet_frames, 50 + 40 + 5);
        // Untouched before, and again once the volume is back at 100.
        assert!(out[..30] == source[..30]);
        assert!(out[125..170] == source[125..170]);
        let expected = |i: usize| match i {
            0..30 => 1.0,
            30 => 0.5,
            31..80 => 0.3,
            80 => 0.15,
            81 => 0.075,
            82..120 => 0.06,
            120 => 0.12,
            121 => 0.24,
            122 => 0.48,
            123 => 0.96,
            _ => 1.0,
        };
        let r = ratios(&out, &source[..170]);
        for (i, r) in r.iter().enumerate().skip(1) {
            // A frame next to a step may sit anywhere between its neighbours' levels.
            let around = [expected(i - 1), expected(i), expected(i + 1)];
            let low = around.iter().copied().fold(f32::MAX, f32::min) * 0.9;
            let high = around.iter().copied().fold(0.0, f32::max) * 1.1;
            assert!(
                r.is_nan() || (*r > low && *r < high),
                "frame {i}: {r} for {around:?}"
            );
        }
    }

    #[test]
    fn stop_fade_goes_down_from_the_current_level() {
        let source = packets();
        let none = FilterConfig::default();
        let mut p = playback(source.clone());
        let mut out: Vec<_> = (0..40).map(|_| frame(&mut p, 30, &none)).collect();
        p.start_fade();
        out.push(frame(&mut p, 30, &none));
        assert_eq!(p.next_output(30, &none), Output::Finished);
        let r = ratios(&out, &source[..41]);
        assert!(close(r[39], 0.3, 0.08), "{}", r[39]);
        // Never louder than before the stop, and going down (0.3 → 0 across the frame).
        assert!(r[40] < 0.25, "{}", r[40]);
        assert_eq!(p.reencoded, 1);
    }

    #[test]
    fn filter_on_and_off_keeps_the_level() {
        let source = packets();
        let none = FilterConfig::default();
        let (rotation, warnings) =
            FilterConfig::parse(&serde_json::json!({"tremolo": {"frequency": 2, "depth": 0.01}}));
        assert!(warnings.is_empty() && rotation.is_active());
        let mut p = playback(source.clone());
        let mut out = Vec::new();
        for i in 0..150 {
            let f = if (50..100).contains(&i) {
                &rotation
            } else {
                &none
            };
            out.push(frame(&mut p, 30, f));
        }
        assert_eq!(p.reencoded, 50);
        assert_eq!(p.packet_frames, 100);
        let r = ratios(&out, &source[..150]);
        for (i, r) in r.iter().enumerate().skip(2) {
            let step = matches!(i, 49..54 | 99..104);
            assert!(
                close(*r, 0.3, if step { 0.4 } else { 0.12 }),
                "frame {i}: {r}"
            );
        }
    }

    #[test]
    fn volume_above_100_moves_to_the_filter_path() {
        let source = packets();
        let none = FilterConfig::default();
        let mut p = playback(source.clone());
        let mut out: Vec<_> = (0..40).map(|_| frame(&mut p, 30, &none)).collect();
        out.extend((40..80).map(|_| frame(&mut p, 130, &none)));
        out.extend((80..120).map(|_| frame(&mut p, 50, &none)));
        assert_eq!(p.packet_frames, 40 + 39);
        let r = ratios(&out, &source[..120]);
        assert!(r[40] < 1.35, "{}", r[40]);
        assert!(
            r[45..80].iter().all(|r| close(*r, 1.3, 0.15)),
            "{:?}",
            &r[45..80]
        );
        assert!(
            r[85..120].iter().all(|r| close(*r, 0.5, 0.08)),
            "{:?}",
            &r[85..120]
        );
    }

    #[test]
    fn loudness_normalization_goes_through_the_packets_too() {
        let source = packets();
        let none = FilterConfig::default();
        // A track turned down by normalization, at volume 100 and then at 150 (0.5 × 1.5).
        let mut p = playback(source.clone()).with_track_gain(0.5);
        let mut out: Vec<_> = (0..60).map(|_| frame(&mut p, 100, &none)).collect();
        out.extend((60..120).map(|_| frame(&mut p, 150, &none)));
        assert_eq!(p.reencoded, 0);
        assert_eq!(p.packet_frames, 120);
        let r = ratios(&out, &source[..120]);
        assert!(
            r[3..60].iter().all(|r| close(*r, 0.5, 0.08)),
            "{:?}",
            &r[..60]
        );
        assert!(
            r[63..120].iter().all(|r| close(*r, 0.75, 0.08)),
            "{:?}",
            &r[60..]
        );
        // One turned up by it goes to the filter path, as the volume above 100 does.
        let mut p = playback(source.clone()).with_track_gain(1.3);
        for _ in 0..20 {
            frame(&mut p, 100, &none);
        }
        assert_eq!(p.packet_frames, 0);
        assert!(p.reencoded > 0);
    }

    #[test]
    fn seek_keeps_the_level() {
        let source = packets();
        let none = FilterConfig::default();
        let mut p = playback(source.clone());
        let mut out: Vec<_> = (0..30).map(|_| frame(&mut p, 30, &none)).collect();
        p.seek(3000);
        out.extend((0..40).map(|_| frame(&mut p, 30, &none)));
        let heard: Vec<_> = source[..30]
            .iter()
            .chain(&source[150..190])
            .cloned()
            .collect();
        let r = ratios(&out, &heard);
        for (i, r) in r.iter().enumerate().skip(2) {
            let after_seek = (30..36).contains(&i);
            assert!(
                close(*r, 0.3, if after_seek { 0.5 } else { 0.08 }),
                "frame {i}: {r}"
            );
        }
        assert_eq!(p.packet_frames, 70);
    }

    #[test]
    fn a_packet_it_cannot_handle_falls_back_to_the_filter_path() {
        let mut source = packets();
        // A SILK packet in the middle of the stream.
        let mut e =
            opus::Encoder::new(16_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        e.set_bitrate(opus::Bitrate::Bits(12_000)).unwrap();
        let silk = e.encode_vec(&[0i16; 320], 400).unwrap();
        assert!(!rl_media::celt_gain::handles(&silk));
        source[60] = silk;
        let none = FilterConfig::default();
        let mut p = playback(source.clone());
        let out: Vec<_> = (0..119).map(|_| frame(&mut p, 30, &none)).collect();
        assert_eq!(p.packet_frames, 60);
        assert!(p.packet.is_none());
        assert_eq!(p.reencoded, 59);
        let r = ratios(&out, &source[..119]);
        assert!(
            r[65..119].iter().all(|r| close(*r, 0.3, 0.12)),
            "{:?}",
            &r[58..70]
        );
    }
}
