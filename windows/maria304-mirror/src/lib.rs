//! The gateway side of the Maria-304 parallel run: what 1C sent the real device, recorded by
//! `windows/maria304-tap`, replayed against the local PRRO gateway on a TEST register.
//!
//! `spool` reads the tap's files into connections, `frames` cuts a connection's bytes into
//! frames with the emulator's codec, `ops` groups them into the operations 1C made (each with
//! what the device answered), `run` translates them with `maria304_driver::session::canonical`,
//! sends them and journals the outcome, `service` does the same as a Windows service.

/// Which build this is: `<package version>+<commit>` (`0.1.0+16706dfe`), `.dirty` after it when
/// the tree had changes, `<package version>+unknown` when git could not say (`build.rs`).
pub const BUILD_IDENTITY: &str = env!("PRRO_BUILD_IDENTITY");
/// The target triple this build is for (`--version`).
pub const BUILD_TARGET: &str = env!("PRRO_BUILD_TARGET");

pub mod frames;
pub mod heartbeat;
pub mod ops;
pub mod run;
pub mod service;
#[cfg(windows)]
pub mod service_windows;
pub mod spool;
