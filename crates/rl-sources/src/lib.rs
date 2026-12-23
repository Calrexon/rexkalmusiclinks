//! Spotify → YouTube matching (plan component [L], see `docs/rezaletlink-plan.md`) and the
//! SoundCloud source.
//!
//! - [`soundcloud`]: `scsearch:` and soundcloud.com track / set URLs, and the HLS stream of a
//!   track (the web player's public `client_id`, no API key).
//!
//! The subset of LavaSrc's Spotify source that the bot uses:
//! - [`identifier`]: `spsearch:`, `open.spotify.com/...` and `spotify:track:...` identifiers;
//! - [`spotify`]: Spotify Web API client (client credentials token, search, track, album,
//!   playlist, artist's top tracks); with no account (`spotify_web`) the same links are read
//!   from Spotify's public embed pages, and search uses the anonymous web player's token;
//! - [`parse`]: source-independent track/playlist structures from the API JSON;
//! - [`matching`]: the YouTube video for a Spotify track (LavaSrc provider order:
//!   `ytsearch:"ISRC"`, then `ytsearch:title artist`; the duration check is our addition).
//!
//! The secret key and tokens are never written to any log, error message or `Debug` output.

use std::future::Future;
use std::pin::Pin;

pub mod applemusic;
pub mod bandcamp;
mod cache;
pub mod deezer;
pub mod encoding;
pub mod fake;
pub mod identifier;
pub mod lyrics;
pub mod matching;
pub mod parse;
pub mod soundcloud;
pub mod sponsorblock;
pub mod spotify;
pub mod transport;
pub mod twitch;

pub use applemusic::{AppleError, AppleList, AppleMusic, AppleTrack};
pub use bandcamp::{Bandcamp, BandcampAlbum, BandcampError, BandcampTrack};
/// Entries currently held by all source result caches (diagnostics).
pub use cache::entries as cache_entries;
pub use deezer::{Deezer, DeezerError, DeezerPlaylist, DeezerTrack};
pub use identifier::{Target, identify};
pub use lyrics::{Lyrics, LyricsClient, LyricsLine, LyricsQuery};
pub use matching::{MatchQuery, MatchRequest, Matcher, Searcher};
pub use parse::{PlaylistKind, SpotifyPlaylist, SpotifyTrack};
pub use soundcloud::{SoundCloud, SoundCloudError, SoundCloudPlaylist, SoundCloudTrack};
pub use sponsorblock::SponsorBlock;
pub use spotify::{EDITORIAL_MESSAGE, Spotify, SpotifyError};
pub use twitch::{Twitch, TwitchError, TwitchStream};

/// Plan letters of the crate.
pub const COMPONENTS: &str = "[L]";

/// Boxed future (for trait objects).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
