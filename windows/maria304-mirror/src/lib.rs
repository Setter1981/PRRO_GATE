//! The gateway side of the Maria-304 parallel run: what 1C sent the real device, recorded by
//! `windows/maria304-tap`, replayed against the local PRRO gateway on a TEST register.
//!
//! `spool` reads the tap's files into connections, `frames` cuts a connection's bytes into
//! frames with the emulator's codec, `ops` groups them into the operations 1C made (each with
//! what the device answered), `run` translates them with `maria304_driver::session::canonical`,
//! sends them and journals the outcome.

pub mod frames;
pub mod ops;
pub mod run;
pub mod spool;
