# Fuzz targets

libFuzzer targets for the parsers that read untrusted input: media from YouTube and DAVE/MLS
messages from Discord's voice gateway. Separate Cargo workspace; needs nightly Rust and
`cargo-fuzz` (Linux or macOS).

| Target | Input |
|---|---|
| `webm` | WebM parser fed in chunks (first byte picks the chunk size), Opus head, packet durations |
| `mp4_aac` | MP4 `moov` search and parsing, sample splitting, AAC decoding of the first 64 samples |
| `aac` | AAC-LC / HE-AAC decoder on raw frames: `[asc_len][asc][len u16 LE][frame]...`; asserts finite PCM |
| `ogg` | Ogg Opus reader |
| `mls` | MLS / DAVE structures (first byte picks the type); decoded values must re-encode to decodable bytes |
| `dave_session` | DAVE session state machine fed server opcodes 25/27/29/30 |

```bash
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz
python3 fuzz/make_seeds.py [song.mp4 ...]   # starting corpus from the test data (+ AAC frames via ffmpeg)
cd fuzz
cargo +nightly fuzz run -O webm -- -max_total_time=900 -max_len=131072
```

A crash leaves its input in `fuzz/artifacts/<target>/`; replay it with
`cargo +nightly fuzz run <target> <file>`, fix, and turn it into a regular unit test.
