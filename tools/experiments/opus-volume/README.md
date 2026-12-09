# Opus volume change inside the packet (experiment)

`xcode.c` changes the volume of CELT-only Opus packets without decoding to PCM: it reads the
packet's symbols with libopus's internal functions, shifts the band energies and writes the packet
again. `bench.c` is today's path (decode, scale, encode) for profiling. Both are measurement
tools, not part of RezaletLink; results are in `docs/yuk-denemesi.md`.

They link against libopus's internals (BSD licence), so they build inside a libopus source tree:

```sh
# packets: RL_DUMP=x.pkts cargo run --release -p rl-media --example opus_toc -- x.webm
cmake -S opus -B build -DCMAKE_BUILD_TYPE=RelWithDebInfo && cmake --build build -j
DEFS=$(grep '^C_DEFINES' build/CMakeFiles/opus.dir/flags.make | cut -d= -f2-)
gcc -O2 -w $DEFS -Ibuild -Iopus/include -Iopus/celt -Iopus xcode.c build/libopus.a -lm -o xcode
./xcode x.pkts 0.3
```

## link-test

Checks the product route: the same glue (`glue.c`, `xcode.c` without its `main`) compiled by a
Cargo build script and linked against the static libopus that the `opus` crate (opusic-sys)
already builds, called from Rust. Works on Windows x64 with MSVC (6 Dec 2026).

```sh
# OPUS_SRC: the libopus source of the same opusic-sys version (for the internal headers)
OPUS_SRC=~/.cargo/registry/src/<index>/opusic-sys-0.7.7/opus cargo run --release -- x.pkts 0.3
```

Use a short `CARGO_TARGET_DIR` on Windows: CMake fails on long paths.
