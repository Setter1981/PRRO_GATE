//! Hash function implementations for DSTU fiscal signing.
//!
//! Implements GOST 34.311-95 (default CMS profile) and
//! Kupyna-256/512 (DSTU 7564:2014, auto-detected from certificate).
//!
//! ## Byte-identical parity
//!
//! Output of `gost_34_311_95(data)` must match jkurwa's `gost89.gosthash(data)`
//! for any input. Verified via 21-vector test suite in
//! `tests/vectors/gost3411_jkurwa.json`.
//!
//! Also home to the two block ciphers these hashes are built from or share
//! tables with: GOST 28147-89 and Kalyna (DSTU 7624:2014, 256/256 only — the
//! cipher of newer key containers' PBES2, see `interop::prro::pfx`).

pub mod gost28147;
pub mod gost3411;
pub mod kalyna;
pub mod kupyna;

pub use gost3411::gost_34_311_95;
pub use kupyna::{kupyna_256, kupyna_512, kupyna_kmac_256};
