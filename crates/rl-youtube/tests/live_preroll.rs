//! The pre-roll gate of endless internet radio (`LIVE_PREROLL`): a local station that sends its
//! stream in real time (optionally a few seconds at once on connect, optionally pausing), and a
//! consumer that takes one frame every 20 ms like the player does (topping up a 300 ms send
//! queue). Real time throughout: the source reads real sockets, so tokio's paused clock would
//! fire the downloader's timeouts.
mod common;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Behaviour, server};
use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{
    Container, LIVE_PREROLL, LIVE_PREROLL_MAX_WAIT, NetworkSource, SourceEvent, StreamUrl,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const AAC: &[u8] = include_bytes!("../../rl-media/tests/data/aac-sine.aac");
const MP3: &[u8] = include_bytes!("../../rl-media/tests/data/mp3-sine.mp3");

/// The ADTS fixture cut into frames, each with its duration in µs.
fn adts_units() -> Vec<(Vec<u8>, u64)> {
    const RATES: [u64; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let mut v = Vec::new();
    let mut i = 0;
    while i + 7 <= AAC.len() {
        assert!(
            AAC[i] == 0xFF && AAC[i + 1] & 0xF0 == 0xF0,
            "ADTS sync at {i}"
        );
        let len = (usize::from(AAC[i + 3] & 3) << 11)
            | (usize::from(AAC[i + 4]) << 3)
            | (usize::from(AAC[i + 5]) >> 5);
        let rate = RATES[usize::from((AAC[i + 2] >> 2) & 0xF)];
        let blocks = u64::from(AAC[i + 6] & 3) + 1;
        v.push((AAC[i..i + len].to_vec(), blocks * 1024 * 1_000_000 / rate));
        i += len;
    }
    v
}

/// The MP3 fixture cut into frames (MPEG-1 Layer III), each with its duration in µs; its ID3v2
/// tag and its first frame (LAME's Info frame, which a radio does not send) are left out.
fn mp3_units() -> Vec<(Vec<u8>, u64)> {
    const KBPS: [u64; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const RATES: [u64; 3] = [44100, 48000, 32000];
    let mut i = 0;
    if MP3.starts_with(b"ID3") {
        let size = MP3[6..10]
            .iter()
            .fold(0usize, |a, &b| (a << 7) | usize::from(b & 0x7F));
        i = 10 + size;
    }
    let mut v = Vec::new();
    while i + 4 <= MP3.len() && MP3[i] == 0xFF && MP3[i + 1] & 0xFE == 0xFA {
        let kbps = KBPS[usize::from(MP3[i + 2] >> 4)];
        let rate = RATES[usize::from((MP3[i + 2] >> 2) & 3)];
        let len = (144 * kbps * 1000 / rate) as usize + usize::from((MP3[i + 2] >> 1) & 1);
        if i + len > MP3.len() {
            break;
        }
        v.push((MP3[i..i + len].to_vec(), 1152 * 1_000_000 / rate));
        i += len;
    }
    assert!(v.len() > 50, "{} MP3 frames", v.len());
    v.remove(0);
    v
}

/// A silence in the station's sending, on its first connection.
#[derive(Clone, Copy)]
struct Pause {
    /// Since the connection was accepted.
    at_ms: u64,
    ms: u64,
    /// After it, what was held back is sent at once (a delivery stall); otherwise it is lost
    /// and the stream goes on from the live edge (a dropout).
    catch_up: bool,
}

#[derive(Clone)]
struct Station {
    /// Seconds of the past sent at once on connect (many Icecast servers do).
    burst_ms: u64,
    /// Station clock against real time (0.5 = half speed).
    speed: f64,
    pauses: Vec<Pause>,
}

/// An endless ADTS station looping the fixture; station time starts 60 s in, so a burst has
/// history to send.
async fn station(st: Station) -> String {
    station_of(st, adts_units(), "audio/aac").await
}

/// An endless station looping `units` (frames with their durations in µs).
async fn station_of(st: Station, units: Vec<(Vec<u8>, u64)>, content_type: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/radio", listener.local_addr().unwrap());
    let units = Arc::new(units);
    let head = Arc::new(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\nicy-name: test\r\n\r\n"
    ));
    let cycle: u64 = units.iter().map(|u| u.1).sum();
    let origin = Instant::now();
    let clock = move |at: Instant| {
        60_000_000 + (at.duration_since(origin).as_micros() as f64 * st.speed) as u64
    };
    tokio::spawn(async move {
        let mut first = true;
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let pauses = if first { st.pauses.clone() } else { Vec::new() };
            first = false;
            let units = units.clone();
            let head = head.clone();
            let burst_ms = st.burst_ms;
            tokio::spawn(async move {
                let mut buf = Vec::new();
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut c = [0u8; 2048];
                    match s.read(&mut c).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&c[..n]),
                    }
                }
                if s.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let n = units.len() as u64;
                let start_of = |k: u64| -> u64 {
                    k / n * cycle + units[..(k % n) as usize].iter().map(|u| u.1).sum::<u64>()
                };
                let accepted = Instant::now();
                let want = clock(accepted).saturating_sub(burst_ms * 1000);
                let mut k = want / cycle * n;
                while start_of(k) < want {
                    k += 1;
                }
                let mut pauses: VecDeque<Pause> = pauses.into();
                let mut tick = tokio::time::interval(Duration::from_millis(5));
                loop {
                    tick.tick().await;
                    if let Some(p) = pauses.front().copied()
                        && accepted.elapsed() >= Duration::from_millis(p.at_ms)
                    {
                        pauses.pop_front();
                        let lag = clock(Instant::now()).saturating_sub(start_of(k));
                        tokio::time::sleep(Duration::from_millis(p.ms)).await;
                        if !p.catch_up {
                            let edge = clock(Instant::now()).saturating_sub(lag);
                            while start_of(k) < edge {
                                k += 1;
                            }
                        }
                        continue;
                    }
                    let now = clock(Instant::now());
                    let mut out = Vec::new();
                    while start_of(k) <= now {
                        out.extend_from_slice(&units[(k % n) as usize].0);
                        k += 1;
                    }
                    if !out.is_empty() && s.write_all(&out).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

/// What a consumer saw, in ms since the source was opened.
#[derive(Debug, Default)]
struct Run {
    /// Tick at which the first frame came.
    first_ms: Option<u64>,
    /// The media time (`time_ms`) of the first frame.
    first_time: Option<u64>,
    /// Ticks after the first frame at which nothing could be sent.
    empty: Vec<u64>,
    /// Ticks at which the gate held the stream back.
    waiting: Vec<u64>,
    frames: usize,
    finished_ms: Option<u64>,
    /// `ready()` at each tick, with its time.
    ready: Vec<(u64, usize)>,
}

/// Frames the player keeps queued ahead of sending (300 ms).
const SEND_QUEUE: usize = 15;

/// Pulls one frame every 20 ms for `run_ms` (or until the source ends), keeping a send queue
/// topped up as the player does.
async fn consume(mut src: NetworkSource, run_ms: u64) -> Run {
    let t0 = Instant::now();
    let mut r = Run::default();
    let mut queue = 0usize;
    let mut slot = 0u64;
    loop {
        slot += 1;
        tokio::time::sleep_until((t0 + Duration::from_millis(20 * slot)).into()).await;
        let at = t0.elapsed().as_millis() as u64;
        if src.preroll_waiting() {
            r.waiting.push(at);
        }
        r.ready.push((at, src.ready()));
        while queue < SEND_QUEUE && r.finished_ms.is_none() {
            match src.try_event() {
                Some(SourceEvent::Frame { time_ms, .. }) => {
                    r.first_ms.get_or_insert(at);
                    r.first_time.get_or_insert(time_ms);
                    r.frames += 1;
                    queue += 1;
                }
                Some(SourceEvent::Info(_)) => {}
                Some(SourceEvent::Finished) => r.finished_ms = Some(at),
                Some(SourceEvent::Error(e)) => panic!("source error: {e}"),
                None => break,
            }
        }
        if queue > 0 {
            queue -= 1;
        } else if r.first_ms.is_some() && r.finished_ms.is_none() {
            r.empty.push(at);
        }
        if at >= run_ms || (r.finished_ms.is_some() && queue == 0) {
            return r;
        }
    }
}

fn live() -> Downloader {
    Downloader::new(Config::default()).unwrap().live()
}

fn open(url: &str, container: Container, d: Downloader) -> NetworkSource {
    open_at(url, container, d, 0)
}

/// Opened at `target_ms`, as a restored player (or a seek) opens it.
fn open_at(url: &str, container: Container, d: Downloader, target_ms: u64) -> NetworkSource {
    NetworkSource::open(
        d,
        StreamUrl::fixed(url.parse().unwrap()),
        container,
        target_ms,
        None,
        None,
    )
}

/// a) No burst: a 1.5 s delivery stall 10 s in (what was held back then comes at once) is
/// covered by the pre-roll; nothing is missing once playback started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delivery_stall_is_covered() {
    let url = station(Station {
        burst_ms: 0,
        speed: 1.0,
        pauses: vec![Pause {
            at_ms: 10_000,
            ms: 1_500,
            catch_up: true,
        }],
    })
    .await;
    let src = open(&url, Container::Adts, live());
    assert!(src.has_preroll());
    let r = consume(src, 15_000).await;
    eprintln!(
        "stall: first frame {:?} ms, frames {}, empty ticks {} {:?}",
        r.first_ms,
        r.frames,
        r.empty.len(),
        r.empty.first()
    );
    assert!(r.first_ms.is_some());
    assert!(r.empty.is_empty(), "missing frames at {:?}", r.empty);
}

/// b) No burst: the first frame comes once 3 s are gathered (plus a batch or two), and never
/// after the 5 s limit, even from a station at half speed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_frame_after_preroll_or_limit() {
    for (speed, low, high) in [(1.0, 2_700, 3_700), (0.5, 4_900, 5_300)] {
        let url = station(Station {
            burst_ms: 0,
            speed,
            pauses: Vec::new(),
        })
        .await;
        let r = consume(open(&url, Container::Adts, live()), high + 200).await;
        let first = r.first_ms.expect("a frame");
        eprintln!("speed {speed}: first frame at {first} ms");
        assert!((low..=high).contains(&first), "speed {speed}: {first} ms");
        assert!(r.waiting.iter().all(|&t| t <= first));
        assert!(first <= LIVE_PREROLL_MAX_WAIT.as_millis() as u64 + 300);
        // While held back nothing reads as ready.
        assert!(
            r.ready
                .iter()
                .filter(|(t, _)| *t < first)
                .all(|(_, n)| *n == 0)
        );
    }
}

/// c) A station that sends 4 s at once on connect fills the pre-roll at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn burst_opens_at_once() {
    // What this guards: the gate opens because the queue is full, not on the clock. Without a
    // burst the pre-roll fills in real time (LIVE_PREROLL × 20 ms = 3 s; test b sees 2.7 s at
    // the earliest) or the 5 s limit opens it. With the burst the only cost is decoding and
    // re-encoding 150 frames, which is CPU-bound: about 250 ms alone in a debug build, up to
    // ~600 ms with the rest of this file running in parallel. So the bound is half the
    // real-time pre-roll (well clear of both the decode cost and test b's floor), and the queue
    // depth right after opening shows, without any clock, that it opened full.
    const BOUND_MS: u64 = LIVE_PREROLL as u64 * 20 / 2;
    let url = station(Station {
        burst_ms: 4_000,
        speed: 1.0,
        pauses: Vec::new(),
    })
    .await;
    let r = consume(open(&url, Container::Adts, live()), BOUND_MS + 500).await;
    let first = r.first_ms.expect("a frame");
    // `ready()` on the tick after opening: what was queued minus the send queue taken from it
    // (one slot may go to the `Info` event), plus what came since.
    let after = r
        .ready
        .iter()
        .find(|(t, _)| *t > first)
        .map(|(_, n)| *n)
        .expect("a tick after the first frame");
    eprintln!("burst: first frame at {first} ms, {after} frames ready on the next tick");
    assert!(first <= BOUND_MS, "{first} ms");
    assert!(after >= LIVE_PREROLL - SEND_QUEUE - 1, "{after} ready");
    assert!(r.waiting.iter().all(|&t| t <= first), "{:?}", r.waiting);
    assert!(r.empty.is_empty(), "{:?}", r.empty);
}

/// d) A short file sent without a length (it looks like a radio) ends before the pre-roll is
/// full: it plays whole and at once, without waiting for the time limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_file_without_length_does_not_wait() {
    // A third of the MP3 fixture, and the whole ADTS one.
    for (data, container) in [
        (&MP3[..MP3.len() / 3], Container::Mp3),
        (AAC, Container::Adts),
    ] {
        let s = server(
            data.to_vec(),
            Behaviour {
                no_length: true,
                ..Default::default()
            },
        )
        .await;
        let src = open(&s.url, container, live());
        assert!(src.has_preroll());
        let r = consume(src, 4_000).await;
        eprintln!(
            "{container:?}: {} frames, first at {:?} ms, finished at {:?} ms",
            r.frames, r.first_ms, r.finished_ms
        );
        assert!(r.frames > 10 && r.frames < LIVE_PREROLL, "{}", r.frames);
        assert!(r.first_ms.expect("a frame") <= 500, "{:?}", r.first_ms);
        assert!(r.finished_ms.is_some(), "it must end");
        assert!(r.empty.is_empty(), "{:?}", r.empty);
    }
}

/// e) A dropout long enough to drain everything (4 s, the audio lost): the gate closes when
/// the queue runs dry and opens again only when the pre-roll is gathered again; a 1.5 s stall
/// after that is covered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropout_rebuilds_the_preroll() {
    let url = station(Station {
        burst_ms: 0,
        speed: 1.0,
        pauses: vec![
            Pause {
                at_ms: 6_000,
                ms: 4_000,
                catch_up: false,
            },
            Pause {
                at_ms: 15_000,
                ms: 1_500,
                catch_up: true,
            },
        ],
    })
    .await;
    let r = consume(open(&url, Container::Adts, live()), 18_000).await;
    let first = r.first_ms.expect("a frame");
    let gap_from = *r.empty.first().expect("the dropout drains the queue");
    let gap_to = *r.empty.last().unwrap();
    let rearmed: Vec<u64> = r.waiting.iter().copied().filter(|&t| t > first).collect();
    eprintln!(
        "dropout: first {first} ms, empty {gap_from}..{gap_to} ms ({} ticks), gate closed again {:?}..{:?} ms",
        r.empty.len(),
        rearmed.first(),
        rearmed.last()
    );
    // The station is silent 6..10 s after connecting; the queue (3 s + the send queue) runs dry
    // about 9.3 s in, so the gate closes then.
    let closed = *rearmed.first().expect("the gate closes again");
    assert!((8_500..=10_000).contains(&closed), "{closed}");
    // Audio comes back from 10 s: the pre-roll is full about 13 s in (the limit would be ~14 s).
    assert!((12_700..=13_800).contains(&gap_to), "{gap_to}");
    // It opens on the tick that hands out audio again (ticks are 15–30 ms apart on Windows).
    assert!(*rearmed.last().unwrap() <= gap_to + 60);
    // No hole anywhere else: one gap, and the stall at 15 s is covered.
    assert!(
        r.empty.windows(2).all(|w| w[1] - w[0] <= 60),
        "{:?}",
        r.empty
    );
}

/// f) Files with a length and YouTube's WebM have no gate: the first frame comes as soon as
/// it is made, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_have_no_gate() {
    let s = server(MP3.to_vec(), Behaviour::default()).await;
    let plain = Downloader::new(Config::default()).unwrap();
    let src = NetworkSource::open(
        plain.clone(),
        StreamUrl::fixed(s.url.parse().unwrap()),
        Container::Mp3,
        0,
        None,
        Some(MP3.len() as u64),
    );
    assert!(!src.has_preroll());
    let r = consume(src, 1_000).await;
    let first = r.first_ms.expect("a frame");
    eprintln!("file: first frame at {first} ms");
    assert!(first <= 300, "{first}");
    // Not live, or not a radio container: no gate even on a live downloader.
    for (d, c) in [
        (plain.clone(), Container::Adts),
        (live(), Container::Webm),
        (live(), Container::Mp4),
        (live(), Container::Live),
        (live(), Container::Hls),
        (live(), Container::Wav),
        (live(), Container::Flac),
    ] {
        assert!(!open(&s.url, c, d).has_preroll(), "{c:?}");
    }
    assert!(open(&s.url, Container::Vorbis, live()).has_preroll());
    assert!(open(&s.url, Container::Ogg, live()).has_preroll());
}

const OPUS: &[u8] = include_bytes!("../../rl-media/tests/data/one-second.opus");
const VORBIS: &[u8] = include_bytes!("../../rl-media/tests/data/vorbis-stereo.ogg");

/// A restored player's saved position (and a seek target) on an internet radio.
const RESTORED_AT: u64 = 600_000;

/// g) An endless AAC radio opened at a saved position (a player restored after a restart, or a
/// seek) plays what it receives at once, its timeline continuing from that position. Decoding
/// from the stream's start and dropping up to the target would mean ten minutes of silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_adts_at_a_position_starts_at_once() {
    let url = station(Station {
        burst_ms: 0,
        speed: 1.0,
        pauses: Vec::new(),
    })
    .await;
    let r = consume(open_at(&url, Container::Adts, live(), RESTORED_AT), 6_000).await;
    eprintln!(
        "ADTS radio at {RESTORED_AT} ms: first frame at {:?} ms, time {:?}, {} frames",
        r.first_ms, r.first_time, r.frames
    );
    let first = r.first_ms.expect("a frame within 6 s");
    assert!(
        first <= LIVE_PREROLL_MAX_WAIT.as_millis() as u64 + 500,
        "{first} ms"
    );
    assert_eq!(r.first_time, Some(RESTORED_AT));
    assert!(r.frames > 50, "{}", r.frames);
    assert!(r.empty.is_empty(), "{:?}", r.empty);
}

/// h) The same for an endless MP3 radio (no Info frame, as stations send it): it starts at
/// once at the saved position.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_mp3_at_a_position_starts_at_once() {
    let url = station_of(
        Station {
            burst_ms: 0,
            speed: 1.0,
            pauses: Vec::new(),
        },
        mp3_units(),
        "audio/mpeg",
    )
    .await;
    let r = consume(open_at(&url, Container::Mp3, live(), RESTORED_AT), 6_000).await;
    eprintln!(
        "MP3 radio at {RESTORED_AT} ms: first frame at {:?} ms, time {:?}, {} frames",
        r.first_ms, r.first_time, r.frames
    );
    let first = r.first_ms.expect("a frame within 6 s");
    assert!(
        first <= LIVE_PREROLL_MAX_WAIT.as_millis() as u64 + 500,
        "{first} ms"
    );
    assert_eq!(r.first_time, Some(RESTORED_AT));
    assert!(r.frames > 50, "{}", r.frames);
    assert!(r.empty.is_empty(), "{:?}", r.empty);
}

/// i) Every radio container read as a live stream (here a short file sent without a length,
/// which is read the same way) opened at a saved position plays from its first byte, timed from
/// that position: nothing is dropped. The MP3 one begins with LAME's Info frame, whose length
/// would otherwise place the target past the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_streams_at_a_position_drop_nothing() {
    let mut wrong = Vec::new();
    for (data, container, min_frames) in [
        (AAC, Container::Adts, 90),
        (MP3, Container::Mp3, 130),
        (OPUS, Container::Ogg, 45),
        (VORBIS, Container::Vorbis, 90),
    ] {
        let s = server(
            data.to_vec(),
            Behaviour {
                no_length: true,
                ..Default::default()
            },
        )
        .await;
        let r = consume(open_at(&s.url, container, live(), RESTORED_AT), 5_000).await;
        eprintln!(
            "{container:?} at {RESTORED_AT} ms: first frame at {:?} ms, time {:?}, {} frames, finished {:?}",
            r.first_ms, r.first_time, r.frames, r.finished_ms
        );
        if r.first_time != Some(RESTORED_AT) || r.frames < min_frames || r.finished_ms.is_none() {
            wrong.push(format!(
                "{container:?}: first time {:?}, {} frames, finished {:?}",
                r.first_time, r.frames, r.finished_ms
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// j) A finite ADTS file (with its length, read as a file) still seeks by decoding from its
/// start and dropping what is before the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adts_file_seek_drops_up_to_the_target() {
    let s = server(AAC.to_vec(), Behaviour::default()).await;
    let plain = Downloader::new(Config::default()).unwrap();
    let at = |target_ms| {
        NetworkSource::open(
            plain.clone(),
            StreamUrl::fixed(s.url.parse().unwrap()),
            Container::Adts,
            target_ms,
            None,
            Some(AAC.len() as u64),
        )
    };
    let whole = consume(at(0), 4_000).await;
    let from = consume(at(1_000), 4_000).await;
    eprintln!(
        "ADTS file: {} frames from 0, {} from 1000 ms (first time {:?})",
        whole.frames, from.frames, from.first_time
    );
    assert_eq!(whole.first_time, Some(0));
    assert_eq!(from.first_time, Some(1_000));
    assert!(
        (whole.frames - from.frames).abs_diff(50) <= 3,
        "{} - {}",
        whole.frames,
        from.frames
    );
}

/// k) A seek on an MP3 radio gives back the header of the first opening (here with LAME's Info
/// frame, whose length would place the target past the end): the stream still plays from what
/// comes, timed from the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seek_on_a_live_mp3_with_its_header() {
    let s = server(
        MP3.to_vec(),
        Behaviour {
            no_length: true,
            ..Default::default()
        },
    )
    .await;
    let mut first = open(&s.url, Container::Mp3, live());
    let t0 = Instant::now();
    let info = loop {
        match first.try_event() {
            Some(SourceEvent::Info(i)) => break *i,
            Some(other) => panic!("before the header: {other:?}"),
            None => {
                assert!(t0.elapsed() < Duration::from_secs(6), "no header");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    drop(first);
    let src = NetworkSource::open(
        live(),
        StreamUrl::fixed(s.url.parse().unwrap()),
        Container::Mp3,
        RESTORED_AT,
        Some(info),
        None,
    );
    let r = consume(src, 5_000).await;
    eprintln!(
        "MP3 seek with its header: first time {:?}, {} frames, finished {:?}",
        r.first_time, r.frames, r.finished_ms
    );
    assert_eq!(r.first_time, Some(RESTORED_AT));
    assert!(r.frames >= 130, "{}", r.frames);
}
