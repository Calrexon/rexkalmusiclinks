//! The packet volume experiment against everything a player goes through: random scripts of
//! volume changes, pauses, seeks, stops, track changes, lost keys and filters run on the engine,
//! over packets of every kind a source can hand it.
//!
//! Three runs of each script: with the packet path, without it (today's behaviour), and without
//! it at volume 100 (the frames as the source gave them). A frame that went through the packet
//! path must decode to the third run's frame times its gain, and a decoder must end it in the
//! range coder state it was written with. Everything else must match today's behaviour.

use std::time::Instant;

use rl_dave::frame::SILENCE;
use rl_media::celt_gain;
use rl_media::encode::OpusFramer;
use tokio::sync::mpsc;

use crate::engine::{Engine, Frame, InternalSource, Resolved};
use crate::{EndReason, PlayerEvent};

/// Music-like test signal: two tones a channel, a beat of noise.
fn music(seconds: f64, seed: u32) -> Vec<f32> {
    let n = (seconds * 48_000.0) as usize;
    let mut s = seed | 1;
    let mut pcm = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f64 / 48_000.0;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        let noise = f64::from(s as i32) / f64::from(i32::MAX);
        let beat = (-((t * 2.0).fract()) * 18.0).exp();
        let tau = std::f64::consts::TAU;
        let l = 0.25 * (t * 220.0 * tau).sin() + 0.15 * (t * 1318.5 * tau).sin();
        let r = 0.25 * (t * 277.2 * tau).sin() + 0.1 * (t * 3520.0 * tau).sin();
        pcm.push((l + 0.2 * beat * noise) as f32);
        pcm.push((r + 0.2 * beat * noise) as f32);
    }
    pcm
}

fn webm(name: &str) -> Vec<Vec<u8>> {
    let path = format!(
        "{}/../rl-media/tests/data/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut parser = rl_media::webm::Parser::new();
    parser.feed(&std::fs::read(path).unwrap());
    let mut v = Vec::new();
    while let Some(block) = parser.next_block().unwrap() {
        if parser
            .info()
            .opus_track()
            .is_none_or(|t| block.track == t.number)
        {
            v.push(block.data.to_vec());
        }
    }
    v
}

/// Packets with another encoder setup (what an Ogg Opus file or radio stream can hold).
fn encoded(
    channels: opus::Channels,
    rate: u32,
    application: opus::Application,
    bits: i32,
    frame_ms: usize,
    cbr: bool,
) -> Vec<Vec<u8>> {
    let stereo = music(5.0, 77);
    let step = 48_000 / rate as usize;
    let count = if channels == opus::Channels::Stereo {
        2
    } else {
        1
    };
    let pcm: Vec<f32> = stereo
        .chunks(2 * step)
        .flat_map(|c| (0..count).map(move |k| c[k]))
        .collect();
    let mut e = opus::Encoder::new(rate, channels, application).unwrap();
    e.set_bitrate(opus::Bitrate::Bits(bits)).unwrap();
    e.set_vbr(!cbr).unwrap();
    let samples = rate as usize * frame_ms / 1000 * count;
    pcm.chunks_exact(samples)
        .map(|c| e.encode_vec_float(c, 1500).unwrap())
        .collect()
}

struct Corpus {
    name: &'static str,
    packets: Vec<Vec<u8>>,
    /// Every packet is of the kind the packet path takes.
    handled: bool,
}

fn corpora() -> Vec<Corpus> {
    let mut v = Vec::new();
    let mut add = |name, packets: Vec<Vec<u8>>| {
        let handled = packets.iter().all(|p| celt_gain::handles(p));
        v.push(Corpus {
            name,
            packets,
            handled,
        });
    };
    add("youtube a", webm("webm-back.webm"));
    add("youtube b", webm("webm-front.webm"));
    // What `encode.rs` makes of a non-Opus source (AAC, MP3, Vorbis, FLAC…), with digital
    // silence in the middle and at both ends.
    let mut k = OpusFramer::new().unwrap();
    k.push(&vec![0f32; 48_000]);
    k.push(&music(2.5, 5));
    k.push(&vec![0f32; 96_000]);
    k.push(&music(2.5, 9));
    k.push(&vec![0f32; 48_000]);
    add(
        "our encoder",
        std::iter::from_fn(|| k.next_frame().unwrap()).collect(),
    );
    use opus::Application::{Audio, Voip};
    use opus::Channels::{Mono, Stereo};
    add(
        "low bitrate stereo",
        encoded(Stereo, 48_000, Audio, 48_000, 20, false),
    );
    add(
        "cbr stereo",
        encoded(Stereo, 48_000, Audio, 128_000, 20, true),
    );
    add("mono", encoded(Mono, 48_000, Audio, 96_000, 20, false));
    add(
        "speech 16 kHz",
        encoded(Mono, 16_000, Voip, 16_000, 20, false),
    );
    add(
        "speech stereo 24 kbps",
        encoded(Stereo, 48_000, Voip, 24_000, 20, false),
    );
    // Two 10 ms frames in one packet (code 1).
    let ten = encoded(Stereo, 48_000, Audio, 128_000, 10, true);
    add(
        "two 10 ms frames",
        ten.chunks_exact(2)
            .map(|c| {
                assert_eq!(c[0].len(), c[1].len());
                let mut p = vec![c[0][0] | 1];
                p.extend_from_slice(&c[0][1..]);
                p.extend_from_slice(&c[1][1..]);
                p
            })
            .collect(),
    );
    // One frame with padding (code 3).
    add(
        "padded",
        webm("webm-back.webm")
            .into_iter()
            .map(|c| {
                let mut p = vec![c[0] | 3, 0x41, 4];
                p.extend_from_slice(&c[1..]);
                p.extend_from_slice(&[0; 4]);
                p
            })
            .collect(),
    );
    v
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Command {
    Volume(u16),
    Pause(bool),
    /// Thousandths of the track's length.
    Seek(u64),
    Stop,
    /// The next track, from this position (thousandths of its length).
    Play(u64),
    /// The DAVE key is missing for this many ticks.
    KeyLost(u32),
    Filter(bool),
    /// The `volume` filter alone, in hundredths (100: no filter).
    FilterVolume(u8),
    /// These filters (JSON).
    Filters(&'static str),
    /// The source gives nothing for this many ticks (a stream that stalls).
    Stall(u32),
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `ticks` ticks of random commands. `quiet_only`: volumes up to 100 and no filter but `volume`
/// (everything the packet path takes).
fn script(seed: u64, ticks: usize, quiet_only: bool) -> Vec<(usize, Command)> {
    let mut r = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut v = vec![(
        0,
        Command::Volume(Random(seed | 1).below(4) as u16 * 30 + 5),
    )];
    let mut at = 0;
    let (mut paused, mut filter) = (false, false);
    loop {
        at += 3 + r.below(70) as usize;
        if at >= ticks {
            return v;
        }
        let c = match r.below(if quiet_only { 20 } else { 24 }) {
            0..7 => {
                let quiet = [0, 1, 5, 10, 30, 50, 80, 99, 100, 100];
                let loud = [101, 150, 200];
                let i = r.below(if quiet_only { 10 } else { 13 }) as usize;
                Command::Volume(if i < 10 { quiet[i] } else { loud[i - 10] })
            }
            7 | 8 => {
                paused = !paused;
                Command::Pause(paused)
            }
            9..12 => Command::Seek(r.below(990)),
            12 => Command::Stop,
            13 | 14 => Command::Play(if r.below(3) == 0 { r.below(900) } else { 0 }),
            15 => Command::KeyLost(1 + r.below(40) as u32),
            16 | 17 => Command::Stall(1 + r.below(60) as u32),
            18 | 19 => {
                // Replaces the filters, as every filters command does.
                filter = false;
                Command::FilterVolume([25, 40, 55, 70, 85, 100, 50, 0][r.below(8) as usize])
            }
            _ => {
                filter = !filter;
                Command::Filter(filter)
            }
        };
        v.push((at, c));
        // Sometimes a burst: commands on consecutive ticks.
        if r.below(6) == 0 {
            at += 1;
            v.push((at, Command::Volume([5, 30, 100, 60][r.below(4) as usize])));
        }
    }
}

struct Tick {
    frame: Option<Frame>,
    /// Through the packet path: its gain and the range coder's state it was written with.
    packet: Option<(f32, u32)>,
    position: u64,
    events: Vec<PlayerEvent>,
    /// A command, a change of track or of what is sent happened on this tick.
    event: bool,
    volume: u16,
    /// The `volume` filter's factor.
    filter_volume: f32,
    /// What the listener should hear the source at: the volume times that factor.
    gain: f32,
    track: usize,
}

/// Runs `script` over `tracks` (indices into `corpora`, played in turn; the "bot" plays the next
/// one when a track ends). `level`: every volume command is this instead and no filter is set
/// (the reference run).
fn run(
    corpora: &[Corpus],
    tracks: &[usize],
    script: &[(usize, Command)],
    ticks: usize,
    packet_volume: bool,
    level: Option<u16>,
) -> Vec<Tick> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let now = Instant::now();
    let mut e = Engine::new(tx, now);
    e.packet_volume = packet_volume;
    let mut turn = 0;
    let mut current = tracks[0];
    let play = |e: &mut Engine, turn: &mut usize, current: &mut usize, thousandths: u64| {
        *current = tracks[*turn % tracks.len()];
        *turn += 1;
        let p = corpora[*current].packets.clone();
        let position = p.len() as u64 * 20 * thousandths / 1000;
        let r = e.play(InternalSource::Packets(p.clone()), position, now);
        e.resolved(r.generation, Ok(Resolved::Memory(p)), now);
    };
    play(&mut e, &mut turn, &mut current, 0);
    let mut key_lost = 0;
    let filters = |e: &mut Engine, v: serde_json::Value| {
        e.filters(&if level.is_some() {
            serde_json::json!({})
        } else {
            v
        });
    };
    let mut commands = script.iter().peekable();
    let mut out = Vec::with_capacity(ticks);
    let mut next_track = false;
    for i in 0..ticks {
        let mut event = false;
        if next_track {
            next_track = false;
            event = true;
            play(&mut e, &mut turn, &mut current, 0);
        }
        while let Some((_, c)) = commands.next_if(|(at, _)| *at <= i) {
            event = true;
            match *c {
                Command::Volume(v) => e.volume = level.unwrap_or(v),
                Command::Pause(p) => e.pause(p, now),
                Command::Seek(t) => {
                    e.seek(corpora[current].packets.len() as u64 * 20 * t / 1000, now)
                }
                Command::Stop => e.stop(now),
                Command::Play(t) => play(&mut e, &mut turn, &mut current, t),
                Command::KeyLost(n) => key_lost = n,
                Command::Stall(n) => e.stall(n),
                Command::Filter(on) => filters(
                    &mut e,
                    if on {
                        serde_json::json!({"tremolo": {"frequency": 3, "depth": 0.3}})
                    } else {
                        serde_json::json!({})
                    },
                ),
                Command::FilterVolume(v) => {
                    filters(&mut e, serde_json::json!({"volume": f64::from(v) / 100.0}))
                }
                Command::Filters(v) => filters(&mut e, serde_json::from_str(v).unwrap()),
            }
        }
        let key = key_lost == 0;
        key_lost = key_lost.saturating_sub(1);
        let frame = e.next_frame(key, now);
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        // The bot answers the end of a track (or a stop) with the next one, one tick later.
        if events.iter().any(|e| {
            matches!(
                e,
                PlayerEvent::TrackEnded(EndReason::Finished | EndReason::Stopped)
            )
        }) {
            next_track = true;
        }
        out.push(Tick {
            packet: e.packet_probe().map(|(gain, ranges)| (gain, ranges.1)),
            position: e.position_ms(),
            event: event || !events.is_empty(),
            events,
            frame,
            volume: e.volume,
            filter_volume: e.filter.volume_factor(),
            gain: f32::from(e.volume) / 100.0 * e.filter.volume_factor(),
            track: current,
        });
    }
    out
}

/// What a listener's decoder makes of the frames, one 20 ms block a tick (nothing sent: zeros),
/// and the range coder's final state after each.
fn decode(ticks: &[Tick]) -> (Vec<Vec<f32>>, Vec<u32>) {
    let mut d = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
    let mut pcm = vec![0f32; 5760 * 2];
    let mut ranges = Vec::new();
    let blocks = ticks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let bytes: &[u8] = match &t.frame {
                Some(Frame::Audio(v)) => v,
                Some(Frame::Silence) => &SILENCE,
                None => {
                    ranges.push(0);
                    return vec![0f32; 1920];
                }
            };
            let n = d
                .decode_float(bytes, &mut pcm, false)
                .unwrap_or_else(|e| panic!("tick {i}: {e}"));
            assert_eq!(n, 960, "tick {i}");
            ranges.push(d.get_final_range().unwrap());
            pcm[..1920].to_vec()
        })
        .collect();
    (blocks, ranges)
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

fn kind(t: &Tick) -> u8 {
    match t.frame {
        Some(Frame::Audio(_)) => 2,
        Some(Frame::Silence) => 1,
        None => 0,
    }
}

#[derive(Default, Debug)]
struct Totals {
    ticks: usize,
    audio: usize,
    /// Audio frames the packet path could have taken (handled track, volume under 100).
    eligible: usize,
    in_packet: usize,
    /// Those with the `volume` filter in their gain.
    with_filter_volume: usize,
    /// Steady packet frames compared sample by sample, and those under 15 dB.
    compared: usize,
    poor: usize,
    signal: f64,
    noise: f64,
    worst_db: f64,
    /// Frames in the 10 ticks after an event: how many, and how far their level is from the run
    /// without the packet path (dB): the sum of the differences, the largest, and how many are
    /// more than 6 dB away.
    after_event: usize,
    after_event_sum: f64,
    after_event_worst: f32,
    after_event_far: usize,
    /// Those, by what came before: a volume command in the last 12 frames, or else the last
    /// command (`None`: an event of the player, as a track's end).
    far_after: std::collections::BTreeMap<String, usize>,
    /// Frames on a volume ramp, checked to lie between the levels before and after.
    ramp: usize,
}

/// One script on tracks the packet path takes, at volumes up to 100 and without filters.
fn check_quiet(corpora: &[Corpus], tracks: &[usize], seed: u64, total: &mut Totals) {
    const TICKS: usize = 1500;
    let s = script(seed, TICKS, true);
    let on = run(corpora, tracks, &s, TICKS, true, None);
    let off = run(corpora, tracks, &s, TICKS, false, None);
    let reference = run(corpora, tracks, &s, TICKS, false, Some(100));
    let (pcm_on, ranges) = decode(&on);
    let (pcm_off, _) = decode(&off);
    let (pcm_ref, _) = decode(&reference);
    let mut since_event = 100;
    let mut last_gain = -1.0;
    let mut commands = s.iter().peekable();
    let (mut since_volume, mut last_command) = (100, None);
    if let Ok(w) = std::env::var("RL_DUMP") {
        let mut w = w.split(',').map(|x| x.parse::<usize>().unwrap());
        let (sd, from, to) = (w.next().unwrap(), w.next().unwrap(), w.next().unwrap());
        if sd as u64 == seed {
            eprintln!(
                "{:?}",
                s.iter()
                    .filter(|(t, _)| (from.saturating_sub(60)..to).contains(t))
                    .collect::<Vec<_>>()
            );
            for i in from..to {
                let db = |x: &[f32]| 20.0 * (rms(x) + 1e-6).log10();
                eprintln!(
                    "{i}: kind {} vol {} packet {:?} pos {} on {:.1} off {:.1} ref {:.1} {:?}",
                    kind(&on[i]),
                    on[i].volume,
                    on[i].packet.map(|p| p.0),
                    on[i].position,
                    db(&pcm_on[i]),
                    db(&pcm_off[i]),
                    db(&pcm_ref[i]),
                    on[i].events
                );
            }
        }
    }
    for i in 0..TICKS {
        let (a, b, r) = (&on[i], &off[i], &reference[i]);
        let at = format!("seed {seed} tick {i} ({})", corpora[a.track].name);
        if !a.events.is_empty() {
            last_command = None;
        }
        while let Some((_, c)) = commands.next_if(|(at, _)| *at <= i) {
            if matches!(c, Command::Volume(_) | Command::FilterVolume(_)) {
                since_volume = 0;
            }
            last_command = Some(*c);
        }
        // The same thing is sent on every tick, from the same place, with the same events.
        assert_eq!(kind(a), kind(b), "{at}");
        assert_eq!(kind(a), kind(r), "{at}");
        assert_eq!(a.events, b.events, "{at}");
        assert_eq!(a.position, b.position, "{at}");
        assert_eq!(a.position, r.position, "{at}");
        // Ticks without a frame (a stalled source) change nothing: ramps go on after them.
        since_event = match (a.event, kind(a)) {
            (true, _) => 0,
            (false, 2) => since_event + 1,
            _ => since_event,
        };
        total.ticks += 1;
        let Some(Frame::Audio(bytes)) = &a.frame else {
            last_gain = -1.0;
            continue;
        };
        total.audio += 1;
        since_volume += 1;
        let fading =
            !matches!(&r.frame, Some(Frame::Audio(v)) if corpora[a.track].packets.contains(v));
        if a.gain < 1.0 && !fading {
            total.eligible += 1;
        }
        if (1..=10).contains(&since_event) && !fading {
            let db = |x: &[f32]| 20.0 * (rms(x) + 1e-4).log10();
            let d = (db(&pcm_on[i]) - db(&pcm_off[i])).abs();
            total.after_event += 1;
            total.after_event_sum += f64::from(d);
            total.after_event_worst = total.after_event_worst.max(d);
            total.after_event_far += usize::from(d > 6.0);
            if d > 6.0 {
                // Which of the two is further from the unchanged frame times the gain.
                let want = db(&pcm_ref[i]) + 20.0 * (a.gain + 1e-4).log10();
                let further = if (db(&pcm_on[i]) - want).abs() > (db(&pcm_off[i]) - want).abs() {
                    "packet path further"
                } else {
                    "today further"
                };
                let what = if since_volume <= 12 {
                    "volume".to_owned()
                } else {
                    format!("{last_command:?}")
                        .split('(')
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                if std::env::var("RL_SHOW").is_ok() {
                    eprintln!("{at}: {what}: {further}, wanted {want:.1} dB");
                }
                *total
                    .far_after
                    .entry(format!("{what}: {further}"))
                    .or_default() += 1;
            }
            if d > 6.0 && std::env::var("RL_SHOW").is_ok() {
                eprintln!(
                    "{at}: after an event ({since_event}): on {:.1} off {:.1} ref {:.1} dB, volume {}, packet {:?}",
                    db(&pcm_on[i]),
                    db(&pcm_off[i]),
                    db(&pcm_ref[i]),
                    a.volume,
                    a.packet
                );
            }
        }
        if a.gain < 1.0 && !fading && since_event > 12 {
            // Nothing fell back to re-encoding behind our back.
            assert!(a.packet.is_some(), "{at}: not in the packet path");
        }
        let Some((gain, written)) = a.packet else {
            last_gain = -1.0;
            if a.gain == 1.0 && !fading && since_event > 12 {
                // Back at 100: the source's own bytes.
                assert_eq!(Some(Frame::Audio(bytes.clone())), r.frame, "{at}");
            }
            continue;
        };
        total.in_packet += 1;
        total.with_filter_volume += usize::from(a.filter_volume != 1.0);
        // The decoder read the symbols that were written (0: a silence frame, sent as it was).
        assert!(written == 0 || written == ranges[i], "{at}: range");
        if last_gain >= 0.0 && gain != last_gain {
            // On a ramp: between the level before and the level after.
            let (low, high) = (gain.min(last_gain), gain.max(last_gain));
            let (x, y) = (rms(&pcm_on[i]), rms(&pcm_ref[i]));
            if y > 1e-3 && since_event > 3 {
                total.ramp += 1;
                assert!(
                    x > y * low * 0.8 && x < y * high * 1.25,
                    "{at}: ramp {last_gain} to {gain}: {x} for {y}"
                );
            }
        }
        // Steady: the frame before was at the same gain and nothing happened around it.
        if gain == last_gain && since_event > 3 {
            let (mut sig, mut err) = (0f64, 0f64);
            for (x, y) in pcm_on[i].iter().zip(&pcm_ref[i]) {
                let y = f64::from(*y * gain);
                sig += y * y;
                err += (f64::from(*x) - y).powi(2);
            }
            // Leave out frames with next to nothing in them.
            if sig > 1920.0 * 1e-9 {
                let db = 10.0 * (sig / err.max(1e-30)).log10();
                total.compared += 1;
                total.signal += sig;
                total.noise += err;
                total.worst_db = total.worst_db.min(db);
                if db < 15.0 {
                    total.poor += 1;
                    if std::env::var("RL_SHOW").is_ok() {
                        eprintln!(
                            "{at}: {db:.1} dB, gain {gain}, since event {since_event}, signal {:.1} dBFS, error {:.1} dBFS, {} bytes",
                            10.0 * (sig / 1920.0).log10(),
                            10.0 * (err / 1920.0).log10(),
                            bytes.len()
                        );
                    }
                }
            }
        }
        last_gain = gain;
    }
}

#[test]
fn corpora_are_what_they_claim() {
    for c in corpora() {
        let mut kinds = std::collections::BTreeMap::new();
        for p in &c.packets {
            *kinds.entry((p[0] >> 3, p[0] & 7)).or_insert(0usize) += 1;
        }
        let sizes = c.packets.iter().map(Vec::len);
        eprintln!(
            "{:<22} {:>4} packets, {:>3}–{:>4} bytes, handled {:<5} (config, stereo+code): {kinds:?}",
            c.name,
            c.packets.len(),
            sizes.clone().min().unwrap(),
            sizes.max().unwrap(),
            c.handled
        );
        assert!(c.packets.len() >= 200, "{}", c.name);
    }
}

#[test]
fn quiet_scripts_on_handled_tracks() {
    let corpora = corpora();
    let handled: Vec<usize> = (0..corpora.len()).filter(|i| corpora[*i].handled).collect();
    assert!(handled.len() >= 4, "{handled:?}");
    let mut total = Totals {
        worst_db: f64::MAX,
        ..Totals::default()
    };
    for seed in 1..=60 {
        let mut order = handled.clone();
        order.rotate_left(seed as usize % handled.len());
        check_quiet(&corpora, &order, seed, &mut total);
    }
    let snr = 10.0 * (total.signal / total.noise).log10();
    eprintln!("{total:?} overall SNR {snr:.1} dB");
    assert!(total.compared > 20_000, "{total:?}");
    assert!(total.in_packet >= total.eligible, "{total:?}");
    assert!(total.with_filter_volume > 3000, "{total:?}");
    assert!(snr > 35.0, "{snr}");
    assert!(total.poor * 500 < total.compared, "{total:?}");
    assert!(total.worst_db > 8.0, "{total:?}");
}

#[derive(Default, Debug)]
struct Mixed {
    ticks: usize,
    audio: usize,
    in_packet: usize,
    /// Steady frames (nothing happened for 12 ticks) compared by level with today's path, the
    /// largest difference (dB) and how many are more than 1.5 dB away.
    compared: usize,
    worst_db: f32,
    far: usize,
    /// Ticks where the two runs are not at the same place in the track, and the largest distance.
    shifted: usize,
    worst_shift_ms: u64,
    /// By track: frames through the packet path, and frames at a volume under 100 without a
    /// filter that were not (fallback).
    by_track: std::collections::BTreeMap<&'static str, (usize, usize)>,
}

/// One script with everything in it (filters, volumes above 100, tracks of every kind) against
/// today's behaviour.
fn check_mixed(corpora: &[Corpus], tracks: &[usize], seed: u64, total: &mut Mixed) {
    const TICKS: usize = 1500;
    let s = script(seed, TICKS, false);
    if std::env::var("RL_SCRIPT").is_ok_and(|x| x == seed.to_string()) {
        eprintln!("{s:?}");
    }
    let on = run(corpora, tracks, &s, TICKS, true, None);
    let off = run(corpora, tracks, &s, TICKS, false, None);
    let (pcm_on, ranges) = decode(&on);
    let (pcm_off, _) = decode(&off);
    let mut since_event = 100;
    let mut filter = false;
    let mut commands = s.iter().peekable();
    for i in 0..TICKS {
        while let Some((_, c)) = commands.next_if(|(at, _)| *at <= i) {
            match c {
                Command::Filter(f) => filter = *f,
                Command::FilterVolume(_) => filter = false,
                _ => {}
            }
        }
        let (a, b) = (&on[i], &off[i]);
        let at = format!("seed {seed} tick {i} ({})", corpora[a.track].name);
        // The same events on the same ticks, the same thing sent, from (nearly) the same place:
        // going back from the filter path, frames it still held go out first on both paths, but
        // not always the same number.
        assert_eq!(a.events, b.events, "{at}");
        assert_eq!(kind(a), kind(b), "{at}");
        assert_eq!(a.track, b.track, "{at}");
        let shift = a.position.abs_diff(b.position);
        if shift > 0 {
            total.shifted += 1;
            total.worst_shift_ms = total.worst_shift_ms.max(shift);
        }
        // Ticks without a frame (a stalled source) change nothing: ramps go on after them.
        since_event = match (a.event, kind(a)) {
            (true, _) => 0,
            (false, 2) => since_event + 1,
            _ => since_event,
        };
        total.ticks += 1;
        if kind(a) != 2 {
            continue;
        }
        total.audio += 1;
        let entry = total.by_track.entry(corpora[a.track].name).or_default();
        if let Some((_, written)) = a.packet {
            total.in_packet += 1;
            entry.0 += 1;
            assert!(written == 0 || written == ranges[i], "{at}: range");
            assert!(
                !filter && a.gain <= 1.0,
                "{at}: packet path with a filter or above 100"
            );
        } else if a.gain < 1.0 && !filter && since_event > 12 {
            entry.1 += 1;
            assert!(
                !corpora[a.track].handled,
                "{at}: fell back on a track it handles"
            );
        }
        if since_event > 12 && shift == 0 {
            let db = |x: &[f32]| 20.0 * (rms(x) + 1e-4).log10();
            let d = (db(&pcm_on[i]) - db(&pcm_off[i])).abs();
            total.compared += 1;
            total.worst_db = total.worst_db.max(d);
            if d > 1.5 {
                total.far += 1;
                if std::env::var("RL_SHOW").is_ok() {
                    eprintln!(
                        "{at}: on {:.1} off {:.1} dB, volume {}, filter {filter}, packet {:?}, since {since_event}",
                        db(&pcm_on[i]),
                        db(&pcm_off[i]),
                        a.volume,
                        a.packet.map(|p| p.0)
                    );
                }
            }
        }
    }
}

#[test]
fn mixed_scripts_on_every_kind_of_track() {
    let corpora = corpora();
    let mut total = Mixed::default();
    for seed in 1..=60 {
        let mut order: Vec<usize> = (0..corpora.len()).collect();
        order.rotate_left(seed as usize % corpora.len());
        if seed % 3 == 0 {
            order.reverse();
        }
        check_mixed(&corpora, &order, seed, &mut total);
    }
    eprintln!("{total:#?}");
    assert!(
        total.in_packet > 5000 && total.compared > 20_000,
        "{total:?}"
    );
    // The same place in the track on every tick.
    assert_eq!(total.shifted, 0, "{total:?}");
    // Level differences left: the filter's own phase (it starts when the filter path opens,
    // which is later with the packet path) and onsets, where the re-encoding path lags by its
    // encoder's look-ahead.
    assert!(
        total.far * 50 < total.compared && total.worst_db < 20.0,
        "{total:?}"
    );
    // Tracks of a kind the packet path does not take play on as they do today.
    for name in ["mono", "padded", "speech 16 kHz", "two 10 ms frames"] {
        let (packet, fallback) = total.by_track[name];
        assert!(packet == 0 && fallback > 300, "{name}: {packet} {fallback}");
    }
}

/// A track that starts at a low volume starts at that level (it does not ramp down from 100),
/// also from the middle (a player restored after a restart).
#[test]
fn a_track_starts_at_its_level() {
    let corpora = corpora();
    for (volume, start) in [(5, 0), (10, 0), (30, 0), (10, 500), (1, 0)] {
        let script = [(0, Command::Volume(volume)), (0, Command::Play(start))];
        let on = run(&corpora, &[0], &script, 60, true, None);
        let reference = run(&corpora, &[0], &script, 60, false, Some(100));
        let (pcm, ranges) = decode(&on);
        let (pcm_ref, _) = decode(&reference);
        let gain = f32::from(volume) / 100.0;
        for i in 0..60 {
            let at = format!("volume {volume} from {start}, tick {i}");
            let (g, written) = on[i]
                .packet
                .unwrap_or_else(|| panic!("{at}: not in the packet path"));
            assert!((g - gain).abs() < 1e-6, "{at}: {g}");
            assert_eq!(written, ranges[i], "{at}");
            let (x, y) = (rms(&pcm[i]), rms(&pcm_ref[i]) * gain);
            assert!((x - y).abs() < 0.12 * y + 2e-5, "{at}: {x} for {y}");
        }
    }
}

/// What a bot's fade-in does at the start of every track: the `volume` filter alone, 0.25 to 1
/// in steps. Nothing is re-encoded, and at volume 100 the source's own bytes follow the ramp.
#[test]
fn a_volume_filter_ramp_stays_in_the_packets() {
    let corpora = corpora();
    for volume in [10, 100] {
        let script = [
            (0, Command::Volume(volume)),
            (1, Command::FilterVolume(25)),
            (21, Command::FilterVolume(40)),
            (41, Command::FilterVolume(55)),
            (61, Command::FilterVolume(70)),
            (81, Command::FilterVolume(85)),
            (101, Command::FilterVolume(100)),
        ];
        let on = run(&corpora, &[0], &script, 160, true, None);
        let reference = run(&corpora, &[0], &script, 160, false, Some(100));
        let (pcm, ranges) = decode(&on);
        let (pcm_ref, _) = decode(&reference);
        for i in 0..160 {
            let at = format!("volume {volume}, tick {i}");
            let (a, r) = (&on[i], &reference[i]);
            assert_eq!(kind(a), 2, "{at}");
            assert_eq!(a.position, r.position, "{at}");
            let Some((gain, written)) = a.packet else {
                // Not through the packets: only as the source gave it.
                assert_eq!(a.frame, r.frame, "{at}: re-encoded");
                assert!(volume == 100 && !(1..101).contains(&i), "{at}");
                continue;
            };
            assert_eq!(written, ranges[i], "{at}");
            // Steady again a few frames after each step.
            if i % 20 >= 8 || i >= 110 {
                assert!((gain - a.gain).abs() < 1e-6, "{at}: {gain} for {}", a.gain);
                let (x, y) = (rms(&pcm[i]), rms(&pcm_ref[i]) * gain);
                assert!((x - y).abs() < 0.12 * y + 2e-5, "{at}: {x} for {y}");
            }
        }
        if volume == 100 {
            assert!(on[120..].iter().all(|t| t.packet.is_none()), "{volume}");
        }
    }
}

/// With the `volume` filter on, another filter comes and goes: the level stays where it is
/// across both changes of path (the filter path's chain applies the `volume` filter itself).
#[test]
fn a_volume_filter_keeps_its_level_across_the_filter_path() {
    let corpora = corpora();
    for volume in [100, 60, 150] {
        let script = [
            (0, Command::Volume(volume)),
            (0, Command::FilterVolume(50)),
            (
                40,
                Command::Filters(r#"{"volume": 0.5, "tremolo": {"frequency": 2, "depth": 0.02}}"#),
            ),
            (90, Command::FilterVolume(50)),
        ];
        let on = run(&corpora, &[0], &script, 150, true, None);
        let reference = run(&corpora, &[0], &script, 150, false, Some(100));
        let (pcm, _) = decode(&on);
        let (pcm_ref, _) = decode(&reference);
        let gain = f32::from(volume) / 100.0 * 0.5;
        // Levels over 60 ms: the filter path is a few ms behind the source.
        let level = |v: &[Vec<f32>], i: usize| rms(&v[i - 1..=i + 1].concat());
        let mut worst = 1f32;
        for i in 4..149 {
            let at = format!("volume {volume}, tick {i}");
            assert_eq!(on[i].position, reference[i].position, "{at}");
            // (The way back takes as many ticks as the filter path still holds frames.)
            if !(90..96).contains(&i) {
                assert_eq!(on[i].packet.is_some(), !(40..90).contains(&i), "{at}");
            }
            let (x, y) = (level(&pcm, i), level(&pcm_ref, i) * gain);
            if y > 1e-3 {
                worst = worst.max(x / y).max(y / x);
                assert!(x > y * 0.8 && x < y * 1.25, "{at}: {x} for {y}");
            }
        }
        eprintln!("volume {volume}: worst level ratio {worst:.3}");
    }
}

/// A skip while the `volume` filter is at 0.25: the next track, started from its middle, comes in
/// at that level (the listener's decoder is where the quiet frames left it).
#[test]
fn a_track_after_a_volume_filter_starts_at_its_level() {
    let corpora = corpora();
    let script = [
        (0, Command::Volume(100)),
        (1, Command::FilterVolume(25)),
        (30, Command::Play(500)),
    ];
    let on = run(&corpora, &[0, 1], &script, 70, true, None);
    let reference = run(&corpora, &[0, 1], &script, 70, false, Some(100));
    let (pcm, ranges) = decode(&on);
    let (pcm_ref, _) = decode(&reference);
    // (Two frames of the first track's fade-out go out first.)
    for i in 32..70 {
        let at = format!("tick {i}");
        assert_eq!(kind(&on[i]), 2, "{at}");
        assert_eq!(on[i].track, 1, "{at}");
        let (gain, written) = on[i]
            .packet
            .unwrap_or_else(|| panic!("{at}: not in the packet path"));
        assert!((gain - 0.25).abs() < 1e-6, "{at}: {gain}");
        assert_eq!(written, ranges[i], "{at}");
        let (x, y) = (rms(&pcm[i]), rms(&pcm_ref[i]) * 0.25);
        assert!((x - y).abs() < 0.12 * y + 2e-5, "{at}: {x} for {y}");
    }
}

/// The bot's opening ramp on the `volume` filter, then its 8D and bass boost buttons at full
/// volume, as in the listening trial: what goes out is what goes out without the packet path,
/// channel by channel, and both effects are in it.
#[test]
fn effects_after_a_volume_filter_ramp_are_heard() {
    let corpora = corpora();
    let bass = r#"{"volume": 1.0, "equalizer": [{"band": 0, "gain": 0.25}, {"band": 1, "gain": 0.25},
        {"band": 2, "gain": 0.2}, {"band": 3, "gain": 0.15}, {"band": 4, "gain": 0.1},
        {"band": 5, "gain": 0.05}]}"#;
    let script = [
        (0, Command::Volume(100)),
        (1, Command::FilterVolume(25)),
        (21, Command::FilterVolume(55)),
        (41, Command::FilterVolume(85)),
        (61, Command::FilterVolume(100)),
        (
            150,
            Command::Filters(r#"{"volume": 1.0, "rotation": {"rotationHz": 0.125}}"#),
        ),
        (600, Command::Filters(r#"{"volume": 1.0}"#)),
        (600, Command::Filters(bass)),
    ];
    let on = run(&corpora, &[0], &script, 900, true, None);
    let off = run(&corpora, &[0], &script, 900, false, None);
    let plain = run(&corpora, &[0], &script, 900, false, Some(100));
    let (pcm, _) = decode(&on);
    let (pcm_off, _) = decode(&off);
    let (pcm_plain, _) = decode(&plain);
    let channel =
        |v: &[f32], c: usize| rms(&v.iter().skip(c).step_by(2).copied().collect::<Vec<_>>());
    let (mut worst, mut effect) = (1f32, [1f32; 2]);
    for i in 160..900 {
        let at = format!("tick {i}");
        assert!(on[i].packet.is_none(), "{at}: in the packet path");
        for c in 0..2 {
            let (x, y, z) = (
                channel(&pcm[i], c),
                channel(&pcm_off[i], c),
                channel(&pcm_plain[i], c),
            );
            if y > 1e-3 && !(600..606).contains(&i) {
                worst = worst.max(x / y).max(y / x);
                assert!(x > y * 0.9 && x < y * 1.1, "{at} channel {c}: {x} for {y}");
            }
            if z > 1e-3 {
                let e = &mut effect[usize::from(i >= 606)];
                *e = e.max(x / z).max(z / x);
            }
        }
    }
    eprintln!(
        "worst on/off ratio {worst:.3}, against no filter: 8D {:.2}, bass {:.2}",
        effect[0], effect[1]
    );
    assert!(effect[0] > 1.5 && effect[1] > 1.2, "{effect:?}");
}
