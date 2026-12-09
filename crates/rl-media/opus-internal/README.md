# libopus internal headers

Header files of libopus 1.6.1 (`include/` and `celt/`), copied unchanged from the source that
opusic-sys 0.7.7 builds. `src/celt_gain.c` (feature `packet-gain`) is compiled against them to
call libopus's internal CELT functions. They must match the linked library: the workspace pins
opusic-sys to that version, and `celt_gain` refuses to start when the library reports another.
When opusic-sys is upgraded, replace these files with the ones of its `opus/` directory and
update `OPUS_VERSION` in `build.rs`.

Licence: `COPYING` (BSD 3-clause).
