//! With the `packet-gain` feature: compiles `src/celt_gain.c` against the internal headers of
//! libopus in `opus-internal/`. The functions it calls come from the static libopus that
//! opusic-sys (behind the `opus` crate) builds and links; the headers must be of that version.

fn main() {
    #[cfg(feature = "packet-gain")]
    packet_gain();
}

/// libopus version of the headers in `opus-internal/` (opusic-sys 0.7.7).
#[cfg(feature = "packet-gain")]
const OPUS_VERSION: &str = "1.6.1";

#[cfg(feature = "packet-gain")]
fn packet_gain() {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let mut b = cc::Build::new();
    b.file("src/celt_gain.c")
        .include("opus-internal/include")
        .include("opus-internal/celt")
        .include("opus-internal")
        .define("OPUS_BUILD", None)
        .define("RL_OPUS_VERSION", format!("\"{OPUS_VERSION}\"").as_str())
        .warnings(false);
    // The temporary-allocation mode libopus's headers insist on (the glue itself allocates none).
    if env("CARGO_CFG_TARGET_ENV") == "msvc" {
        b.define("USE_ALLOCA", None);
    } else {
        b.define("VAR_ARRAYS", None);
    }
    // On x86 opusic-sys builds libopus with run-time CPU detection: the glue asks the library
    // which code paths this CPU has (`opus_select_arch`). Elsewhere the plain paths are used.
    if matches!(env("CARGO_CFG_TARGET_ARCH").as_str(), "x86" | "x86_64") {
        for d in [
            "OPUS_HAVE_RTCD",
            "OPUS_X86_MAY_HAVE_SSE",
            "OPUS_X86_MAY_HAVE_SSE2",
            "OPUS_X86_MAY_HAVE_SSE4_1",
            "OPUS_X86_MAY_HAVE_AVX2",
        ] {
            b.define(d, None);
        }
    }
    b.compile("rl_celt_gain");
    println!("cargo:rerun-if-changed=src/celt_gain.c");
    println!("cargo:rerun-if-changed=opus-internal");
}
