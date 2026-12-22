//! ejs's test corpus (yt-dlp/ejs `src/yt/solver/test/tests.ts`, commit cd4e87f; The Unlicense):
//! specific player versions and the expected `n`/`sig` outputs.
//!
//! The player files are not in the repository: `records/player-scripts/<id>-<variant>` (not in git).
//! To download (PowerShell, at the repository root):
//! ```text
//! foreach ($k in 'edc3ba07','316b61b4','74edf1a3','901741ab','e7573094','a8a2a618','3661b2b3') {
//!   foreach ($t in @{main='player_ias.vflset/en_US/base.js'; tcc='player_ias_tcc.vflset/en_US/base.js';
//!     tce='player_ias_tce.vflset/en_US/base.js'; es6='player_es6.vflset/en_US/base.js';
//!     tv='tv-player-ias.vflset/tv-player-ias.js'; tv_es6='tv-player-es6.vflset/tv-player-es6.js';
//!     phone='player-plasma-ias-phone-en_US.vflset/base.js'; es6_tcc='player_es6_tcc.vflset/en_US/base.js';
//!     es6_tce='player_es6_tce.vflset/en_US/base.js'}.GetEnumerator()) {
//!     curl.exe -sSf -o "records/player-scripts/$k-$($t.Key)" "https://www.youtube.com/s/player/$k/$($t.Value)" } }
//! ```
//! (`rl_signature::Player::new(id, variant).url()` builds the same URL.) If a file is missing that
//! case is skipped with a note; CI passes without the files too.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rl_signature::engine::Engine;
use rl_signature::{Config, Kind, Limits, Player, PlayerVariant, Solver};

struct Case {
    player: &'static str,
    sts: u64,
    n: &'static [(&'static str, &'static str)],
    sig: &'static [(&'static str, &'static str)],
}

const SIG_INPUT: &str = "NJAJEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyyPRt=BM8-XO5tm5hlMCSVpAiEAv7eP3CURqZNSPow8BXXAoazVoXgeMP7gH9BdylHCwgw=gwzz";

/// ejs's newer sig input: the bytes 0x00..0x6A.
const BYTES_INPUT: &str = "\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0A\x0B\x0C\x0D\x0E\x0F\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1A\x1B\x1C\x1D\x1E\x1F\x20\x21\x22\x23\x24\x25\x26\x27\x28\x29\x2A\x2B\x2C\x2D\x2E\x2F\x30\x31\x32\x33\x34\x35\x36\x37\x38\x39\x3A\x3B\x3C\x3D\x3E\x3F\x40\x41\x42\x43\x44\x45\x46\x47\x48\x49\x4A\x4B\x4C\x4D\x4E\x4F\x50\x51\x52\x53\x54\x55\x56\x57\x58\x59\x5A\x5B\x5C\x5D\x5E\x5F\x60\x61\x62\x63\x64\x65\x66\x67\x68\x69\x6A";

const CORPUS: &[Case] = &[
    Case {
        player: "edc3ba07",
        sts: 20518,
        n: &[("BQoJvGBkC2nj1ZZLK-", "-m-se9fQVnvEofLx")],
        sig: &[(
            SIG_INPUT,
            "zwg=wgwCHlydB9zg7PMegXoVzaoAXXB8woPSNZqRUC3Pe7vAEiApVSCMlh5mt5OX-8MB=tRPyyEdAM9MPM-kPfjgTxEK0IAhIgRwE0jiz",
        )],
    },
    Case {
        player: "316b61b4",
        sts: 20521,
        n: &[("IlLiA21ny7gqA2m4p37", "GchRcsUC_WmnhOUVGV")],
        sig: &[(
            SIG_INPUT,
            "tJAJEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyyPRN=BM8-XO5tm5hlMCSVpAiEAv7eP3CURqZNSPow8BXXAoazVoXgeMP7gH9BdylHCwgw=gwz",
        )],
    },
    Case {
        player: "74edf1a3",
        sts: 20522,
        n: &[
            ("IlLiA21ny7gqA2m4p37", "9nRTxrbM1f0yHg"),
            ("eabGFpsUKuWHXGh6FR4", "izmYqDEY6kl7Sg"),
            ("eabGF/ps%UK=uWHXGh6FR4", "LACmqlhaBpiPlgE-a"),
        ],
        sig: &[
            (
                SIG_INPUT,
                "NJAJEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyyPRt=BM8-XO5tm5hzMCSVpAiEAv7eP3CURqZNSPow8BXXAoazVoXgeMP7gH9BdylHCwgw=gwzl",
            ),
            (
                "\x00\x01\x02%\x03\x04\x05\x06\x07\x08\x09\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x20\x21\x22\x23\x24\x25\x26\x27\x28\x29\x30\x31\x32\x33\x34\x35\x36\x37\x38\x39\x40\x41\x42\x43\x44\x45\x46\x47\x48\x49",
                "\x00\x01\x02%\x03\x04\x05\x06\x07\x08\x09\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x20\x21\x22\x23\x24\x25\x26\x27\x28\x29\x30\x31\x32\x33\x34\x35\x36\x37\x38\x39\x40\x41\x42\x49\x44\x45\x46\x47\x48\x43",
            ),
        ],
    },
    Case {
        player: "901741ab",
        sts: 20523,
        n: &[("BQoJvGBkC2nj1ZZLK-", "UMPovvBZRh-sjb")],
        sig: &[(
            SIG_INPUT,
            "wgwCHlydB9Hg7PMegXoVzaoAXXB8woPSNZqRUC3Pe7vAEiApVSCMlhwmt5ON-8MB=5RPyyzdAM9MPM-kPfjgTxEK0IAhIgRwE0jiEJA",
        )],
    },
    Case {
        player: "e7573094",
        sts: 20524,
        n: &[("IlLiA21ny7gqA2m4p37", "3KuQ3235dojTSjo4")],
        sig: &[(
            SIG_INPUT,
            "yEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyNPRt=BM8-XO5tm5hlMCSVNAiEAvpeP3CURqZJSPow8BXXAoazVoXgeMP7gH9BdylHCwgw=g",
        )],
    },
    // ejs commit 5af8de3 (05.12.2026), regular variants. Its top-level code instantiates a class
    // whose prototype an inheritance helper call sets up (see `preprocess::prototype_helpers`).
    Case {
        player: "a8a2a618",
        sts: 20789,
        n: &[("rYKKd90cGmViBQaX", "xDNSyvZQDCkp")],
        sig: &[(
            BYTES_INPUT,
            "\x67\x66\x65\x64\x63\x62\x61\x60\x5F\x5E\x5D\x5C\x5B\x5A\x59\x58\x57\x56\x55\x54\x53\x52\x51\x50\x4F\x4E\x4D\x4C\x4B\x4A\x49\x48\x47\x46\x45\x44\x43\x42\x41\x40\x3F\x3E\x3D\x3C\x3B\x3A\x39\x38\x37\x36\x35\x34\x33\x32\x31\x30\x2F\x2E\x2D\x2C\x2B\x2A\x29\x28\x27\x26\x25\x24\x23\x22\x21\x20\x1F\x1E\x1D\x1C\x1B\x1A\x19\x18\x17\x16\x15\x14\x13\x12\x11\x10\x0F\x00\x0D\x0C\x0B\x0A\x09\x08\x07\x06\x05\x04\x03\x02\x01\x0E",
        )],
    },
    // ejs commit 5af8de3 (05.12.2026), regular variants. Its top-level code instantiates a class
    // whose prototype an inheritance helper call sets up (see `preprocess::prototype_helpers`).
    Case {
        player: "3661b2b3",
        sts: 20790,
        n: &[("rYKKd90cGmViBQaX", "tgcTVQWa8TJ")],
        sig: &[(
            BYTES_INPUT,
            "\x69\x68\x67\x66\x65\x64\x63\x62\x61\x60\x5F\x5E\x5D\x5C\x5B\x5A\x59\x58\x57\x56\x55\x54\x53\x52\x51\x50\x4F\x4E\x4D\x4C\x4B\x4A\x49\x48\x47\x46\x45\x44\x43\x42\x41\x40\x3F\x3E\x3D\x02\x3B\x3A\x39\x38\x37\x36\x35\x34\x33\x32\x31\x30\x2F\x2E\x2D\x2C\x2B\x2A\x29\x28\x27\x26\x25\x24\x23\x22\x21\x20\x1F\x1E\x1D\x1C\x1B\x1A\x19\x18\x17\x16\x15\x14\x13\x12\x11\x10\x0F\x0E\x0D\x0C\x0B\x0A\x09\x08\x07\x06\x05",
        )],
    },
];

/// ejs `players` order.
const VARIANTS: [&str; 9] = [
    "main", "tcc", "tce", "es6", "tv", "tv_es6", "phone", "es6_tcc", "es6_tce",
];

fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../records/player-scripts")
}

/// yt-cipher's own sts rule: first match of `/(signatureTimestamp|sts):(\d+)/`.
fn sts_yt_cipher(script: &str) -> Option<u64> {
    let b = script.as_bytes();
    (0..b.len()).find_map(|i| {
        ["signatureTimestamp:", "sts:"].iter().find_map(|needle| {
            let rest = script.get(i..)?.strip_prefix(needle)?;
            let end = rest
                .bytes()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            (end > 0).then(|| rest[..end].parse().ok()).flatten()
        })
    })
}

#[test]
fn ejs_corpus() {
    let jobs: Vec<(&Case, &str)> = CORPUS
        .iter()
        .flat_map(|d| VARIANTS.iter().map(move |t| (d, *t)))
        .collect();
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    // The oxc parser and the QuickJS compiler recurse deeply: the test's 2 MB stack is not enough.
    std::thread::scope(|k| {
        for _ in 0..threads {
            std::thread::Builder::new()
                .stack_size(64 * 1024 * 1024)
                .spawn_scoped(k, || {
                    while let Some((d, variant)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let r = one_case(d, variant);
                        results.lock().unwrap().push(((d.player, *variant), r));
                    }
                })
                .unwrap();
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|((o, t), _)| {
        (
            CORPUS.iter().position(|d| d.player == *o),
            VARIANTS.iter().position(|x| x == t),
        )
    });
    let (mut passed, mut skipped, mut failed) = (0, 0, Vec::new());
    for (_, r) in results {
        match r {
            None => skipped += 1,
            Some((line, errors)) => {
                eprintln!("{line}");
                if errors.is_empty() {
                    passed += 1;
                }
                failed.extend(errors);
            }
        }
    }
    eprintln!(
        "ejs corpus: {passed} player/variant fully passed, {skipped} skipped, {} failed steps",
        failed.len()
    );
    assert!(failed.is_empty(), "{failed:#?}");
}

/// One player/variant: (summary line, errors); `None` if the file is missing.
fn one_case(d: &Case, variant: &str) -> Option<(String, Vec<String>)> {
    let path = folder().join(format!("{}-{variant}", d.player));
    let Ok(script) = std::fs::read_to_string(&path) else {
        eprintln!("SKIPPED (no file): {}", path.display());
        return None;
    };
    let name = format!("{}-{variant}", d.player);
    assert_eq!(
        Player::new(d.player, PlayerVariant::from_name(variant).unwrap()).key(),
        name
    );
    let sts = rl_signature::find_sts(&script);
    assert_eq!(sts, Some(d.sts), "{name} sts");
    assert_eq!(sts_yt_cipher(&script), sts, "{name} sts (yt-cipher rule)");

    let t = Instant::now();
    let o = rl_signature::preprocess::preprocess(&script)
        .unwrap_or_else(|h| panic!("{name}: preprocessing: {h}"));
    let preprocess_time = t.elapsed();
    let t = Instant::now();
    let mut m =
        Engine::build(&o.code, &Limits::default()).unwrap_or_else(|h| panic!("{name}: setup: {h}"));
    let setup = t.elapsed();
    let memory = m.memory();
    let (mut good, mut total, mut errors) = (0, 0, Vec::new());
    let t = Instant::now();
    for (kind_name, steps, kind) in [("n", d.n, Kind::N), ("sig", d.sig, Kind::Sig)] {
        for (input, expected) in steps {
            total += 1;
            match m.solve(kind, input) {
                Ok(s) if s == *expected => good += 1,
                result => errors.push(format!(
                    "{name} {kind_name}({input:?}): {result:?} ≠ {expected:?}"
                )),
            }
        }
    }
    let call = t.elapsed() / total.max(1);
    let line = format!(
        "{name:<17} {good}/{total}  candidates {}  preprocessing {} ms  setup {} ms  call {} µs  memory {} MB",
        o.candidates.len(),
        preprocess_time.as_millis(),
        setup.as_millis(),
        call.as_micros(),
        memory / (1024 * 1024)
    );
    Some((line, errors))
}

/// Through the pool (threads, async + blocking call), with a single player.
#[test]
fn with_pool() {
    let path = folder().join("74edf1a3-main");
    let Ok(script) = std::fs::read_to_string(&path) else {
        eprintln!("SKIPPED (no file): {}", path.display());
        return;
    };
    let c = Solver::new(Config {
        workers: 2,
        ..Config::default()
    });
    let info = c.prepare("74edf1a3-main", &script).unwrap();
    assert_eq!(info.sts, Some(20522));
    assert_eq!(c.sts("74edf1a3-main"), Some(20522));
    assert!(c.solve_blocking("missing", Kind::N, "x").is_err());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    runtime.block_on(async {
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let c = c.clone();
                tokio::spawn(async move { c.n("74edf1a3-main", "IlLiA21ny7gqA2m4p37").await })
            })
            .collect();
        for g in tasks {
            assert_eq!(g.await.unwrap().unwrap(), "9nRTxrbM1f0yHg");
        }
        assert_eq!(
            c.sig("74edf1a3-main", SIG_INPUT).await.unwrap(),
            "NJAJEij0EwRgIhAI0KExTgjfPk-MPM9MAdzyyPRt=BM8-XO5tm5hzMCSVpAiEAv7eP3CURqZNSPow8BXXAoazVoXgeMP7gH9BdylHCwgw=gwzl"
        );
    });
    let t = Instant::now();
    for _ in 0..100 {
        c.solve_blocking("74edf1a3-main", Kind::N, "eabGFpsUKuWHXGh6FR4")
            .unwrap();
    }
    eprintln!(
        "pool: warm n call average {} µs (including channel)",
        (t.elapsed() / 100).as_micros()
    );
}
