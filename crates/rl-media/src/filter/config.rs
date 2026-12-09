//! Parsing of the Lavalink v4 `filters` object. Every PATCH replaces the whole filter state
//! (Lavalink semantics): a filter that is not given is off.
//!
//! All Lavalink v4 filters are implemented, plus NodeLink's effects (see [`super::ambience`] and
//! "Effects beyond Lavalink" below). Of `pluginFilters`, the `lavalink-filter-plugin` object
//! (`echo`, `reverb`) is understood; other plugin filters are ignored with a warning. Value rules
//! (following Lavalink/lavadsp):
//! - `volume` 0…5 (lavadsp rejects values outside; we clamp), 1 = unchanged.
//! - `equalizer[].gain` is clamped to −0.25…1 (Lavaplayer `setGain`; Lavalink skips this limit,
//!   a deliberate difference), 1 if not given (the default in the Lavalink protocol); bands
//!   outside 0–14 are skipped.
//! - `timescale` fields default to 1; if one is ≤ 0 or not a number the whole `timescale` is
//!   ignored (lavadsp throws `IllegalArgumentException`). Extreme values are clamped to 0.1…10.
//! - `rotation.rotationHz` defaults to 0.
//! - A filter is on when Lavalink would build it: `karaoke` whenever it is given; `tremolo` and
//!   `vibrato` when `depth` ≠ 0; `distortion` and `channelMix` when a value differs from its
//!   default; `lowPass` when `smoothing` > 1. Missing fields take Lavalink's defaults.
//! - Values lavadsp rejects (it throws) make us ignore that filter with a warning: `tremolo`
//!   `frequency` ≤ 0 or `depth` outside 0…1; `vibrato` `frequency` outside 0…14 or `depth` outside
//!   0…1. Numbers that are not finite are rejected the same way.
//!
//! Effects beyond Lavalink, with NodeLink's names, units and defaults (values are clamped into
//! range with a warning; a filter whose values switch it off is off):
//! - `echo` {delay ms 0…5000, feedback 0…0.95, mix 0…1}: on when delay > 0 and mix > 0.
//! - `reverb` {roomSize 0…1 (0.5), damping 0…1 (0.5), width 0…1 (1), mix 0…1 (0.5)}; `wetLevel` /
//!   `dryLevel` (0…1), when given, replace `mix` / `1 − mix`. On when the wet level > 0.
//! - `chorus` {rate Hz 0…20, depth 0…1, delay ms 1…45 (25), mix 0…1 (0.5), feedback 0…0.95} and
//!   `flanger` {rate, depth, feedback, mix (0.5)}: on when rate, depth and mix are > 0.
//! - `phaser` {rate Hz 0…20, depth 0…1 (1), feedback 0…0.9, mix 0…1 (0.5), stages 2…12 (4),
//!   minFrequency (100), maxFrequency (2500) Hz}: on when rate, depth and mix are > 0.
//! - `compressor` {threshold dB (−24), ratio ≥ 1 (4), attack (0.01), release (0.1) in seconds as
//!   in NodeLink (a value above 1 is taken as milliseconds), gain or makeupGain dB (0)}: on
//!   whenever given.
//! - `highPass` (also `highpass`) {smoothing > 1}: `x − lowPass(x)` with that smoothing.
//! - `pluginFilters["lavalink-filter-plugin"]` (lavalink-client's toggles): `echo` {delay s (1),
//!   decay 0…0.95 (0.5)} = `echo` at mix 0.5; `reverb` {delays s, gains} = `reverb` with the room
//!   size set by the average gain (Freeverb's comb feedback is 0.7…0.98), mix 0.33; the delays
//!   only switch it on. The top-level filter wins when both are given.

use serde_json::Value;

use super::equalizer::BAND_COUNT;

/// `timescale`: all 1 = off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimescaleConfig {
    pub speed: f64,
    pub pitch: f64,
    pub rate: f64,
}

impl Default for TimescaleConfig {
    fn default() -> Self {
        TimescaleConfig {
            speed: 1.0,
            pitch: 1.0,
            rate: 1.0,
        }
    }
}

impl TimescaleConfig {
    pub fn is_active(&self) -> bool {
        self.speed != 1.0 || self.pitch != 1.0 || self.rate != 1.0
    }

    /// Stretch factor that keeps the pitch (SoundTouch `tempo` = speed / pitch).
    pub fn tempo(&self) -> f64 {
        self.speed / self.pitch
    }

    /// Sample rate transposition (SoundTouch `rate` = pitch × rate).
    pub fn transpose(&self) -> f64 {
        self.pitch * self.rate
    }
}

/// `karaoke` (lavadsp defaults: level 1, monoLevel 1, filterBand 220, filterWidth 100).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KaraokeConfig {
    pub level: f32,
    pub mono_level: f32,
    pub filter_band: f32,
    pub filter_width: f32,
}

/// `distortion` (defaults: offsets 0, scales 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DistortionConfig {
    pub sin_offset: f32,
    pub sin_scale: f32,
    pub cos_offset: f32,
    pub cos_scale: f32,
    pub tan_offset: f32,
    pub tan_scale: f32,
    pub offset: f32,
    pub scale: f32,
}

/// `channelMix` (default: unchanged, 1 0 0 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelMixConfig {
    pub left_to_left: f32,
    pub left_to_right: f32,
    pub right_to_left: f32,
    pub right_to_right: f32,
}

/// `tremolo` / `vibrato`: frequency (Hz) and depth (0…1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wave {
    pub frequency: f32,
    pub depth: f32,
}

/// `echo`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EchoConfig {
    pub delay_ms: f32,
    pub feedback: f32,
    pub mix: f32,
}

/// `reverb` (Freeverb).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReverbConfig {
    pub room_size: f32,
    pub damping: f32,
    pub width: f32,
    pub wet: f32,
    pub dry: f32,
}

/// `chorus` / `flanger` (`delay_ms` is used by the chorus only).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModulationConfig {
    pub rate: f32,
    pub depth: f32,
    pub delay_ms: f32,
    pub feedback: f32,
    pub mix: f32,
}

/// `phaser`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhaserConfig {
    pub rate: f32,
    pub depth: f32,
    pub feedback: f32,
    pub mix: f32,
    pub stages: usize,
    pub min_frequency: f32,
    pub max_frequency: f32,
}

/// `compressor`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressorConfig {
    pub threshold_db: f32,
    pub ratio: f32,
    pub attack_s: f32,
    pub release_s: f32,
    pub makeup_db: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FilterConfig {
    /// The `volume` filter (multiplier; 1 = unchanged). Separate from the player's `volume`
    /// (0–1000) and applied before it.
    pub volume: f32,
    pub equalizer: [f32; BAND_COUNT],
    pub timescale: TimescaleConfig,
    pub rotation_hz: f64,
    pub karaoke: Option<KaraokeConfig>,
    pub tremolo: Option<Wave>,
    pub vibrato: Option<Wave>,
    pub distortion: Option<DistortionConfig>,
    pub channel_mix: Option<ChannelMixConfig>,
    /// `lowPass.smoothing` (> 1 when on).
    pub low_pass: Option<f32>,
    /// `highPass.smoothing` (> 1 when on).
    pub high_pass: Option<f32>,
    pub echo: Option<EchoConfig>,
    pub reverb: Option<ReverbConfig>,
    pub chorus: Option<ModulationConfig>,
    pub flanger: Option<ModulationConfig>,
    pub phaser: Option<PhaserConfig>,
    pub compressor: Option<CompressorConfig>,
}

impl Default for FilterConfig {
    fn default() -> Self {
        FilterConfig {
            volume: 1.0,
            equalizer: [0.0; BAND_COUNT],
            timescale: TimescaleConfig::default(),
            rotation_hz: 0.0,
            karaoke: None,
            tremolo: None,
            vibrato: None,
            distortion: None,
            channel_mix: None,
            low_pass: None,
            high_pass: None,
            echo: None,
            reverb: None,
            chorus: None,
            flanger: None,
            phaser: None,
            compressor: None,
        }
    }
}

/// Clamps `x` into `lo…hi`, with a warning when it was outside.
fn bounded(
    warn: &mut impl FnMut(&str, String),
    key: &str,
    field: &str,
    x: f32,
    lo: f32,
    hi: f32,
) -> f32 {
    if !(lo..=hi).contains(&x) {
        warn(key, format!("{field} {x} → clamped to {lo}…{hi}"));
    }
    x.clamp(lo, hi)
}

/// `chorus` / `flanger` from their fields (`None`: off).
fn modulation(
    warn: &mut impl FnMut(&str, String),
    key: &str,
    [rate, depth, delay, feedback, mix]: [f32; 5],
) -> Option<ModulationConfig> {
    let c = ModulationConfig {
        rate: bounded(warn, key, "rate", rate, 0.0, 20.0),
        depth: bounded(warn, key, "depth", depth, 0.0, 1.0),
        delay_ms: bounded(warn, key, "delay", delay, 1.0, 45.0),
        feedback: bounded(warn, key, "feedback", feedback, 0.0, 0.95),
        mix: bounded(warn, key, "mix", mix, 0.0, 1.0),
    };
    (c.rate > 0.0 && c.depth > 0.0 && c.mix > 0.0).then_some(c)
}

/// `echo` from delay (ms), feedback and mix (`None`: off).
fn echo(
    warn: &mut impl FnMut(&str, String),
    key: &str,
    [delay, feedback, mix]: [f32; 3],
) -> Option<EchoConfig> {
    let c = EchoConfig {
        delay_ms: bounded(warn, key, "delay", delay, 0.0, 5000.0),
        feedback: bounded(warn, key, "feedback", feedback, 0.0, 0.95),
        mix: bounded(warn, key, "mix", mix, 0.0, 1.0),
    };
    (c.delay_ms > 0.0 && c.mix > 0.0).then_some(c)
}

/// The numeric fields of a filter object, Lavalink's default where a field is missing or null;
/// `None` if one is not a finite number or the value is not an object.
fn fields<const N: usize>(value: &Value, spec: [(&str, f32); N]) -> Option<[f32; N]> {
    if !value.is_object() {
        return None;
    }
    let mut out = [0f32; N];
    for (o, (k, default)) in out.iter_mut().zip(spec) {
        *o = match value.get(k) {
            None | Some(Value::Null) => default,
            Some(x) => x.as_f64().filter(|x| x.is_finite())? as f32,
        };
    }
    Some(out)
}

impl FilterConfig {
    /// Whether any filter changes the audio (if not, frames pass through without decoding).
    pub fn is_active(&self) -> bool {
        self.volume_active() || self.effects_active()
    }

    /// Whether a filter other than `volume` changes the audio.
    pub fn effects_active(&self) -> bool {
        self.equalizer_active()
            || self.timescale.is_active()
            || self.rotation_hz != 0.0
            || self.karaoke.is_some()
            || self.tremolo.is_some()
            || self.vibrato.is_some()
            || self.distortion.is_some()
            || self.channel_mix.is_some()
            || self.low_pass.is_some()
            || self.ambience_active()
    }

    /// What the `volume` filter multiplies the audio by (1 while it is not active).
    pub fn volume_factor(&self) -> f32 {
        if self.volume_active() {
            self.volume
        } else {
            1.0
        }
    }

    /// Whether one of the effects beyond Lavalink is on.
    pub fn ambience_active(&self) -> bool {
        self.high_pass.is_some()
            || self.echo.is_some()
            || self.reverb.is_some()
            || self.chorus.is_some()
            || self.flanger.is_some()
            || self.phaser.is_some()
            || self.compressor.is_some()
    }

    /// lavadsp `VolumePcmAudioFilter` does nothing for a value closer to 1 than 0.02.
    pub fn volume_active(&self) -> bool {
        (1.0 - self.volume).abs() >= 0.02
    }

    pub fn equalizer_active(&self) -> bool {
        self.equalizer.iter().any(|g| *g != 0.0)
    }

    /// Parses the `filters` object. Second value: warnings for ignored/corrected things
    /// (`(key, description)`).
    pub fn parse(v: &Value) -> (FilterConfig, Vec<(String, String)>) {
        let mut a = FilterConfig::default();
        let mut warnings = Vec::new();
        let mut warn = |key: &str, reason: String| warnings.push((key.to_owned(), reason));
        let Some(object) = v.as_object() else {
            if !v.is_null() {
                warn("filters", "not an object, ignored".into());
            }
            return (a, warnings);
        };
        for (name, value) in object {
            if value.is_null() {
                continue;
            }
            match name.as_str() {
                "volume" => match value.as_f64().filter(|x| x.is_finite()) {
                    Some(x) => {
                        if !(0.0..=5.0).contains(&x) {
                            warn(name, format!("{x} → clamped to 0…5"));
                        }
                        a.volume = x.clamp(0.0, 5.0) as f32;
                    }
                    None => warn(name, "not a number, ignored".into()),
                },
                "equalizer" => match value.as_array() {
                    Some(bands) => {
                        for b in bands.iter().filter(|b| !b.is_null()) {
                            let band = b.get("band").and_then(Value::as_i64);
                            let gain = match b.get("gain") {
                                None | Some(Value::Null) => Some(1.0),
                                Some(g) => g.as_f64().filter(|g| g.is_finite()),
                            };
                            match (band, gain) {
                                (Some(i @ 0..=14), Some(g)) => {
                                    a.equalizer[i as usize] = g.clamp(-0.25, 1.0) as f32;
                                }
                                _ => warn(name, format!("invalid band skipped: {b}")),
                            }
                        }
                    }
                    None => warn(name, "not an array, ignored".into()),
                },
                "timescale" => {
                    let field = |k: &str| match value.get(k) {
                        None | Some(Value::Null) => Some(1.0),
                        Some(x) => x.as_f64().filter(|x| x.is_finite() && *x > 0.0),
                    };
                    match (field("speed"), field("pitch"), field("rate")) {
                        (Some(speed), Some(pitch), Some(rate)) if value.is_object() => {
                            let clamp = |x: f64| x.clamp(0.1, 10.0);
                            let z = TimescaleConfig {
                                speed: clamp(speed),
                                pitch: clamp(pitch),
                                rate: clamp(rate),
                            };
                            if z != (TimescaleConfig { speed, pitch, rate }) {
                                warn(name, "values clamped to 0.1…10".into());
                            }
                            a.timescale = z;
                        }
                        _ => warn(
                            name,
                            format!("speed/pitch/rate must be > 0, ignored: {value}"),
                        ),
                    }
                }
                "rotation" => match value.get("rotationHz") {
                    None | Some(Value::Null) => {}
                    Some(x) => match x.as_f64().filter(|x| x.is_finite()) {
                        Some(hz) => a.rotation_hz = hz,
                        None => warn(name, "rotationHz is not a number, ignored".into()),
                    },
                },
                "karaoke" => {
                    let spec = [
                        ("level", 1.0),
                        ("monoLevel", 1.0),
                        ("filterBand", 220.0),
                        ("filterWidth", 100.0),
                    ];
                    match fields(value, spec) {
                        Some([level, mono_level, filter_band, filter_width]) => {
                            a.karaoke = Some(KaraokeConfig {
                                level,
                                mono_level,
                                filter_band,
                                filter_width,
                            });
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "tremolo" | "vibrato" => {
                    let vibrato = name == "vibrato";
                    let max = if vibrato { 14.0 } else { f32::MAX };
                    match fields(value, [("frequency", 2.0), ("depth", 0.5)]) {
                        Some([_, 0.0]) => {}
                        Some([frequency, depth])
                            if frequency > 0.0
                                && frequency <= max
                                && depth > 0.0
                                && depth <= 1.0 =>
                        {
                            let w = Some(Wave { frequency, depth });
                            if vibrato {
                                a.vibrato = w;
                            } else {
                                a.tremolo = w;
                            }
                        }
                        _ => {
                            let range = if vibrato { "in 0…14" } else { "> 0" };
                            warn(
                                name,
                                format!(
                                    "frequency must be {range} and depth in 0…1, ignored: {value}"
                                ),
                            )
                        }
                    }
                }
                "distortion" => {
                    let spec = [
                        ("sinOffset", 0.0),
                        ("sinScale", 1.0),
                        ("cosOffset", 0.0),
                        ("cosScale", 1.0),
                        ("tanOffset", 0.0),
                        ("tanScale", 1.0),
                        ("offset", 0.0),
                        ("scale", 1.0),
                    ];
                    match fields(value, spec) {
                        Some(v) => {
                            if v.iter().zip(spec).any(|(x, (_, d))| *x != d) {
                                let [so, ss, co, cs, to, ts, o, sc] = v;
                                a.distortion = Some(DistortionConfig {
                                    sin_offset: so,
                                    sin_scale: ss,
                                    cos_offset: co,
                                    cos_scale: cs,
                                    tan_offset: to,
                                    tan_scale: ts,
                                    offset: o,
                                    scale: sc,
                                });
                            }
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "channelMix" => {
                    let spec = [
                        ("leftToLeft", 1.0),
                        ("leftToRight", 0.0),
                        ("rightToLeft", 0.0),
                        ("rightToRight", 1.0),
                    ];
                    match fields(value, spec) {
                        Some([ll, lr, rl, rr]) => {
                            if [ll, lr, rl, rr] != [1.0, 0.0, 0.0, 1.0] {
                                a.channel_mix = Some(ChannelMixConfig {
                                    left_to_left: ll,
                                    left_to_right: lr,
                                    right_to_left: rl,
                                    right_to_right: rr,
                                });
                            }
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "lowPass" => match fields(value, [("smoothing", 20.0)]) {
                    Some([smoothing]) => {
                        if smoothing > 1.0 {
                            a.low_pass = Some(smoothing);
                        }
                    }
                    None => warn(
                        name,
                        format!("smoothing must be a number, ignored: {value}"),
                    ),
                },
                "highPass" | "highpass" => match fields(value, [("smoothing", 20.0)]) {
                    Some([smoothing]) => {
                        if smoothing > 1.0 {
                            a.high_pass = Some(smoothing);
                        }
                    }
                    None => warn(
                        name,
                        format!("smoothing must be a number, ignored: {value}"),
                    ),
                },
                "echo" => match fields(value, [("delay", 0.0), ("feedback", 0.0), ("mix", 0.0)]) {
                    Some(v) => a.echo = echo(&mut warn, name, v),
                    None => warn(name, format!("values must be numbers, ignored: {value}")),
                },
                "reverb" => {
                    let spec = [
                        ("roomSize", 0.5),
                        ("damping", 0.5),
                        ("width", 1.0),
                        ("mix", 0.5),
                        ("wetLevel", f32::NAN),
                        ("dryLevel", f32::NAN),
                    ];
                    match fields(value, spec) {
                        Some([room, damping, width, mix, wet, dry]) => {
                            let mix = bounded(&mut warn, name, "mix", mix, 0.0, 1.0);
                            let level = |warn: &mut _, f, x: f32, default| {
                                if x.is_nan() {
                                    default
                                } else {
                                    bounded(warn, name, f, x, 0.0, 1.0)
                                }
                            };
                            let c = ReverbConfig {
                                room_size: bounded(&mut warn, name, "roomSize", room, 0.0, 1.0),
                                damping: bounded(&mut warn, name, "damping", damping, 0.0, 1.0),
                                width: bounded(&mut warn, name, "width", width, 0.0, 1.0),
                                wet: level(&mut warn, "wetLevel", wet, mix),
                                dry: level(&mut warn, "dryLevel", dry, 1.0 - mix),
                            };
                            a.reverb = (c.wet > 0.0).then_some(c);
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "chorus" | "flanger" => {
                    let spec = [
                        ("rate", 0.0),
                        ("depth", 0.0),
                        ("delay", 25.0),
                        ("feedback", 0.0),
                        ("mix", 0.5),
                    ];
                    match fields(value, spec) {
                        Some(v) => {
                            let c = modulation(&mut warn, name, v);
                            if name == "chorus" {
                                a.chorus = c;
                            } else {
                                a.flanger = c;
                            }
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "phaser" => {
                    let spec = [
                        ("rate", 0.0),
                        ("depth", 1.0),
                        ("feedback", 0.0),
                        ("mix", 0.5),
                        ("stages", 4.0),
                        ("minFrequency", 100.0),
                        ("maxFrequency", 2500.0),
                    ];
                    match fields(value, spec) {
                        Some([rate, depth, feedback, mix, stages, low, high]) => {
                            let low = bounded(&mut warn, name, "minFrequency", low, 20.0, 20_000.0);
                            let c = PhaserConfig {
                                rate: bounded(&mut warn, name, "rate", rate, 0.0, 20.0),
                                depth: bounded(&mut warn, name, "depth", depth, 0.0, 1.0),
                                feedback: bounded(&mut warn, name, "feedback", feedback, 0.0, 0.9),
                                mix: bounded(&mut warn, name, "mix", mix, 0.0, 1.0),
                                stages: bounded(
                                    &mut warn,
                                    name,
                                    "stages",
                                    stages.round(),
                                    2.0,
                                    12.0,
                                ) as usize,
                                min_frequency: low,
                                max_frequency: bounded(
                                    &mut warn,
                                    name,
                                    "maxFrequency",
                                    high,
                                    low,
                                    20_000.0,
                                ),
                            };
                            a.phaser = (c.rate > 0.0 && c.depth > 0.0 && c.mix > 0.0).then_some(c);
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "compressor" => {
                    let spec = [
                        ("threshold", -24.0),
                        ("ratio", 4.0),
                        ("attack", 0.01),
                        ("release", 0.1),
                        ("makeupGain", f32::NAN),
                        ("gain", 0.0),
                    ];
                    match fields(value, spec) {
                        Some([threshold, ratio, attack, release, makeup, gain]) => {
                            // NodeLink takes seconds; lavalink-client documents milliseconds.
                            let seconds = |x: f32| if x > 1.0 { x / 1000.0 } else { x };
                            a.compressor = Some(CompressorConfig {
                                threshold_db: bounded(
                                    &mut warn,
                                    name,
                                    "threshold",
                                    threshold,
                                    -60.0,
                                    0.0,
                                ),
                                ratio: bounded(&mut warn, name, "ratio", ratio, 1.0, 20.0),
                                attack_s: bounded(
                                    &mut warn,
                                    name,
                                    "attack",
                                    seconds(attack),
                                    0.0001,
                                    1.0,
                                ),
                                release_s: bounded(
                                    &mut warn,
                                    name,
                                    "release",
                                    seconds(release),
                                    0.001,
                                    5.0,
                                ),
                                makeup_db: bounded(
                                    &mut warn,
                                    name,
                                    "gain",
                                    if makeup.is_nan() { gain } else { makeup },
                                    -24.0,
                                    24.0,
                                ),
                            });
                        }
                        None => warn(name, format!("values must be numbers, ignored: {value}")),
                    }
                }
                "pluginFilters" => {
                    let Some(plugins) = value.as_object() else {
                        warn(name, "not an object, ignored".into());
                        continue;
                    };
                    for (plugin, v) in plugins {
                        if v.is_null() || v.as_object().is_some_and(|o| o.is_empty()) {
                            continue;
                        }
                        match plugin.as_str() {
                            "lavalink-filter-plugin" => {
                                plugin_filters(v, &mut a, &mut warn, object)
                            }
                            "high-pass" | "low-pass" | "normalization" | "echo" => {
                                lavadspx(plugin, v, &mut a, &mut warn, object)
                            }
                            _ => warn(
                                name,
                                format!("plugin filter {plugin} is not supported, ignored"),
                            ),
                        }
                    }
                }
                _ => warn(name, "unknown filter, ignored".into()),
            }
        }
        (a, warnings)
    }
}

/// `pluginFilters["lavalink-filter-plugin"]`: `echo` and `reverb`, unless the top-level filter of
/// the same name is given.
fn plugin_filters(
    v: &Value,
    a: &mut FilterConfig,
    warn: &mut impl FnMut(&str, String),
    top: &serde_json::Map<String, Value>,
) {
    const KEY: &str = "lavalink-filter-plugin";
    let given = |k: &str| top.get(k).is_some_and(|x| !x.is_null());
    if let Some(e) = v.get("echo").filter(|e| !e.is_null()) {
        match fields(e, [("delay", 1.0), ("decay", 0.5)]) {
            Some([delay_s, decay]) if !given("echo") => {
                a.echo = echo(warn, KEY, [delay_s * 1000.0, decay, 0.5]);
            }
            Some(_) => {}
            None => warn(KEY, format!("echo values must be numbers, ignored: {e}")),
        }
    }
    if let Some(r) = v.get("reverb").filter(|r| !r.is_null()) {
        let numbers = |k: &str| -> Option<Vec<f32>> {
            match r.get(k) {
                None | Some(Value::Null) => Some(Vec::new()),
                Some(Value::Array(x)) => x
                    .iter()
                    .map(|n| n.as_f64().filter(|n| n.is_finite()).map(|n| n as f32))
                    .collect(),
                Some(_) => None,
            }
        };
        match (numbers("delays"), numbers("gains")) {
            (Some(delays), Some(gains)) if !given("reverb") => {
                if !delays.is_empty() || !gains.is_empty() {
                    let gain = if gains.is_empty() {
                        0.84
                    } else {
                        gains.iter().sum::<f32>() / gains.len() as f32
                    };
                    a.reverb = Some(ReverbConfig {
                        room_size: ((gain - 0.7) / 0.28).clamp(0.0, 1.0),
                        damping: 0.5,
                        width: 1.0,
                        wet: 0.33,
                        dry: 0.67,
                    });
                }
            }
            (Some(_), Some(_)) => {}
            _ => warn(
                KEY,
                format!("reverb delays/gains must be arrays of numbers, ignored: {r}"),
            ),
        }
    }
    for k in v.as_object().into_iter().flat_map(|o| o.keys()) {
        if k != "echo" && k != "reverb" {
            warn(KEY, format!("{k} is not supported, ignored"));
        }
    }
}

/// One-pole smoothing (`lowPass`/`highPass`) for a cutoff in Hz at 48 kHz: `1 / (1 - e^(-2π·fc/fs))`.
fn smoothing_for(cutoff_hz: f32) -> f32 {
    let alpha = 1.0 - (-2.0 * std::f32::consts::PI * cutoff_hz / 48_000.0).exp();
    1.0 / alpha.max(1e-6)
}

/// LavaDSPX's filters (`pluginFilters["high-pass" | "low-pass" | "normalization" | "echo"]`),
/// mapped onto ours: the passes by their cutoff, `boostFactor` onto the `volume` filter, echo by
/// its length and decay. A filter given at the top level wins. `normalization` has no
/// counterpart and is ignored.
fn lavadspx(
    key: &str,
    v: &Value,
    a: &mut FilterConfig,
    warn: &mut impl FnMut(&str, String),
    top: &serde_json::Map<String, Value>,
) {
    const KEY: &str = "pluginFilters";
    let given = |k: &str| top.get(k).is_some_and(|x| !x.is_null());
    let boost = |a: &mut FilterConfig, boost: f32| {
        if !given("volume") && boost.is_finite() && boost != 1.0 {
            a.volume = (a.volume * boost).clamp(0.0, 5.0);
        }
    };
    match key {
        "high-pass" | "low-pass" => {
            let Some([cutoff, factor]) =
                fields(v, [("cutoffFrequency", 0.0), ("boostFactor", 1.0)])
            else {
                warn(KEY, format!("{key} values must be numbers, ignored: {v}"));
                return;
            };
            if cutoff <= 0.0 {
                return;
            }
            let smoothing = smoothing_for(cutoff);
            if key == "low-pass" && !given("lowPass") && smoothing > 1.0 {
                a.low_pass = Some(smoothing);
            }
            if key == "high-pass" && !given("highPass") && smoothing > 1.0 {
                a.high_pass = Some(smoothing);
            }
            boost(a, factor);
        }
        "echo" => match fields(v, [("echoLength", 0.0), ("decay", 0.0)]) {
            Some([length_s, decay]) if !given("echo") && length_s > 0.0 && decay > 0.0 => {
                a.echo = echo(warn, KEY, [length_s * 1000.0, decay, 0.5]);
            }
            Some(_) => {}
            None => warn(KEY, format!("echo values must be numbers, ignored: {v}")),
        },
        _ => warn(KEY, format!("{key} (LavaDSPX) is not supported, ignored")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lavadspx_filters() {
        let (a, u) = FilterConfig::parse(&json!({
            "pluginFilters": {
                "low-pass": {"cutoffFrequency": 284, "boostFactor": 1.24},
                "high-pass": {"cutoffFrequency": 1475},
                "echo": {"echoLength": 0.5, "decay": 0.4},
                "normalization": {"maxAmplitude": 0.75, "adaptive": true}
            }
        }));
        // A one-pole filter at 284 Hz: smoothing ≈ 27.4; at 1475 Hz ≈ 5.7.
        assert!((a.low_pass.unwrap() - 27.4).abs() < 0.5, "{:?}", a.low_pass);
        assert!(
            (a.high_pass.unwrap() - 5.7).abs() < 0.3,
            "{:?}",
            a.high_pass
        );
        assert!((a.volume - 1.24).abs() < 1e-6);
        assert!(a.echo.is_some());
        assert!(a.is_active());
        assert_eq!(u.len(), 1, "{u:?}");
        assert!(u[0].1.contains("normalization"), "{u:?}");
        // The top-level filters win.
        let (a, _) = FilterConfig::parse(&json!({
            "volume": 0.5,
            "lowPass": {"smoothing": 2},
            "pluginFilters": {"low-pass": {"cutoffFrequency": 284, "boostFactor": 2}}
        }));
        assert_eq!((a.volume, a.low_pass), (0.5, Some(2.0)));
    }

    fn full_eq(bands: &[(usize, f64)]) -> Value {
        let mut v: Vec<Value> = (0..15).map(|b| json!({"band": b, "gain": 0.0})).collect();
        for &(b, g) in bands {
            v[b] = json!({"band": b, "gain": g});
        }
        Value::Array(v)
    }

    #[test]
    fn bot_bodies() {
        let (a, u) = FilterConfig::parse(&json!({}));
        assert_eq!(a, FilterConfig::default());
        assert!(!a.is_active() && u.is_empty());

        let (a, u) = FilterConfig::parse(&json!({"rotation": {"rotationHz": 0.125}}));
        assert!(u.is_empty());
        assert_eq!(a.rotation_hz, 0.125);
        assert!(a.is_active());

        let (a, _) = FilterConfig::parse(&json!({
            "equalizer": full_eq(&[(10, 0.1), (11, 0.15), (12, 0.2), (13, 0.15), (14, 0.1)]),
            "timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1.0}
        }));
        assert_eq!(a.equalizer[12], 0.2);
        assert_eq!(a.equalizer[0], 0.0);
        assert_eq!(a.timescale.tempo(), 1.0);
        assert_eq!(a.timescale.transpose(), 1.25);

        // An all-zero equalizer and 1's: no change.
        let (a, _) = FilterConfig::parse(&json!({
            "equalizer": full_eq(&[]), "timescale": {"speed": 1, "pitch": 1, "rate": 1},
            "volume": 1.01, "rotation": {"rotationHz": 0}
        }));
        assert!(!a.is_active());
    }

    #[test]
    fn limits_and_ignored() {
        let (a, u) = FilterConfig::parse(&json!({
            "equalizer": [null, {"band": 3, "gain": 2.0}, {"band": 4, "gain": -1}, {"band": 5},
                          {"band": 15, "gain": 0.1}],
            "volume": 7,
            "timescale": {"speed": 0, "pitch": 1.2},
            "karaoke": {"level": "x"},
            "pluginFilters": {},
            "bogus": 1
        }));
        assert_eq!(a.equalizer[3], 1.0);
        assert_eq!(a.equalizer[4], -0.25);
        assert_eq!(
            a.equalizer[5], 1.0,
            "1 if gain is not given (Lavalink protocol)"
        );
        assert_eq!(a.volume, 5.0);
        assert!(!a.timescale.is_active(), "speed 0: timescale is ignored");
        let mut keys: Vec<&str> = u.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["bogus", "equalizer", "karaoke", "timescale", "volume"]
        );
    }
}

#[cfg(test)]
mod more_filters {
    use super::*;
    use serde_json::json;

    #[test]
    fn enabled_like_lavalink() {
        // Karaoke is on whenever given (defaults filled in).
        let (a, u) = FilterConfig::parse(&json!({"karaoke": {}}));
        assert!(u.is_empty());
        let k = KaraokeConfig {
            level: 1.0,
            mono_level: 1.0,
            filter_band: 220.0,
            filter_width: 100.0,
        };
        assert_eq!(a.karaoke, Some(k));
        assert!(a.is_active());
        // Defaults (or depth 0) are off.
        let (a, u) = FilterConfig::parse(&json!({
            "tremolo": {"depth": 0}, "vibrato": {"frequency": 2, "depth": 0},
            "distortion": {"scale": 1}, "channelMix": {"leftToLeft": 1}, "lowPass": {"smoothing": 1}
        }));
        assert!(u.is_empty(), "{u:?}");
        assert!(!a.is_active());
        // Given values.
        let (a, u) = FilterConfig::parse(&json!({
            "tremolo": {"frequency": 4, "depth": 0.75}, "vibrato": {"frequency": 10},
            "distortion": {"sinScale": 2}, "channelMix": {"leftToRight": 0.5, "rightToLeft": 0.5},
            "lowPass": {}
        }));
        assert!(u.is_empty(), "{u:?}");
        let w = |frequency, depth| Some(Wave { frequency, depth });
        assert_eq!(a.tremolo, w(4.0, 0.75));
        assert_eq!(a.vibrato, w(10.0, 0.5));
        assert_eq!(a.distortion.unwrap().sin_scale, 2.0);
        assert_eq!(a.channel_mix.unwrap().left_to_left, 1.0);
        assert_eq!(a.low_pass, Some(20.0));
    }

    #[test]
    fn values_lavadsp_rejects_are_ignored() {
        let (a, u) = FilterConfig::parse(&json!({
            "tremolo": {"frequency": 0}, "vibrato": {"frequency": 15},
            "lowPass": {"smoothing": "a"}, "channelMix": {"leftToLeft": null, "rightToRight": 0.5}
        }));
        let mut keys: Vec<&str> = u.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["lowPass", "tremolo", "vibrato"]);
        assert!(a.tremolo.is_none() && a.vibrato.is_none() && a.low_pass.is_none());
        // null takes the default.
        assert_eq!(a.channel_mix.unwrap().left_to_left, 1.0);
        let (a, u) =
            FilterConfig::parse(&json!({"vibrato": {"depth": 1.5}, "tremolo": {"depth": -0.1}}));
        assert_eq!(u.len(), 2);
        assert!(!a.is_active());
    }
}

#[cfg(test)]
mod ambience_filters {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_switches_the_chain_on() {
        for body in [
            json!({"echo": {"delay": 300, "feedback": 0.4, "mix": 0.3}}),
            json!({"reverb": {}}),
            json!({"chorus": {"rate": 1.5, "depth": 0.5}}),
            json!({"flanger": {"rate": 0.3, "depth": 0.8}}),
            json!({"phaser": {"rate": 0.5}}),
            json!({"compressor": {}}),
            json!({"highPass": {"smoothing": 30}}),
            json!({"highpass": {"smoothing": 30}}),
            json!({"pluginFilters": {"lavalink-filter-plugin": {"reverb": {
                "delays": [0.037, 0.042, 0.048, 0.053], "gains": [0.84, 0.83, 0.82, 0.81]}}}}),
            json!({"pluginFilters": {"lavalink-filter-plugin": {"echo": {"delay": 1, "decay": 0.5}}}}),
        ] {
            let (a, w) = FilterConfig::parse(&body);
            assert!(w.is_empty(), "{body}: {w:?}");
            assert!(a.is_active() && a.ambience_active(), "{body}");
        }
    }

    #[test]
    fn values_that_switch_off_or_are_clamped() {
        let (a, w) = FilterConfig::parse(&json!({
            "echo": {"delay": 0, "mix": 0.5}, "reverb": {"mix": 0}, "chorus": {"rate": 2},
            "phaser": {"rate": 1, "mix": 0}, "highPass": {"smoothing": 1}
        }));
        assert!(w.is_empty(), "{w:?}");
        assert!(!a.is_active());
        let (a, w) = FilterConfig::parse(&json!({
            "echo": {"delay": 9000, "feedback": 1.5, "mix": 0.5},
            "phaser": {"rate": 1, "stages": 40}, "compressor": {"attack": 20, "release": 250}
        }));
        let e = a.echo.unwrap();
        assert_eq!((e.delay_ms, e.feedback), (5000.0, 0.95));
        assert_eq!(a.phaser.unwrap().stages, 12);
        let c = a.compressor.unwrap();
        assert!((c.attack_s - 0.02).abs() < 1e-6 && (c.release_s - 0.25).abs() < 1e-6);
        assert_eq!(w.len(), 3, "{w:?}");
    }

    #[test]
    fn plugin_reverb_and_echo() {
        let (a, _) = FilterConfig::parse(&json!({"pluginFilters": {"lavalink-filter-plugin": {
            "reverb": {"delays": [0.037, 0.042], "gains": [0.84, 0.84]},
            "echo": {"delay": 0.25, "decay": 0.4}}}}));
        let r = a.reverb.unwrap();
        assert!((r.room_size - 0.5).abs() < 1e-3, "{r:?}");
        assert_eq!(a.echo.unwrap().delay_ms, 250.0);
        // The top-level filter wins.
        let (a, _) = FilterConfig::parse(&json!({"reverb": {"roomSize": 0.9},
            "pluginFilters": {"lavalink-filter-plugin": {"reverb": {"gains": [0.7]}}}}));
        assert_eq!(a.reverb.unwrap().room_size, 0.9);
        // Other plugins are still ignored with a warning.
        let (_, w) =
            FilterConfig::parse(&json!({"pluginFilters": {"normalization": {"maxAmplitude": 1}}}));
        assert_eq!(w.len(), 1);
    }
}
