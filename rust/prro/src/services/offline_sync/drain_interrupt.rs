//! The interrupted drain (bd `PRRO_GATE-e69`, step 3): while the tax service cannot be asked, a
//! register whose offline backlog was being delivered goes back to selling offline.
//!
//! **The principle.** The register sells offline while the tax service cannot be asked; once it
//! answers, today's rules apply unchanged (heal, or stay stopped for a person).
//!
//! The link drops in the middle of the drain. Without this module nothing returns the register to
//! `OFFLINE` — there is no `GOING_ONLINE → OFFLINE` and no `DRAINING → OPEN` — and every sale is
//! refused (`NODE_GOING_ONLINE`) until the tax service answers again. Yet the outage simply goes
//! on, and offline is what an outage is for. Live facts (the test server, experiments E4 and
//! E19b): an offline session whose delivery broke off goes on — after minutes and after 9.8
//! hours — from the same place, and documents CREATED AFTER the delivery began are accepted into
//! it.
//!
//! ## The move: [`interrupt`]
//!
//! ONE write transaction: the node `GOING_ONLINE → OFFLINE` (a CAS on the mode read), the session
//! `DRAINING → OPEN` when it is `DRAINING` (an edge of `offline_sessions::allowed_transition`),
//! one Warning [`INTERRUPTED_EVENT`] row (the cause, the mode it came from, the session's state).
//! Its conditions, checked in that transaction in this order; a failed one changes nothing and
//! returns its name ([`NotInterrupted::code`]):
//!
//! * I1 `NO_LIVE_SESSION` — the register has a live offline session (`OPEN` or `DRAINING`);
//! * I2 `SESSION_END_MINTED` — the session's END does not exist: no row carries the END's
//!   per-session request id (`backlog_drain::session_end_request_id`), in ANY state. An END minted
//!   and not issued is still the session's END (the drain's END step adopts it, the crash-recovery
//!   finalize runs that step first — bd `PRRO_GATE-y84`, #608 — and never mints a second), and a
//!   terminal one can never be replaced (the request id is unique): after any END row nothing may
//!   follow it in the session;
//! * I3 `MANUAL_RECONCILIATION` — no shift of the register is in manual reconciliation
//!   (`delivery_resume::manual_reconciliation(..).none()`, the one definition);
//! * I4 `RESERVATION_NOT_A_DRAIN_HOLD` / `RESTORED_HOLD` — an unresolved reservation of the
//!   register (the S7-2 fence predicate), if there is one, is the resting transient hold of a
//!   drain (`held_resolution::is_drain_hold`) and not one boot restored around a lost `node_state`
//!   row (NC-03);
//! * I5 `MODE` — the node is `GOING_ONLINE`.
//!
//! Its caller: the drain (`backlog_drain`), when the `lastChk` of a `SENT` / `KVT1` head could
//! not be asked — a transport-level no-answer, NOT an answer that does not show the document yet
//! (that stays `HoldFnDrain` exactly as before) — after what the drain records today (cause
//! [`Cause::LastChkUnreachable`]). It runs under the App reconcile mutex the drain holds; a sale
//! cannot land in between: every sale is refused while the node is `GOING_ONLINE`, and the CAS on
//! the mode read in the move's own `BEGIN IMMEDIATE` decides which side of it a sale's own
//! transaction falls on.
//!
//! The return-online probe brings the register back to `GOING_ONLINE` when the link is back; the
//! drain's own `OPEN → DRAINING` follows and the drain resumes with that document's replay. The
//! documents issued meanwhile chain after the last issued one, as always, and are delivered after
//! the old backlog, in lnd order.
//!
//! Invariant #1: pure SQL — no network, no crypto anywhere here.

use sqlx::SqlitePool;

use crate::db::models::enums::{NodeMode, OfflineSessionState, Severity};
use crate::db::models::ids::OfflineSessionId;
use crate::db::repositories::delivery_reservation::{
    self, ReservationId, HELD_TRANSIENT_HOLD_FROM_WHERE,
};
use crate::db::repositories::fiscal_documents::TransitionOutcome;
use crate::db::repositories::{audit_log, node_state, offline_sessions};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::{DbOfflineSessionId, DbOfflineSessionState};
use crate::services::offline_sync::backlog_drain::session_end_request_id;
use crate::services::reconciliation::delivery_resume::manual_reconciliation;
use crate::services::reconciliation::held_resolution::{is_drain_hold, NC03_RESTORED_EVENT};
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// The Warning row of an interrupt (entity `node_state`, the register).
pub const INTERRUPTED_EVENT: &str = "OFFLINE_DRAIN_INTERRUPTED";

/// Why the drain is interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The drain's `lastChk` of a `SENT` / `KVT1` head could not be asked.
    LastChkUnreachable,
}

impl Cause {
    /// The row's `cause`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LastChkUnreachable => "lastchk_unreachable",
        }
    }
}

/// Why the drain was NOT interrupted — the condition that failed (nothing was changed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotInterrupted {
    /// I1 — the register has no `OPEN` / `DRAINING` offline session.
    NoLiveSession,
    /// I2 — the session's END was minted.
    SessionEndMinted,
    /// I3 — a shift of the register is in manual reconciliation.
    ManualReconciliation,
    /// I4 — an unresolved reservation of the register is not the resting hold of a drain.
    ReservationNotADrainHold,
    /// I4 — the hold is one boot restored around a lost `node_state` row (NC-03).
    RestoredHold,
    /// I5 — the node's mode allows no interrupt.
    Mode { mode: String },
}

impl NotInterrupted {
    /// The condition's stable name.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoLiveSession => "NO_LIVE_SESSION",
            Self::SessionEndMinted => "SESSION_END_MINTED",
            Self::ManualReconciliation => "MANUAL_RECONCILIATION",
            Self::ReservationNotADrainHold => "RESERVATION_NOT_A_DRAIN_HOLD",
            Self::RestoredHold => "RESTORED_HOLD",
            Self::Mode { .. } => "MODE",
        }
    }
}

/// An interrupt that was carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    /// The mode the node came from.
    pub mode_from: NodeMode,
    /// The session's state before (`OPEN` stays `OPEN`, `DRAINING` became `OPEN`).
    pub session_from: OfflineSessionState,
    pub offline_session_id: OfflineSessionId,
}

/// The resting drain hold of `fiscal_number`, inside the caller's transaction: the reservation
/// of the resting TRANSIENT hold (`HELD_TRANSIENT_HOLD_FROM_WHERE`) when it is a drain hold
/// (`held_resolution::is_drain_hold`), with its document's id. `None` for anything else.
async fn resting_drain_hold(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<Option<(ReservationId, Vec<u8>)>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(&format!(
        "SELECT dr.reservation_id, fd.document_id {HELD_TRANSIENT_HOLD_FROM_WHERE} \
         AND dr.fiscal_number = ? LIMIT 1"
    ))
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((reservation, document)) = row else {
        return Ok(None);
    };
    let Ok(reservation_id) = ReservationId::try_from(reservation.as_slice()) else {
        return Ok(None);
    };
    if !is_drain_hold(tx, reservation_id).await? {
        return Ok(None);
    }
    Ok(Some((reservation_id, document)))
}

/// THE interrupt (module docs): I1–I5 in one write transaction, then the moves and the row.
/// `Ok(Err(..))`: the condition that failed, nothing changed.
pub async fn interrupt(
    pool: &SqlitePool,
    fiscal_number: &str,
    cause: Cause,
) -> anyhow::Result<Result<Interrupted, NotInterrupted>> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let fiscal_number = fn_owned.as_str();
            // I1 — a live session (`ux_offline_active` allows one).
            let live: Option<(DbOfflineSessionId, DbOfflineSessionState)> = sqlx::query_as(
                "SELECT offline_session_id, state FROM offline_sessions \
                 WHERE fiscal_number = ? AND state IN ('OPEN', 'DRAINING') LIMIT 1",
            )
            .bind(fiscal_number)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((session, session_state)) = live else {
                return Ok(Err(NotInterrupted::NoLiveSession));
            };
            let (session_id, session_from) = (session.0, session_state.0);
            // I2 — no END row of the session, in any state.
            let end_request_id = session_end_request_id(fiscal_number, session_id);
            let end_minted: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM fiscal_documents WHERE request_id = ?)",
            )
            .bind(end_request_id.as_bytes().as_slice())
            .fetch_one(&mut **tx)
            .await?;
            if end_minted {
                return Ok(Err(NotInterrupted::SessionEndMinted));
            }
            // I3 — no shift in manual reconciliation.
            if !manual_reconciliation(tx, fiscal_number).await?.none() {
                return Ok(Err(NotInterrupted::ManualReconciliation));
            }
            // I4 — an unresolved reservation is the resting hold of a drain, not a restored one.
            let hold = if delivery_reservation::fn_fence_active_tx(tx, fiscal_number).await? {
                let Some((reservation_id, document)) = resting_drain_hold(tx, fiscal_number).await?
                else {
                    return Ok(Err(NotInterrupted::ReservationNotADrainHold));
                };
                let restored: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM audit_log WHERE event_type = ? \
                       AND entity_id = ? \
                       AND json_extract(event_payload_json, '$.restored_reservation_id') = ?)",
                )
                .bind(NC03_RESTORED_EVENT)
                .bind(fiscal_number)
                .bind(hex_lower(&reservation_id))
                .fetch_one(&mut **tx)
                .await?;
                if restored {
                    return Ok(Err(NotInterrupted::RestoredHold));
                }
                Some((reservation_id, document))
            } else {
                None
            };
            // I5 — the mode.
            let Some(node) = node_state::get_tx(tx, fiscal_number).await? else {
                return Ok(Err(NotInterrupted::Mode {
                    mode: "<no node_state row>".to_string(),
                }));
            };
            let mode_from = node.mode;
            if mode_from != NodeMode::GoingOnline {
                return Ok(Err(NotInterrupted::Mode {
                    mode: mode_from.as_str().to_string(),
                }));
            }

            // The moves: the node (a CAS on the mode read), the session when DRAINING.
            let moved = sqlx::query(
                "UPDATE node_state SET mode = 'OFFLINE' WHERE fiscal_number = ? AND mode = ?",
            )
            .bind(fiscal_number)
            .bind(mode_from.as_str())
            .execute(&mut **tx)
            .await?
            .rows_affected();
            anyhow::ensure!(
                moved == 1,
                "drain interrupt: the mode CAS {} -> OFFLINE moved {moved} rows",
                mode_from.as_str()
            );
            if session_from == OfflineSessionState::Draining {
                let outcome = offline_sessions::transition_state(
                    tx,
                    session_id,
                    OfflineSessionState::Draining,
                    OfflineSessionState::Open,
                    None,
                )
                .await?;
                anyhow::ensure!(
                    outcome == TransitionOutcome::Applied,
                    "drain interrupt: the session CAS DRAINING -> OPEN produced {outcome:?}"
                );
            }
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "cause": cause.as_str(),
                "mode_from": mode_from.as_str(),
                "mode_to": NodeMode::Offline.as_str(),
                "offline_session_id": hex_lower(session_id.as_bytes()),
                "session_from": session_from.as_str(),
                "held_reservation_id": hold.as_ref().map(|(r, _)| hex_lower(r)),
                "held_document_id": hold.as_ref().map(|(_, d)| hex_lower(d)),
            });
            audit_log::append_tx(
                tx,
                "node_state",
                fiscal_number,
                INTERRUPTED_EVENT,
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<_, anyhow::Error>(Ok(Interrupted {
                mode_from,
                session_from,
                offline_session_id: session_id,
            }))
        })
    })
    .await
}
