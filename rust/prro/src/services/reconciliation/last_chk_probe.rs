//! [`ProbeOutcome`] — the older type of a `lastChk` answer.
//!
//! Nobody asks through it any more: the question is [`super::tax_answer::ask_whole`]'s, and what an
//! answer means is said by [`super::tax_answer::read`] alone. The type stays as the argument of the
//! two helpers that judge a check by its content (`boot_phase::held_by_newer_chain_check`,
//! `offline_code_replenish::settle_with_latest_check`), which get it from
//! [`super::tax_answer::Asked::as_probe`]; [`super::tax_answer::Raw::from_probe`] reads it back.

use crate::services::write_path::error_routing::RetryClass;
use crate::transports::dps::dto::CheckAck;

/// A `lastChk` answer by its shape.
#[derive(Debug)]
pub enum ProbeOutcome {
    /// A check under the expected id.
    Match { ack: CheckAck },

    /// A check under another id.
    ///
    /// `data_sign` is the returned check's `ack.data_sign` (the signed check as DPS holds
    /// it, an ATTACHED CMS).
    Mismatch {
        actual_id: String,
        data_sign: Vec<u8>,
    },

    /// `DpsError::NotFound`.
    NotFound,

    /// `DpsError::Transport`.
    TransportRetry { reason: String },

    /// `DpsError::Decode` — protocol drift.
    DecodeEscalate { reason: String },

    /// Every other `DpsError`: `dps_error` is its text; `class` is the write path's own class of the
    /// same error (`error_routing::route_dps_error`), `TransientRetry` for one that settles nothing —
    /// an error status of the call, the service's `-3` / `-4`.
    Unexpected {
        dps_error: String,
        class: RetryClass,
    },
}
