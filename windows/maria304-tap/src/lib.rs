//! A recorder in front of a real Maria-304 fiscal register.
//!
//! 1C talks to the register through the vendor's DLL with a connection string. Point that
//! string at the tap (`tcp://127.0.0.1:9104`) and the tap opens ONE connection to the real
//! device for each connection 1C makes, copies the bytes both ways untouched, and hands a copy
//! of every read to a separate thread that appends it to a JSONL spool, one file per local day.
//!
//! The tap sits in the path of a PRODUCTION register, so the rules are:
//!
//! * **byte-transparent** — never re-framed, re-encoded or buffered beyond one read; nothing
//!   is ever sent to the device on the tap's own initiative;
//! * **recording can never slow or break forwarding** — bytes are forwarded first; the copy
//!   goes to a bounded queue with a non-blocking `try_send`; a full queue, a failing disk or a
//!   dead writer only drop records (counted in the heartbeat), never bytes;
//! * **no password reaches the disk** — `UPAS`'s 10 password bytes, the whole `SVSL` payload
//!   and the CRC of either frame are written as `*` in the spool (only there: the device gets
//!   them as they were).
//!
//! The register may also be on a COM port: then the vendor's library is pointed at one end of a
//! pair of virtual ports and the tap relays between the other end and the real port, bytes and
//! control lines, under the same rules ([`serial`]).
//!
//! Modules: [`tap`] (listener, sessions, forwarding), [`serial`] (the serial mode: the relay,
//! the port behind a trait, the Windows port, an in-memory port for tests), [`spool`] (the
//! record queue and the writer thread), [`redact`] (the password scanner), [`heartbeat`] (the
//! status file), [`frames`] (the OFFLINE reader that turns a spool back into Maria frames),
//! [`stop`].

/// Which build this is: `<package version>+<commit>` (`0.1.0+16706dfe`), `.dirty` after it when
/// the tree had changes, `<package version>+unknown` when git could not say (`build.rs`). In
/// the heartbeat's `version`, the spool's `start` event and `--version`.
pub const BUILD_IDENTITY: &str = env!("PRRO_BUILD_IDENTITY");
/// The target triple this build is for (`--version`).
pub const BUILD_TARGET: &str = env!("PRRO_BUILD_TARGET");

pub mod frames;
pub mod heartbeat;
pub mod redact;
pub mod serial;
#[cfg(windows)]
pub mod service_windows;
pub mod spool;
pub mod stop;
pub mod tap;
