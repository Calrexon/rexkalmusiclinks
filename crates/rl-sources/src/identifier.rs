//! Spotify identifiers: `spsearch:<text>`, `open.spotify.com` urls (including the language prefix
//! `intl-xx/`, the old `user/<name>/playlist/<id>` form and queries like `?si=`) and
//! `spotify:<kind>:<id>` uris.

/// What a Spotify identifier points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `spsearch:` text search.
    Search(String),
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
    /// Belongs to Spotify but we do not support it (episode, podcast, `sprec:`, user profile…).
    Unsupported,
}

impl Target {
    /// Is it a url (not a search).
    pub fn is_url(&self) -> bool {
        !matches!(self, Target::Search(_) | Target::Unsupported)
    }
}

/// Is a Spotify id (base62, normally 22 characters) plausible.
pub fn is_valid_id(k: &str) -> bool {
    (1..=64).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn from_kind(kind: &str, id: &str) -> Target {
    if !is_valid_id(id) {
        return Target::Unsupported;
    }
    let k = id.to_owned();
    match kind.to_ascii_lowercase().as_str() {
        "track" => Target::Track(k),
        "album" => Target::Album(k),
        "playlist" => Target::Playlist(k),
        "artist" => Target::Artist(k),
        _ => Target::Unsupported,
    }
}

/// If the identifier belongs to Spotify, says what it is; otherwise `None` (left to the YouTube
/// loader).
pub fn identify(identifier: &str) -> Option<Target> {
    let t = identifier.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("spsearch:") {
        return Some(Target::Search(t["spsearch:".len()..].trim().to_owned()));
    }
    if lower.starts_with("sprec:") {
        return Some(Target::Unsupported);
    }
    if lower.starts_with("spotify:") {
        let p: Vec<&str> = t.split(':').collect();
        // spotify:track:<id>, old spotify:user:<name>:playlist:<id>
        return Some(match p.as_slice() {
            [_, kind, id] => from_kind(kind, id),
            [_, "user", _, kind, id] => from_kind(kind, id),
            _ => Target::Unsupported,
        });
    }
    let body = if lower.starts_with("https://") {
        &t["https://".len()..]
    } else if lower.starts_with("http://") {
        &t["http://".len()..]
    } else {
        return None;
    };
    let (host, path) = body.split_once('/').unwrap_or((body, ""));
    let host = host.to_ascii_lowercase();
    if host != "open.spotify.com" && host != "play.spotify.com" {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut p: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if p.first()
        .is_some_and(|s| s.to_ascii_lowercase().starts_with("intl-"))
    {
        p.remove(0);
    }
    if p.first().is_some_and(|s| s.eq_ignore_ascii_case("embed")) {
        p.remove(0);
    }
    Some(match p.as_slice() {
        [kind, id] => from_kind(kind, id),
        [user, _, kind, id] if user.eq_ignore_ascii_case("user") => from_kind(kind, id),
        _ => Target::Unsupported,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: &str = "4uLU6hMCjMI75M1A2tKUQC";

    #[test]
    fn urls() {
        let p = Some(Target::Track(K.into()));
        assert_eq!(identify(&format!("https://open.spotify.com/track/{K}")), p);
        assert_eq!(
            identify(&format!(
                "https://open.spotify.com/track/{K}?si=abc123&utm=x"
            )),
            p
        );
        assert_eq!(
            identify(&format!("https://open.spotify.com/intl-tr/track/{K}?si=1")),
            p
        );
        assert_eq!(
            identify(&format!(
                "  https://open.spotify.com/intl-pt-BR/track/{K}/ "
            )),
            p
        );
        assert_eq!(identify(&format!("spotify:track:{K}")), p);
        assert_eq!(
            identify(&format!("https://open.spotify.com/album/{K}")),
            Some(Target::Album(K.into()))
        );
        assert_eq!(
            identify(&format!("https://open.spotify.com/playlist/{K}?si=x")),
            Some(Target::Playlist(K.into()))
        );
        assert_eq!(
            identify(&format!("https://open.spotify.com/user/ali/playlist/{K}")),
            Some(Target::Playlist(K.into()))
        );
        assert_eq!(
            identify(&format!("spotify:user:ali:playlist:{K}")),
            Some(Target::Playlist(K.into()))
        );
        assert_eq!(
            identify(&format!("https://open.spotify.com/artist/{K}")),
            Some(Target::Artist(K.into()))
        );
        assert_eq!(
            identify(&format!("https://open.spotify.com/episode/{K}")),
            Some(Target::Unsupported)
        );
        assert_eq!(
            identify("https://open.spotify.com/user/ali"),
            Some(Target::Unsupported)
        );
        assert_eq!(
            identify("https://open.spotify.com/track/bro%20ken"),
            Some(Target::Unsupported)
        );
    }

    #[test]
    fn search_and_foreign() {
        assert_eq!(
            identify("spsearch: tarkan şımarık "),
            Some(Target::Search("tarkan şımarık".into()))
        );
        assert_eq!(identify("SPSEARCH:x"), Some(Target::Search("x".into())));
        assert_eq!(identify("sprec:seed_tracks=1"), Some(Target::Unsupported));
        assert!(identify("ytsearch:spotify").is_none());
        assert!(identify("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_none());
        assert!(identify("https://open.spotify.com.evil.example/track/x").is_none());
        assert!(identify("dQw4w9WgXcQ").is_none());
        assert!(Target::Track(K.into()).is_url());
        assert!(!Target::Search("x".into()).is_url());
    }
}
