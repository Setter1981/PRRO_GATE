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

#[cfg(test)]
mod tests {
    use super::super::tax_answer::{Asked, Raw};
    use super::*;
    use crate::transports::dps::error::DpsError;

    fn asked(reply: Result<CheckAck, DpsError>) -> Asked {
        Asked {
            raw: Raw::of_reply(&reply),
            words: None,
            reply: Some(reply),
        }
    }

    fn check(id: &str, data_sign: &[u8]) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: id.into(),
            id_sign: vec![],
            data_sign: data_sign.to_vec(),
        })
    }

    /// The two helpers judge a check by its content, so it must reach them as it came: its id and
    /// its signed bytes, and the same answer when read back. Where no check came back — "no document
    /// of this register" in both shapes, an error — they are given nothing to judge.
    #[test]
    fn only_a_returned_check_is_handed_on_and_it_is_whole() {
        for (id, data_sign) in [("A1", &[1u8, 2, 3][..]), ("A1", &[]), ("", &[9])] {
            let asked = asked(check(id, data_sign));
            let outcome = asked.as_probe().expect("a check came back");
            let ProbeOutcome::Mismatch {
                actual_id,
                data_sign: handed_on,
            } = &outcome
            else {
                panic!("a returned check is not {outcome:?}");
            };
            assert_eq!(
                (actual_id.as_str(), handed_on.as_slice()),
                (id, data_sign)
            );
            assert_eq!(Raw::from_probe(&outcome), asked.raw);
        }
        for reply in [
            check("", &[]),
            Err(DpsError::NotFound),
            Err(DpsError::Transport("reset".into())),
            Err(DpsError::Decode("bad bytes".into())),
        ] {
            let asked = asked(reply);
            assert!(asked.as_probe().is_none(), "{asked:?}");
        }
    }
}
