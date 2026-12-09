// Compiles the glue against libopus's internal headers; the functions themselves come from the
// static library the `opus` crate (opusic-sys) already builds and links.
fn main() {
    let src = std::env::var("OPUS_SRC").expect("OPUS_SRC: libopus source tree");
    let mut b = cc::Build::new();
    b.file("glue.c")
        .include(format!("{src}/include"))
        .include(format!("{src}/celt"))
        .include(&src)
        .define("OPUS_BUILD", None)
        .define("HAVE_LRINT", None)
        .define("HAVE_LRINTF", None)
        .define("DISABLE_DEBUG_FLOAT", None)
        .define("OPUS_HAVE_RTCD", None)
        .define("OPUS_X86_MAY_HAVE_SSE", None)
        .define("OPUS_X86_MAY_HAVE_SSE2", None)
        .define("OPUS_X86_MAY_HAVE_SSE4_1", None)
        .define("OPUS_X86_MAY_HAVE_AVX2", None)
        .define("OPUS_X86_PRESUME_SSE", None)
        .define("OPUS_X86_PRESUME_SSE2", None)
        .warnings(false);
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        b.define("USE_ALLOCA", None);
    } else {
        b.define("VAR_ARRAYS", None);
    }
    b.compile("rlxcode");
    println!("cargo:rerun-if-changed=glue.c");
}
