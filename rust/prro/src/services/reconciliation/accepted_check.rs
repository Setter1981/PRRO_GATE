//! An `Accepted` ruling on a document the offline drain holds is checked with the tax service
//! BEFORE it is stored (bd `PRRO_GATE-frt`, part 2).
//!
//! The operator types the fiscal number of an `Accepted` ruling; stored unchecked, a wrong number
//! wedges the register: the drain's replay of the `SENT` document meets `LASTCHK_ID_MISMATCH`
//! (`KVT2_CONFIRM_STRUCTURAL_DRIFT`), every tick errors, the node stays `GOING_ONLINE` with no
//! reservation left to rule on. So for the held document of a drain stop — an offline document of
//! the register's live `DRAINING` session ([`drain_held`]) — the ruling first asks the tax service
//! the question the drain's replay will ask, compared the way the replay compares
//! ([`kvt2_confirm::ask_lastchk_about`], one function for both), and [`ask`] answers:
//! * [`Verdict::Confirmed`] — the tax service holds the typed number as this document: the ruling
//!   proceeds exactly as before;
//! * [`Verdict::NotConfirmed`] — it answered and does not confirm it: the ruling is refused, one
//!   Warning `ACCEPTED_RULING_NOT_CONFIRMED` row ([`record_not_confirmed`]), nothing else;
//! * [`Verdict::Unavailable`] — it could not be asked (no link, an error answer to the question):
//!   the ruling is refused as "ask later", nothing written (the drain could not go on without the
//!   tax service anyway).
//!
//! Every other `Accepted` ruling (an online document, a register that is not draining) is not
//! asked anything. The caller — `operator_actions::ActionRunner`, the one entrance the command
//! line and the maintenance page share — asks under the register's write lease and OUTSIDE any
//! write transaction (invariant #1), before the ruling's own transaction.
//!
//! [`kvt2_confirm::ask_lastchk_about`]: crate::services::offline_sync::kvt2_confirm::ask_lastchk_about

use sqlx::SqlitePool;

use crate::app::BootError;
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::delivery_reservation::ReservationId;
use crate::services::offline_sync::kvt2_confirm::{
    self, Kvt2ConfirmOutcome, Kvt2ConfirmSource, Kvt2ConfirmStructuralReason,
};
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// The Warning row of a ruling the tax service did not confirm (entity: the reservation).
pub const NOT_CONFIRMED_EVENT: &str = "ACCEPTED_RULING_NOT_CONFIRMED";

/// The held document of a drain stop: the reservation's document, an offline document of the
/// register's live `DRAINING` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainHeld {
    pub document_id: DocumentId,
    pub lnd: i64,
    pub doc_type: String,
}

/// What the tax service says of the typed number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// It holds the typed number as this document (the replay's `Acked`).
    Confirmed,
    /// It answered and does not confirm it; `shown` — its latest document for the register, when
    /// it named one.
    NotConfirmed { shown: Option<String> },
    /// It could not be asked (the replay's `Hold`: no link, an error answer, an unusable one).
    Unavailable { reason: String },
}

/// The reservation's document when it is the held document of a drain stop (an offline
/// document of the register's live `DRAINING` session); `None` for any other ruling. Reads only.
pub async fn drain_held(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> sqlx::Result<Option<DrainHeld>> {
    // The register's live session of a drain hold: DRAINING, or OPEN after an interrupted drain
    // (`held_resolution::DRAIN_HOLD_SESSION_STATES`, the one definition).
    let row: Option<(Vec<u8>, i64, String)> = sqlx::query_as(&format!(
        "SELECT fd.document_id, fd.lnd, fd.doc_type \
         FROM delivery_reservation r \
         JOIN fiscal_documents fd ON fd.document_id = r.document_id \
         JOIN offline_sessions s ON s.offline_session_id = fd.offline_session_id \
         WHERE r.reservation_id = ? AND r.fiscal_number = ? AND fd.fiscal_number = ? \
           AND s.fiscal_number = ? AND s.state IN {}",
        crate::services::reconciliation::held_resolution::drain_hold_session_states_sql()
    ))
    .bind(&reservation_id[..])
    .bind(fiscal_number)
    .bind(fiscal_number)
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    row.map(|(id, lnd, doc_type)| {
        let bytes = <[u8; 16]>::try_from(id.as_slice())
            .map_err(|_| sqlx::Error::Decode("document_id is not 16 bytes".into()))?;
        Ok(DrainHeld {
            document_id: DocumentId::from_bytes(bytes),
            lnd,
            doc_type,
        })
    })
    .transpose()
}

/// Ask the tax service whether it holds `typed` as `held` — the drain replay's own question and
/// comparison ([`kvt2_confirm::ask_lastchk_about`], as `SentReplay`: the state the ruling would
/// leave the document in). No transport row is allocated for the question (the attempt number the
/// replay's classification echoes is never read here). No write; the wire call outside any
/// transaction.
pub async fn ask(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    held: &DrainHeld,
    typed: &str,
) -> Result<Verdict, BootError> {
    let (outcome, _) = kvt2_confirm::ask_lastchk_about(
        pool,
        dps,
        fn_sign,
        fiscal_number,
        held.lnd,
        typed,
        Kvt2ConfirmSource::SentReplay,
        Some(0),
    )
    .await?;
    Ok(match outcome {
        Kvt2ConfirmOutcome::Acked { .. } => Verdict::Confirmed,
        Kvt2ConfirmOutcome::Hold { reason, .. } => Verdict::Unavailable {
            reason: format!("{}: {reason:?}", reason.audit_label()),
        },
        Kvt2ConfirmOutcome::StructuralDrift {
            reason: Kvt2ConfirmStructuralReason::LastChkIdMismatch { observed, .. },
            ..
        } => Verdict::NotConfirmed {
            shown: Some(observed),
        },
        Kvt2ConfirmOutcome::SupersededHold { dps_tip_id, .. } => Verdict::NotConfirmed {
            shown: Some(dps_tip_id),
        },
        // The answer is behind: one of our own older documents. The typed number is a person's
        // word, and a late answer does not confirm it.
        Kvt2ConfirmOutcome::AnswerBehind { dps_tip_id, .. } => Verdict::NotConfirmed {
            shown: Some(dps_tip_id),
        },
        // The tax service named no document (an empty `lastChk`), or any other drift: it does
        // not confirm the number.
        Kvt2ConfirmOutcome::SentNotFoundDowngrade { .. }
        | Kvt2ConfirmOutcome::StructuralDrift { .. } => Verdict::NotConfirmed { shown: None },
    })
}

/// The one Warning row of a ruling the tax service did not confirm.
pub async fn record_not_confirmed(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    held: &DrainHeld,
    typed: &str,
    shown: Option<&str>,
    actor: Option<&str>,
) -> sqlx::Result<()> {
    let reservation_hex = hex_lower(&reservation_id);
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "reservation_id": reservation_hex,
        "document_id": hex_lower(held.document_id.as_bytes()),
        "lnd": held.lnd,
        "doc_type": held.doc_type,
        "typed_fiscal_number": typed,
        "tax_service_last": shown,
    });
    audit_log::append(
        pool,
        "delivery_reservation",
        &reservation_hex,
        NOT_CONFIRMED_EVENT,
        Severity::Warning,
        actor,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}
