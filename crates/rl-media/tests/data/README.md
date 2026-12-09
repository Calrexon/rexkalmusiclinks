# rl-media test files

- `one-second.opus` — M3 Ogg Opus sample.
- `webm-*.webm` — M5 WebM parser tests; produced with ffmpeg 8.0.1 (6 s, 48 kHz stereo,
  a sine whose pitch changes every second, libopus 48 kbps, 20 ms frames, `-cluster_time_limit 2000`):
  - `webm-back.webm`: default (Cues at the end of the file, pointed to by SeekHead)
  - `webm-front.webm`: `-cues_to_front 1` (Cues at the start, like the YouTube DASH layout)
  - `webm-unsized.webm`: written to a pipe with `-f webm -` (Segment/Cluster size unknown, no Cues)
  - `webm-video.webm`: VP8 video + Opus audio (track selection)

  Source: `-f lavfi -i "aevalsrc=0.3*sin(2*PI*(330+110*floor(t))*t)|0.3*sin(2*PI*(331+110*floor(t))*t):s=48000:d=6"`.
  ffprobe counts 301 Opus packets in each.
- `mp3-*.mp3` — MP3 decoder tests; produced with ffmpeg 8.0.1 + libmp3lame (each starts with
  LAME's Info frame):
  - `mp3-sine.mp3`: 3 s, 44.1 kHz stereo, 128 kbps; 440 Hz left, 660 Hz right, amplitude 0.3
    (`aevalsrc=0.3*sin(2*PI*440*t)|0.3*sin(2*PI*660*t):s=44100:d=3`, `-b:a 128k`)
  - `mp3-transients.mp3`: 3 s, 128 kbps joint stereo; steady tones, decaying clicks every 250 ms
    and noise (short blocks and M/S), `-joint_stereo 1`
  - `mp3-mono32k.mp3`: 2 s, 32 kHz mono, 64 kbps, 523 Hz
  Checked against ffmpeg's own decoder with `examples/mp3_compare.rs`: 116–124 dB SNR on these,
  libshine output and VBR 48 kHz; 120.6 dB on a real 160 s Bandcamp track.
- `hls/` — HLS fMP4 AAC fixture (SoundCloud's layout); the ffmpeg command is in `src/fmp4.rs`.
- `live/` — MPEG-TS HLS fixture for the TS demuxer and the live source: 6 s of 160×90 H.264
  (`testsrc`, 40 kbps) + 48 kHz stereo AAC 48 kbps (440 Hz left, 660 Hz right, amplitude 0.3),
  `-f hls -hls_time 2 -hls_segment_type mpegts`.
- `wav-sine.wav` — 1 s, 44.1 kHz stereo 16-bit PCM 440 Hz with a LIST chunk before the samples
  (`sine=frequency=440:duration=1:sample_rate=44100`, `-ac 2 -c:a pcm_s16le -metadata title=test`).
- `flac-*.flac` — FLAC decoder tests (ffmpeg 8.0.1 encoder); the decoder must match ffmpeg's own
  decoding bit for bit (hashes in `src/flac/tests.rs`):
  - `flac-s16-stereo.flac`: 0.5 s, sine + pink noise, right channel differs (stereo modes),
    `-sample_fmt s16 -compression_level 5`
  - `flac-s24-mono.flac`: 0.5 s, 48 kHz white noise, `-sample_fmt s32 -bits_per_raw_sample 24
    -compression_level 8`
  - `flac-s16-fixed.flac`: 0.3 s, 22.05 kHz 1 kHz sine, `-compression_level 0` (fixed predictors)
  - `flac-s16-long.flac`: 2 s, 200 Hz, `-compression_level 12 -lpc_type cholesky`
- `aac-sine.aac` — 2 s, 44.1 kHz stereo AAC 64 kbps in ADTS (330 Hz); the HLS packed-audio test
  splits it into two ID3-tagged segments.
- `vorbis-*.ogg` — Vorbis decoder tests (ffmpeg 8.0.1 + libvorbis):
  - `vorbis-stereo.ogg`: 2 s, 44.1 kHz, a stepped sine with noise on the left, `-q:a 4`
  - `vorbis-mono-clicks.ogg`: 1.5 s, 44.1 kHz, 4 ms clicks every 250 ms over a quiet tone,
    `-q:a 2` (short and long blocks)
  Checked against ffmpeg's decoding with `examples/vorbis_compare.rs`: 136.6 and 137.8 dB SNR;
  also 135.8 dB at `-q:a 10`, 138.5 dB at `-q:a -1` and 137.7 dB on 5.1 (one tone per channel,
  in WAV order after `wav_order`). ffmpeg's own experimental Vorbis encoder: 78 dB against
  libvorbis' decoding (ffmpeg's decoder disagrees with libvorbis on those files; ours agrees).
