//! Send metrics: per-minute `sent/nulled/deficit` (Lavalink `frameStats` meaning) and a detailed
//! snapshot for test tools.

use std::time::{Duration, Instant};

use rl_sender::{Histogram, Stats};

use crate::FrameStats;

/// Send interval (frame duration).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(20);

/// Difference between two sender snapshots (since the sender started if there is no `previous`).
/// Same calculation as the M4 minute report of `rl-tools connect`.
pub fn minute_diff(stats: &Stats, previous: Option<&Stats>) -> FrameStats {
    let (sent, nulled) = match previous {
        Some(p) => (
            stats.sent.saturating_sub(p.sent),
            stats.nulled.saturating_sub(p.nulled),
        ),
        None => (stats.sent, stats.nulled),
    };
    let now = stats.deficit(FRAME_INTERVAL);
    let deficit = now - previous.map_or(0, |p| p.deficit(FRAME_INTERVAL).min(now));
    FrameStats {
        sent,
        nulled,
        deficit,
    }
}

/// The minute window of one sender (one voice connection).
pub(crate) struct Window {
    /// Start of the sender: if it changes (new connection) the window is set up from scratch.
    pub sender: Instant,
    pub start: Instant,
    pub previous: Option<Stats>,
}

impl Window {
    pub fn new(sender: Instant, now: Instant) -> Self {
        Window {
            sender,
            start: now,
            previous: None,
        }
    }

    /// If the minute is complete, returns the difference and slides the window. `track_changed`:
    /// when the track was last loaded/ended; like Lavalink, the stats are used only if a track
    /// was loaded for the whole minute (`has_track`), otherwise `Some(None)`.
    pub fn minute(
        &mut self,
        stats: Stats,
        now: Instant,
        has_track: bool,
        track_changed: Instant,
    ) -> Option<Option<FrameStats>> {
        if now.duration_since(self.start) < Duration::from_secs(60) {
            return None;
        }
        let mut diff = minute_diff(&stats, self.previous.as_ref());
        // The window slides with the one-second tick (60–61 s); Lavalink counts exactly 60 s →
        // scale to 60 s.
        let elapsed = now.duration_since(self.start).as_secs_f64();
        if elapsed > 60.0 {
            let r = 60.0 / elapsed;
            diff.sent = (diff.sent as f64 * r).round() as u64;
            diff.nulled = (diff.nulled as f64 * r).round() as u64;
        }
        let usable = has_track && track_changed <= self.start;
        self.previous = Some(stats);
        self.start = now;
        Some(usable.then_some(diff))
    }
}

/// Detailed metrics for test tools (e.g. `rl-tools connect`); refreshed every second.
#[derive(Debug, Clone)]
pub struct Metrics {
    /// Total stats of the current sender (starts from zero when the connection is renewed).
    pub send_stats: Stats,
    /// Audio / silence frames sent on this connection.
    pub audio_frames: u64,
    pub silence_frames: u64,
    /// Time between two ticks of the producer (tokio).
    pub production_interval: Histogram,
    pub ssrc: u32,
    /// Frames in the network source's read-ahead.
    pub read_ahead: Option<usize>,
    /// (Output) frames re-encoded for volume / filters on the playing track.
    pub reencoded: u64,
    /// Frames of the playing track whose volume was changed inside the Opus packet (experimental).
    pub packet_frames: u64,
    /// DAVE (end-to-end encryption): `None` the channel does not use it, `Some(false)` set up
    /// but no frame key yet, `Some(true)` audio goes out encrypted.
    pub dave: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(start: Instant, ms: u64, sent: u64, nulled: u64) -> Stats {
        Stats {
            started: start,
            taken_at: start + Duration::from_millis(ms),
            sent,
            nulled,
            ticks: sent + nulled,
            wakeup: Histogram::new(rl_sender::LATENCY_BOUNDS),
            send: Histogram::new(rl_sender::LATENCY_BOUNDS),
            interval: Histogram::new(rl_sender::INTERVAL_BOUNDS),
            longest_catchup: 0,
            reschedules: 0,
            send_errors: 0,
        }
    }

    #[test]
    fn minute_diff_calculation() {
        let b = Instant::now();
        // First minute: 3000 expected, 2990 sent, 5 empty → 5 missing.
        let a = stats(b, 60_000, 2990, 5);
        assert_eq!(
            minute_diff(&a, None),
            FrameStats {
                sent: 2990,
                nulled: 5,
                deficit: 5
            }
        );
        // Second minute: total deficit dropped to 0; the per-minute deficit does not go negative
        // (M4 calculation).
        let c = stats(b, 120_000, 5990, 10);
        assert_eq!(
            minute_diff(&c, Some(&a)),
            FrameStats {
                sent: 3000,
                nulled: 5,
                deficit: 0
            }
        );
        // Third minute: 4 more frames missing.
        let d = stats(b, 180_000, 8986, 10);
        assert_eq!(minute_diff(&d, Some(&c)).deficit, 4);
    }

    /// Exactly the bot's `frameLossMonitor.ts` calculation (`FRAME_LOSS_WARN_PERCENT`, default 2):
    /// `(frame loss warning, send deficit warning)`. The deficit warning also requires the same
    /// tracks to play uninterrupted between two measurements; that condition is assumed met here.
    fn bot_warns(f: &FrameStats, threshold_percent: f64) -> (bool, bool) {
        let (sent, nulled, deficit) = (f.sent as f64, f.nulled as f64, f.deficit as f64);
        let expected = sent + nulled + deficit.max(0.0);
        let deficit_ratio = if expected > 0.0 {
            deficit / expected * 100.0
        } else {
            0.0
        };
        let deficit_warn = f.deficit > 1 && deficit_ratio >= threshold_percent;
        let total = sent + nulled;
        let loss = f.nulled > 0 && total > 0.0 && nulled / total * 100.0 >= threshold_percent;
        (loss, deficit_warn)
    }

    /// In one minute 80 frames of silence (the source was late) and 70 frames never sent (server
    /// delay): `frameStats` must give numbers that trigger both bot warnings; a clean minute must
    /// trigger neither.
    #[test]
    fn lossy_minute_gives_numbers_the_bot_warns_about() {
        let b = Instant::now();
        let min = Duration::from_secs(60);
        let mut w = Window::new(b, b);
        // 60 s = 3000 expected frames: 2850 audio + 80 silence, 70 frames missing.
        let f = w
            .minute(stats(b, 60_000, 2850, 80), b + min, true, b)
            .unwrap()
            .unwrap();
        assert_eq!(
            f,
            FrameStats {
                sent: 2850,
                nulled: 80,
                deficit: 70
            }
        );
        // Bot: loss 2.73% (80/2930), deficit 2.33% (70/3000) → both ≥ 2%.
        assert_eq!(bot_warns(&f, 2.0), (true, true));
        assert_eq!(bot_warns(&f, 3.0), (false, false));
        // Next minute clean: 3000 frames on time, no silence, the deficit did not close but did
        // not grow either.
        let f = w
            .minute(stats(b, 120_000, 5850, 80), b + 2 * min, true, b)
            .unwrap()
            .unwrap();
        assert_eq!(
            f,
            FrameStats {
                sent: 3000,
                nulled: 0,
                deficit: 0
            }
        );
        assert_eq!(bot_warns(&f, 2.0), (false, false));
        // A deficit wandering by ±1 (normal) does not warn.
        let f = FrameStats {
            sent: 2999,
            nulled: 0,
            deficit: 1,
        };
        assert_eq!(bot_warns(&f, 0.0), (false, false));
    }

    #[test]
    fn window_only_on_full_minute_and_while_track_loaded() {
        let b = Instant::now();
        let mut w = Window::new(b, b);
        let min = Duration::from_secs(60);
        assert_eq!(
            w.minute(stats(b, 30_000, 1500, 0), b + min / 2, true, b),
            None
        );
        // Minute complete, track loaded from the start.
        let s = w.minute(stats(b, 60_000, 3000, 0), b + min, true, b);
        assert_eq!(s.unwrap().unwrap().sent, 3000);
        // The track changed in the second minute → not used.
        let s = w.minute(
            stats(b, 120_000, 6000, 0),
            b + 2 * min,
            true,
            b + min * 3 / 2,
        );
        assert_eq!(s, Some(None));
        // Third minute no track.
        let s = w.minute(
            stats(b, 180_000, 9000, 0),
            b + 3 * min,
            false,
            b + min * 3 / 2,
        );
        assert_eq!(s, Some(None));
    }
}
