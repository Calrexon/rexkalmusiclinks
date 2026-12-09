//! `rl-tools timer` (M4): measures the timing of the sender thread without Discord.
//! A 160-byte packet is sent to a local UDP receiver every 20 ms; every 10 s and at the end the
//! wakeup latency, send duration and send interval histograms are written.

use std::net::UdpSocket;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use rl_sender::{Config, Sender, Stats};
use tracing::info;

pub struct Options {
    pub duration: Duration,
    pub spin: Duration,
    /// The producer sleeps this long once every minute (artificial stall to test the measurement).
    pub fake_stall: Option<Duration>,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            duration: Duration::from_secs(120),
            spin: Duration::from_micros(1500),
            fake_stall: None,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--duration" => a.duration = Duration::from_secs(value()?.parse()?),
                "--spin-us" => a.spin = Duration::from_micros(value()?.parse()?),
                "--fake-stall-ms" => a.fake_stall = Some(Duration::from_millis(value()?.parse()?)),
                d => bail!("unknown option: {d}"),
            }
        }
        Ok(a)
    }
}

pub fn summarize(title: &str, s: &Stats, interval: Duration) {
    info!(
        secs = s.started.elapsed().as_secs(),
        sent = s.sent,
        nulled = s.nulled,
        deficit = s.deficit(interval),
        interval_max_ms = s.interval.max_us as f64 / 1000.0,
        intervals_over_40ms = s.interval.at_or_above(40_000),
        intervals_over_100ms = s.interval.at_or_above(100_000),
        wakeup_max_ms = s.wakeup.max_us as f64 / 1000.0,
        send_max_ms = s.send.max_us as f64 / 1000.0,
        longest_catchup = s.longest_catchup,
        "{title}"
    );
    info!("  wakeup   : {}", s.wakeup.summary());
    info!("  send     : {}", s.send.summary());
    info!("  interval : {}", s.interval.summary());
}

pub fn run(a: Options) -> anyhow::Result<()> {
    let receiver = UdpSocket::bind("127.0.0.1:0")?;
    let addr = receiver.local_addr()?;
    std::thread::spawn(move || {
        let mut b = [0u8; 2048];
        while receiver.recv(&mut b).is_ok() {}
    });
    let config = Config {
        spin: a.spin,
        ..Config::default()
    };
    let sender = Sender::start(Arc::new(UdpSocket::bind("127.0.0.1:0")?), addr, config);
    info!(
        duration_s = a.duration.as_secs(),
        spin_us = a.spin.as_micros(),
        "timer measurement started"
    );

    let start = Instant::now();
    let mut last_summary = Instant::now();
    let mut last_stall = Instant::now();
    let packet = vec![0xAB; 160];
    while start.elapsed() < a.duration {
        // Producer: fill the queue, then sleep briefly (in reality the tokio loop does this).
        while sender.push(packet.clone()).is_ok() {}
        if let Some(t) = a.fake_stall
            && last_stall.elapsed() >= Duration::from_secs(60)
        {
            info!(ms = t.as_millis(), "artificial stall");
            std::thread::sleep(t);
            last_stall = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(5));
        if last_summary.elapsed() >= Duration::from_secs(10) {
            summarize("interim", &sender.stats(), config.interval);
            last_summary = Instant::now();
        }
    }
    summarize("RESULT", &sender.stop(), config.interval);
    Ok(())
}
