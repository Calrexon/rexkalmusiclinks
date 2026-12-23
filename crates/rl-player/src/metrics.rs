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

/// Frames expected in `d` (one per [`FRAME_INTERVAL`]).
fn frames_in(d: Duration) -> u64 {
    (d.as_micros() / FRAME_INTERVAL.as_micros()) as u64
}

/// The minute window of a player's sender (voice connection). A connection that drops and is
/// opened again by us does not start a new window: the dropped sender's frames are carried over
/// and the time with no sender running counts as frames not sent (deficit).
pub(crate) struct Window {
    /// Start of the sender: if it changes (new connection) the window is set up from scratch,
    /// unless the previous sender dropped ([`Window::sender_ended`]).
    pub sender: Instant,
    pub start: Instant,
    pub previous: Option<Stats>,
    /// Frames of senders that dropped during this minute (deficit includes the time between
    /// them and the next sender).
    carried: FrameStats,
    /// Since when no sender runs (a dropped connection being opened again).
    gap_since: Option<Instant>,
}

impl Window {
    pub fn new(sender: Instant, now: Instant) -> Self {
        Window {
            sender,
            start: now,
            previous: None,
            carried: FrameStats::default(),
            gap_since: None,
        }
    }

    /// Whether the sender dropped and no new one has taken over yet.
    pub fn in_gap(&self) -> bool {
        self.gap_since.is_some()
    }

    /// Whether `stats` belong to this window's sender. During a gap a new sender takes over once
    /// it has published its own stats (before that its `started` is not yet the scheduler's): the
    /// gap ends where that sender started.
    pub fn follows(&mut self, stats: &Stats) -> bool {
        if stats.started == self.sender {
            return true;
        }
        let Some(since) = self.gap_since else {
            return false;
        };
        if stats.taken_at <= stats.started {
            return false;
        }
        let gap = stats
            .started
            .saturating_duration_since(since.max(self.start));
        self.carried.deficit += frames_in(gap) as i64;
        self.gap_since = None;
        self.sender = stats.started;
        self.previous = None;
        true
    }

    /// The sender stopped (its connection dropped and is opened again): its frames since the
    /// window's last snapshot are carried over and the gap starts at its last snapshot (frames
    /// sent after that, at most a second's worth, count as not sent).
    pub fn sender_ended(&mut self, last: Option<Stats>) {
        if let Some(s) = last.filter(|s| self.follows(s)) {
            let d = minute_diff(&s, self.previous.as_ref());
            self.carried.sent += d.sent;
            self.carried.nulled += d.nulled;
            self.carried.deficit += d.deficit;
            self.gap_since = Some(s.taken_at);
        } else if self.gap_since.is_none() {
            self.gap_since = Some(self.start.max(self.sender));
        }
        self.previous = None;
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
        self.close(Some(stats), now, has_track, track_changed)
    }

    /// [`Window::minute`] while no sender runs (during a gap).
    pub fn minute_without_sender(
        &mut self,
        now: Instant,
        has_track: bool,
        track_changed: Instant,
    ) -> Option<Option<FrameStats>> {
        self.close(None, now, has_track, track_changed)
    }

    fn close(
        &mut self,
        stats: Option<Stats>,
        now: Instant,
        has_track: bool,
        track_changed: Instant,
    ) -> Option<Option<FrameStats>> {
        if now.duration_since(self.start) < Duration::from_secs(60) {
            return None;
        }
        let mut diff = stats.as_ref().map_or_else(FrameStats::default, |s| {
            minute_diff(s, self.previous.as_ref())
        });
        diff.sent += self.carried.sent;
        diff.nulled += self.carried.nulled;
        diff.deficit += self.carried.deficit;
        // The window slides with the one-second tick (60–61 s); Lavalink counts exactly 60 s →
        // scale to 60 s. An open gap counts up to 60 s as well.
        let elapsed = now.duration_since(self.start).as_secs_f64();
        let r = 60.0 / elapsed;
        if elapsed > 60.0 {
            diff.sent = (diff.sent as f64 * r).round() as u64;
            diff.nulled = (diff.nulled as f64 * r).round() as u64;
        }
        if let Some(since) = self.gap_since {
            let gap = frames_in(now.saturating_duration_since(since.max(self.start)));
            diff.deficit += (gap as f64 * r.min(1.0)).round() as i64;
            self.gap_since = Some(now);
        }
        let usable = has_track && track_changed <= self.start;
        self.previous = stats;
        self.carried = FrameStats::default();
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

    /// A connection drops after 20 s and a new sender runs 3 s later: one minute with both
    /// senders' frames and the 3 s without a sender as deficit (150 frames); the same minute
    /// without the drop gives the plain difference, as before.
    #[test]
    fn a_dropped_sender_carries_over_and_the_gap_is_deficit() {
        let b = Instant::now();
        let s = Duration::from_secs(1);
        let mut w = Window::new(b, b);
        w.sender_ended(Some(stats(b, 20_000, 990, 10)));
        assert!(w.in_gap());
        // Still in the gap a second later: the minute is not over.
        assert_eq!(w.minute_without_sender(b + 21 * s, true, b), None);
        // The new sender has not published yet (`started` is not the scheduler's): no takeover.
        let second = b + 23 * s;
        assert!(!w.follows(&stats(b + 22 * s, 0, 0, 0)));
        assert!(w.follows(&stats(second, 1_000, 50, 0)));
        assert!(!w.in_gap());
        let f = w
            .minute(stats(second, 37_000, 1840, 10), b + 60 * s, true, b)
            .unwrap()
            .unwrap();
        assert_eq!(
            f,
            FrameStats {
                sent: 2830,
                nulled: 20,
                deficit: 150
            }
        );
        // The next minute is the new sender's alone.
        let f = w
            .minute(stats(second, 97_000, 4840, 10), b + 120 * s, true, b)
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
        // No drop: the same numbers as `minute_diff` (the earlier behaviour).
        let mut plain = Window::new(b, b);
        let a = stats(b, 60_000, 2985, 10);
        assert_eq!(
            plain.minute(a.clone(), b + 60 * s, true, b),
            Some(Some(minute_diff(&a, None)))
        );
    }

    /// A gap over the end of a minute: the minute closes on time with the gap so far as deficit
    /// (scaled to 60 s like sent/nulled), the rest goes to the next minute.
    #[test]
    fn a_gap_over_the_minute_end_is_split() {
        let b = Instant::now();
        let s = Duration::from_secs(1);
        let mut w = Window::new(b, b);
        w.sender_ended(Some(stats(b, 50_000, 2500, 0)));
        let f = w
            .minute_without_sender(b + 60 * s, true, b)
            .unwrap()
            .unwrap();
        assert_eq!(
            f,
            FrameStats {
                sent: 2500,
                nulled: 0,
                deficit: 500
            }
        );
        // Reconnected at 62 s; the new sender sends the rest of the minute.
        let second = b + 62 * s;
        assert!(w.follows(&stats(second, 1_000, 50, 0)));
        let f = w
            .minute(stats(second, 59_000, 2950, 0), b + 121 * s, true, b)
            .unwrap()
            .unwrap();
        // 61 s window: 2950 × 60/61 = 2902 sent; 2 s gap = 100 frames.
        assert_eq!(
            f,
            FrameStats {
                sent: 2902,
                nulled: 0,
                deficit: 100
            }
        );
        // A whole minute without a sender (61 s tick): 3000 frames missing, not 3050.
        let mut w = Window::new(b, b);
        w.sender_ended(Some(stats(b, 0, 0, 0)));
        assert_eq!(
            w.minute_without_sender(b + 61 * s, true, b),
            Some(Some(FrameStats {
                sent: 0,
                nulled: 0,
                deficit: 3000
            }))
        );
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
