//! `rl-tools connect --commands` timed command script (M5): commands given to the player at
//! seconds since the first audio. The playback state itself moved to `rl-player` (M7).

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Pause,
    Resume,
    /// Media time (ms).
    Seek(u64),
    /// 0–1000.
    Volume(u16),
    /// Rebuild the voice connection with the same voice info (the track must not stop).
    Reconnect,
    /// Stop what is playing.
    Stop,
    /// M9: the same `filters` body as the bot's filter button.
    Filter(FilterKind),
}

/// The filters a typical music bot sends (bass boost, nightcore, 8D …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    EightD,
    Bassboost,
    Nightcore,
    Vaporwave,
    /// `slowedreverb`: timescale 0.85 + reverb, the way lavalink-client sends the reverb
    /// (`pluginFilters["lavalink-filter-plugin"]`).
    SlowedReverb,
    /// `volume`: the `volume` filter alone at 0.5 (how some bots set the volume or fade in).
    Volume,
    /// `clear`: `{}`.
    Clear,
}

impl FilterKind {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "8d" => FilterKind::EightD,
            "bassboost" => FilterKind::Bassboost,
            "nightcore" => FilterKind::Nightcore,
            "vaporwave" => FilterKind::Vaporwave,
            "slowedreverb" => FilterKind::SlowedReverb,
            "volume" => FilterKind::Volume,
            "clear" => FilterKind::Clear,
            _ => return None,
        })
    }

    /// The `filters` body the bot sends: the equalizer always has all 15 bands (`tamEq`),
    /// for nightcore/vaporwave equalizer and timescale are in the same request.
    pub fn body(self) -> Value {
        let full_eq = |bands: &[(usize, f64)]| -> Value {
            (0..15)
                .map(|b| {
                    let g = bands.iter().find(|(i, _)| *i == b).map_or(0.0, |(_, g)| *g);
                    json!({"band": b, "gain": g})
                })
                .collect()
        };
        match self {
            FilterKind::EightD => json!({"rotation": {"rotationHz": 0.125}}),
            FilterKind::Bassboost => json!({
                "equalizer": full_eq(&[(0, 0.25), (1, 0.25), (2, 0.2), (3, 0.15), (4, 0.1), (5, 0.05)])
            }),
            FilterKind::Nightcore => json!({
                "equalizer": full_eq(&[(10, 0.1), (11, 0.15), (12, 0.2), (13, 0.15), (14, 0.1)]),
                "timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1.0}
            }),
            FilterKind::Vaporwave => json!({
                "equalizer": full_eq(&[(0, 0.15), (1, 0.1), (2, 0.05), (10, -0.05), (11, -0.1),
                    (12, -0.15), (13, -0.2), (14, -0.25)]),
                "timescale": {"speed": 0.85, "pitch": 0.85, "rate": 1.0}
            }),
            FilterKind::SlowedReverb => json!({
                "timescale": {"speed": 0.85, "pitch": 0.85, "rate": 1.0},
                "pluginFilters": {"lavalink-filter-plugin": {"reverb": {
                    "delays": [0.037, 0.042, 0.048, 0.053], "gains": [0.84, 0.83, 0.82, 0.81]}}}
            }),
            FilterKind::Volume => json!({"volume": 0.5}),
            FilterKind::Clear => json!({}),
        }
    }
}

/// `"5:pause,8:resume,12:seek=60,20:volume=30,30:reconnect,40:stop"` → (time since the first
/// audio, command). `seek` in seconds. Filter: `filter=8d|bassboost|nightcore|vaporwave|slowedreverb|volume|clear`.
pub fn parse_script(text: &str) -> anyhow::Result<Vec<(Duration, Command)>> {
    let mut v = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (secs, action) = part
            .split_once(':')
            .with_context(|| format!("command must be 'secs:action': {part}"))?;
        let at = Duration::from_secs_f64(secs.parse().with_context(|| format!("seconds: {secs}"))?);
        let command = match action.split_once('=') {
            None if action == "pause" => Command::Pause,
            None if action == "resume" => Command::Resume,
            None if action == "reconnect" => Command::Reconnect,
            None if action == "stop" => Command::Stop,
            Some(("seek", d)) => Command::Seek((d.parse::<f64>()? * 1000.0) as u64),
            Some(("volume", d)) => Command::Volume(d.parse::<u16>()?.min(1000)),
            Some(("filter", f)) => Command::Filter(
                FilterKind::from_name(f).with_context(|| format!("unknown filter: {f}"))?,
            ),
            _ => bail!("unknown command: {action}"),
        };
        v.push((at, command));
    }
    v.sort_by_key(|(at, _)| *at);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script() {
        let s = parse_script(
            "12:seek=60, 5:pause,8:resume,20:volume=30,1.5:volume=2000,25:reconnect,30:stop",
        )
        .unwrap();
        assert_eq!(
            s,
            vec![
                (Duration::from_millis(1500), Command::Volume(1000)),
                (Duration::from_secs(5), Command::Pause),
                (Duration::from_secs(8), Command::Resume),
                (Duration::from_secs(12), Command::Seek(60_000)),
                (Duration::from_secs(20), Command::Volume(30)),
                (Duration::from_secs(25), Command::Reconnect),
                (Duration::from_secs(30), Command::Stop),
            ]
        );
        assert!(parse_script("5:jump").is_err());
        assert!(parse_script("5:filter=karaoke").is_err());
        let f = parse_script("10:filter=nightcore,20:filter=8d,30:filter=clear").unwrap();
        assert_eq!(f[0].1, Command::Filter(FilterKind::Nightcore));
        assert_eq!(f[2].1, Command::Filter(FilterKind::Clear));
        assert!(parse_script("pause").is_err());
    }

    #[test]
    fn filter_bodies_match_the_bot() {
        let nc = FilterKind::Nightcore.body();
        let eq = nc["equalizer"].as_array().unwrap();
        assert_eq!(eq.len(), 15);
        assert_eq!(eq[0], json!({"band": 0, "gain": 0.0}));
        assert_eq!(eq[12], json!({"band": 12, "gain": 0.2}));
        assert_eq!(
            nc["timescale"],
            json!({"speed": 1.25, "pitch": 1.25, "rate": 1.0})
        );
        assert_eq!(
            FilterKind::EightD.body(),
            json!({"rotation": {"rotationHz": 0.125}})
        );
        assert_eq!(FilterKind::Clear.body(), json!({}));
        let vw = FilterKind::Vaporwave.body();
        assert_eq!(vw["equalizer"][14], json!({"band": 14, "gain": -0.25}));
        assert_eq!(vw["timescale"]["speed"], json!(0.85));
        let bb = FilterKind::Bassboost.body();
        assert_eq!(bb["equalizer"][5], json!({"band": 5, "gain": 0.05}));
        assert!(bb.get("timescale").is_none());
    }
}
