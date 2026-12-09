//! DAVE: MLS subset, key ratchet, frame encryption and transitions.
//!
//! Plan component: [E] (see `docs/rezaletlink-plan.md`, M2 steps in
//! `docs/rezaletlink-gelistirme.md`). No ready-made MLS/DAVE library is used; davey is only the
//! counterpart in tests.

pub mod crypto;
pub mod dave;
pub mod frame;
pub mod group;
pub mod hpke;
pub mod key_schedule;
pub mod mls;
pub mod protection;
pub mod ratchet;
pub mod session;
pub mod tls;
pub mod tree;
pub mod treekem;
pub mod welcome;

/// The plan letters of the crate.
pub const COMPONENTS: &str = "[E]";
