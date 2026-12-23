//! Per-connection session layer.
//!
//! M3 lands only the synchronous state machine — no TCP (that is M6),
//! no Python bridge (that is M7), no receipt buffer (that is M4).
//! The dispatcher is a pure function that takes an incoming
//! [`Command`] + current [`Session`] and returns the vector of
//! [`Response`] frames to hit the wire.
//!
//! [`receipt`] is the pure parser of one receipt's frames; [`canonical`]
//! turns a parsed receipt, or a command on its own, into the request the
//! gateway's ingress accepts (used by `windows/maria304-mirror`; the
//! dispatcher does not call either yet); [`opcodes`] is the table of all
//! command names both go by.

pub mod canonical;
pub mod dispatcher;
pub mod opcodes;
pub mod receipt;
pub mod state;

pub use dispatcher::{dispatch, Clock, Identity};
pub use state::{OpenReceipt, Session, SessionState};
