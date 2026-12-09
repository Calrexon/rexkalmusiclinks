//! Which track follows which in recently loaded playlists, so the next one can be prepared before
//! the current one ends.
//!
//! Lavalink clients keep the queue themselves: the server only learns the next track when the
//! client asks for it, after `TrackEndEvent` or on a skip. Most bots queue a loaded playlist in its
//! order, so while a track of a recent playlist plays, the following one is most likely next. Its
//! Spotify → YouTube match and audio url are resolved ahead ([`crate::loader::Source`] prefetch)
//! [`EARLY_MS`] after the track started, so a skip finds them ready too (local check, 07.12.2026:
//! a skip in a YouTube playlist waited 190–390 ms for the audio url when it was only prepared near
//! the end), and once more near the end: that one costs no lookup while the first result is still
//! fresh, and replaces it when it would expire before the play command. A guess that turns out
//! wrong (shuffle) costs one unused lookup and the first seconds of audio, nothing else: prefetches
//! expire on their own and never count as loads.
//!
//! Only YouTube tracks and the metadata sources matched to YouTube (Spotify, Deezer, Apple Music)
//! are prepared: the sources with a prefetch path.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use rl_sources::SpotifyTrack;

use crate::track::{SourceName, Track};

/// At most this many "A is followed by B" pairs are kept (about 100 bytes each); the oldest go
/// first.
pub const CAPACITY: usize = 4096;

/// How long before the end of the current track the next one is prepared again. Prefetched
/// results live for 5 minutes and are replaced once older than 4 (`rl_youtube::youtube::PREPARE_MAX_AGE`),
/// so this must stay well below the difference.
pub const LEAD_MS: u64 = 30_000;

/// How long the current track has played when the next one is first prepared: a skip after this
/// finds it ready; one sooner (a track skipped at once) costs no lookup.
pub const EARLY_MS: u64 = 2_000;

/// Within the last [`LEAD_MS`] the next track is prepared again this often. A result kept at one
/// of these (at most 4 minutes old) is then played within about this long, before it expires at
/// 5 minutes — also when the end lasts longer than `LEAD_MS` (a slowed timescale, a pause, a seek
/// back). At normal speed the window ends before a second one.
pub const LATE_REPEAT: std::time::Duration = std::time::Duration::from_millis(LEAD_MS);

/// What is needed to prepare a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    YouTube(String),
    Spotify(SpotifyTrack),
    /// A Deezer track: its Deezer id and its match query (whose ISRC may be missing in an
    /// older track code; it is then read from Deezer before matching).
    Deezer(String, SpotifyTrack),
}

impl Next {
    /// What prepares `t`; `None` for a stream or a source without a prefetch path.
    pub fn of(t: &Track) -> Option<Next> {
        if t.live {
            return None;
        }
        match t.source {
            SourceName::YouTube => Some(Next::YouTube(t.id.clone())),
            SourceName::Spotify => Some(Next::Spotify(SpotifyTrack {
                id: t.id.clone(),
                title: t.title.clone(),
                author: t.author.clone(),
                duration_ms: t.duration_ms,
                isrc: t.isrc.clone(),
                artwork_url: None,
            })),
            // Under the same match cache key as when it is played.
            SourceName::Deezer => Some(Next::Deezer(
                t.id.clone(),
                rl_sources::deezer::match_query(
                    &t.id,
                    &t.title,
                    &t.author,
                    t.duration_ms,
                    t.isrc.clone(),
                ),
            )),
            SourceName::AppleMusic => Some(Next::Spotify(rl_sources::applemusic::match_query(
                &t.id,
                &t.title,
                &t.author,
                t.duration_ms,
            ))),
            SourceName::SoundCloud
            | SourceName::Bandcamp
            | SourceName::Twitch
            | SourceName::Http
            | SourceName::Local
            // A plugin is asked only when the track really starts (it may count plays).
            | SourceName::Plugin => None,
        }
    }
}

type Key = (SourceName, String);

#[derive(Default)]
struct Inner {
    /// Track → (insertion number, the track after it).
    next: HashMap<Key, (u64, Next)>,
    /// Insertion order, for dropping the oldest; an entry whose number no longer matches was
    /// replaced by a newer load and is skipped.
    order: VecDeque<(Key, u64)>,
    seq: u64,
}

/// Clones share the pairs.
#[derive(Default, Clone)]
pub struct UpNext {
    inner: Arc<Mutex<Inner>>,
}

impl UpNext {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|z| z.into_inner())
    }

    /// A playlist was loaded: remember each track's successor. The same track in a later
    /// playlist replaces the earlier pair.
    pub fn remember(&self, tracks: &[Track]) {
        let mut inner = self.lock();
        for w in tracks.windows(2) {
            if w[0].live {
                continue;
            }
            let Some(next) = Next::of(&w[1]) else {
                continue;
            };
            inner.seq += 1;
            let seq = inner.seq;
            let key = (w[0].source, w[0].id.clone());
            inner.next.insert(key.clone(), (seq, next));
            inner.order.push_back((key, seq));
        }
        while inner.next.len() > CAPACITY {
            let Some((key, seq)) = inner.order.pop_front() else {
                break;
            };
            if inner.next.get(&key).is_some_and(|(s, _)| *s == seq) {
                inner.next.remove(&key);
            }
        }
        // Stale order entries (replaced pairs) are dropped once they outnumber the live ones.
        if inner.order.len() > 2 * CAPACITY {
            let Inner { next, order, .. } = &mut *inner;
            order.retain(|(k, s)| next.get(k).is_some_and(|(n, _)| n == s));
        }
    }

    /// The ISRC of Deezer track `id` was read (album tracks come without one): kept in the pairs
    /// that lead to it, so preparing it again (near the end of the track before) does not ask
    /// Deezer again.
    pub fn learned_isrc(&self, id: &str, isrc: &str) {
        for (_, n) in self.lock().next.values_mut() {
            if let Next::Deezer(d, t) = n
                && d == id
                && t.isrc.is_none()
            {
                t.isrc = Some(isrc.to_owned());
            }
        }
    }

    /// The track that followed `t` in the last playlist it was loaded in.
    pub fn after(&self, t: &Track) -> Option<Next> {
        self.lock()
            .next
            .get(&(t.source, t.id.clone()))
            .map(|(_, n)| n.clone())
    }

    /// Number of pairs kept (tests).
    pub fn len(&self) -> usize {
        self.lock().next.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yt(id: &str) -> Track {
        Track {
            source: SourceName::YouTube,
            id: id.into(),
            title: String::new(),
            author: String::new(),
            duration_ms: 1000,
            live: false,
            artwork_url: None,
            isrc: None,
            uri: None,
            container: None,
        }
    }

    #[test]
    fn successors_of_a_playlist() {
        let u = UpNext::default();
        u.remember(&[yt("a"), yt("b"), yt("c")]);
        assert_eq!(u.after(&yt("a")), Some(Next::YouTube("b".into())));
        assert_eq!(u.after(&yt("b")), Some(Next::YouTube("c".into())));
        assert_eq!(u.after(&yt("c")), None);
        // A later playlist wins.
        u.remember(&[yt("a"), yt("x")]);
        assert_eq!(u.after(&yt("a")), Some(Next::YouTube("x".into())));
    }

    #[test]
    fn other_sources_and_live_are_skipped() {
        let u = UpNext::default();
        let mut sc = yt("s");
        sc.source = SourceName::SoundCloud;
        let mut live = yt("l");
        live.live = true;
        u.remember(&[yt("a"), sc.clone(), yt("b"), live, yt("c")]);
        // Nothing to prepare for a SoundCloud or live successor, nor after a live track…
        assert_eq!(u.after(&yt("a")), None);
        assert_eq!(u.after(&yt("b")), None);
        // …but a YouTube track after a SoundCloud one is.
        assert_eq!(u.after(&sc), Some(Next::YouTube("b".into())));
        assert_eq!(u.len(), 1);
    }

    #[test]
    fn an_isrc_read_later_is_kept() {
        let u = UpNext::default();
        let mut dz = yt("9");
        dz.source = SourceName::Deezer;
        u.remember(&[yt("a"), dz]);
        let Some(Next::Deezer(id, t)) = u.after(&yt("a")) else {
            panic!("no Deezer successor");
        };
        assert_eq!((id.as_str(), t.isrc), ("9", None));
        u.learned_isrc("9", "USRC17607839");
        let Some(Next::Deezer(_, t)) = u.after(&yt("a")) else {
            panic!("no Deezer successor");
        };
        assert_eq!(t.isrc.as_deref(), Some("USRC17607839"));
    }

    #[test]
    fn bounded() {
        let u = UpNext::default();
        let list: Vec<Track> = (0..CAPACITY + 100).map(|i| yt(&i.to_string())).collect();
        u.remember(&list);
        assert_eq!(u.len(), CAPACITY);
        assert_eq!(u.after(&yt("0")), None);
        assert!(u.after(&yt(&(CAPACITY + 50).to_string())).is_some());
        // Reloading the same list many times keeps the bookkeeping bounded.
        for _ in 0..5 {
            u.remember(&list);
        }
        assert_eq!(u.len(), CAPACITY);
        assert!(u.lock().order.len() <= 2 * CAPACITY + list.len());
    }
}
