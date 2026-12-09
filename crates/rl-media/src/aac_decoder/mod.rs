//! AAC decoder (our own code; ISO/IEC 13818-7 / 14496-3): AAC-LC core and SBR (HE-AAC v1).
//! Only the standard tables come from open source: libxaac, Apache-2.0 (see `tables.rs`,
//! `sbr_tables.rs`).

pub mod asc;
pub mod bit;
pub mod huffman;
pub mod imdct;
pub mod lc;
pub mod sbr;
#[allow(clippy::all)]
pub mod sbr_tables;
#[allow(clippy::all)]
pub mod tables;
