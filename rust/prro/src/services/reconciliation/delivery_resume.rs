//! "Resume delivery" — the way out of an offline drain's stop after the operator's `Accepted`
//! ruling on its held document (bd `PRRO_GATE-frt`, operator decision 2026-12-21).
//!
//! The drain sends a register's offline backlog in order. A DEFINITE refusal stops the register:
//! every not-closed shift goes to `REQUIRES_MANUAL_RECONCILIATION` (the current one by edge
//! 6 / 14 / 15, every detached one by edge 14 — `backlog_drain::escalate_fn_to_manual_recon`, one
//! Critical `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL` row per shift), the held document stays
//! `SENDING` with a `PENDING_APPLY` reservation, the node `STOP_MODE`, the session `DRAINING`.
//! After the `Accepted` ruling the document is `SENT`, the reservation `APPLIED`, the node
//! `GOING_ONLINE` — but no whitelist edge leaves manual reconciliation and the drain does nothing
//! while a shift of the register rests there. This operation returns the shifts to the states
//! they had before the stop, and NOTHING else changes: the next drain tick carries on by itself
//! (its replay of the `SENT` document asks the tax service's `lastChk`; if that does not agree,
//! the drain's own existing mechanism halts it again — the operation may be repeated).
//!
//! [`check`] — pure reads, D1 first, then D2–D7, each refusal a [`ResumeRefused`] with a stable
//! code and a sentence that says what to do:
//! * D1 `NOTHING_TO_RESUME` — no shift of the register in manual reconciliation (the
//!   projection, the current shift row, a detached row);
//! * D2 `NOT_A_DRAIN_STOP` — the register's one live offline session is not `DRAINING`;
//! * D3 `NODE_MODE` — the node is not `GOING_ONLINE`;
//! * D4 `DELIVERY_PENDING` — a reservation in flight or awaiting the ruling (the shift release's
//!   P3, [`shift_release::delivery_pending`]);
//! * D5 `DOCUMENT_NOT_DELIVERABLE` — a document of the session (or the session's END, found by
//!   its per-session request id: its row carries no session) is neither `ACK` nor in the drain's
//!   own cohort ([`fiscal_documents::list_drain_candidates_for_fn_ordered_by_lnd`] — the one list
//!   of the states the drain carries on from; the END, an online issuance, is never in it) nor
//!   `ABORTED` (never issued, passed over by the drain — `PASSED_OVER`), or was ruled out by a
//!   `NotAcceptedOffline` ruling (`chain_superseded_at`);
//! * D6 `SHIFT_NOT_RESTORABLE` — for every shift in manual reconciliation the state before the
//!   stop is DERIVED from the ledger and must be derivable: a detached shift →
//!   `CLOSING_LOCAL_PENDING_DRAIN` (exactly one live closing document, a document of the draining
//!   session); the current shift (projection and row both in manual reconciliation) →
//!   `CLOSING_LOCAL_PENDING_DRAIN` (the same, for its closing document), else
//!   `OPENED_LOCAL_PENDING_DRAIN` (its one live `SHIFT_OPEN` a document of the draining session),
//!   else `OPENED` (that `SHIFT_OPEN` `ACK` with a server number); anything else is refused;
//! * D7 `STOP_EVIDENCE_MISMATCH` — the newest Critical `shift` row of each such shift is the
//!   drain's stop ([`DRAIN_STOP_EVENT`]) and recorded the derived state (`current_shift_state`,
//!   the state BEFORE the stop). The ledger drives the move; the journal only cross-checks it.
//!
//! [`resume_delivery`] (an explicit call: `prro admin resume-delivery`, the maintenance page)
//! and [`resume_after_ruling`] (the post-step of `admin::resolve_operator_pending_by` once an
//! `Accepted` ruling committed; D1 there is a quiet no-op) are ONE implementation: the checks on
//! a pool connection, then ONE `with_immediate` that repeats every check and applies — the
//! current shift to its derived state, row and projection
//! ([`transition::resume_current_shift_after_stop`], operator-only seam #4), then every detached
//! shift, oldest first, back to `CLOSING_LOCAL_PENDING_DRAIN`
//! ([`transition::release_detached_shift_from_manual_reconciliation`], the row only), and one
//! Critical `DELIVERY_RESUMED_AFTER_STOP` row (entity: the register). Not the node mode, not the
//! session, not a document, not the chain seed, not a reservation. A refusal writes one Warning
//! `DELIVERY_RESUME_REFUSED` row and nothing else (D1 on the automatic call: nothing at all).
//!
//! Invariant #1: pure SQL — no network, no crypto, no call to the tax service anywhere here.
//! Invariant #2: the caller holds the register's write lease.
//!
//! [`DRAIN_STOP_EVENT`]: crate::services::offline_sync::backlog_drain::DRAIN_STOP_EVENT

use std::collections::HashSet;

use sqlx::{SqliteConnection, SqlitePool};

use super::shift_release;
use crate::db::models::enums::{Severity, ShiftState};
use crate::db::models::ids::{OfflineSessionId, ShiftId};
use crate::db::repositories::shifts::{self, TransitionOutcome};
use crate::db::repositories::{audit_log, fiscal_documents};
use crate::db::tx::with_immediate;
use crate::db::types::{DbOfflineSessionId, DbShiftId};
use crate::services::offline_sync::backlog_drain::{self, DRAIN_STOP_EVENT};
use crate::services::shift::transition;
use crate::services::time_budget::Clock;
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// The Critical row of a resume (entity `node_state`, the register).
pub const RESUMED_EVENT: &str = "DELIVERY_RESUMED_AFTER_STOP";
/// The Warning row of a refusal (entity `node_state`, the register).
pub const REFUSED_EVENT: &str = "DELIVERY_RESUME_REFUSED";

const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";

/// D5's one never-issued terminal a document of the session can rest in that the drain simply
/// passes over (it is not in the cohort and blocks nothing after it): `ABORTED`. An offline
/// document is bound to its session (`offline_session_id`, its code consumed) in `stage_sign`'s
/// pin transaction, BEFORE it is built and signed; a sign that then fails aborts it —
/// `abort_deterministic_defect` (a tax-summary defect of a sale or a return) or
/// `inline::terminalise_inbox` (any refused request's dangling PREPARED / SIGNED document) —
/// and it was never issued. The other two never-issued terminals stay refused: `REJECTED` cannot
/// rest on a session document (every session document is offline-origin — the stamp sets
/// `offline_session_id` with `offline_fiscal_no` — and a definite refusal of an offline-origin
/// document is held for the operator, whose `not-accepted` ruling is refused for that origin);
/// `CANCELLED` is written only by a `NotAcceptedOffline` ruling's cohort cleanup, i.e. the
/// rollback path.
const PASSED_OVER: &str = "ABORTED";

const CLOSING_TYPES: &str = "('Z_REPORT','SHIFT_CLOSE')";
const OPENING_TYPES: &str = "('SHIFT_OPEN')";

/// Why delivery was not resumed — one per precondition, each with a stable [`code`](Self::code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeRefused {
    /// D1 — no shift of the register is in manual reconciliation.
    NothingToResume,
    /// D2 — the register has no offline session in `DRAINING`.
    NotADrainStop { observed: String },
    /// D3 — the node is not `GOING_ONLINE`.
    NodeMode { mode: String },
    /// D4 — a delivery reservation is in flight or awaits the operator's ruling.
    DeliveryPending,
    /// D5 — a document of the session is in a state the drain cannot carry on from.
    DocumentNotDeliverable {
        lnd: i64,
        doc_type: String,
        state: String,
        ruled_out: bool,
    },
    /// D6 — the state a shift had before the stop cannot be derived from the ledger.
    ShiftNotRestorable {
        shift_id: String,
        detached: bool,
        why: String,
    },
    /// D7 — the journal's record of the stop does not agree with the derived state.
    StopEvidenceMismatch {
        shift_id: String,
        derived: String,
        recorded: String,
    },
}

impl ResumeRefused {
    /// The stable refusal code (the `DELIVERY_RESUME_REFUSED` row's `code`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NothingToResume => "DELIVERY_RESUME_NOTHING_TO_RESUME",
            Self::NotADrainStop { .. } => "DELIVERY_RESUME_NOT_A_DRAIN_STOP",
            Self::NodeMode { .. } => "DELIVERY_RESUME_NODE_MODE",
            Self::DeliveryPending => "DELIVERY_RESUME_DELIVERY_PENDING",
            Self::DocumentNotDeliverable { .. } => "DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE",
            Self::ShiftNotRestorable { .. } => "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE",
            Self::StopEvidenceMismatch { .. } => "DELIVERY_RESUME_STOP_EVIDENCE_MISMATCH",
        }
    }

    /// What the operator reads: one sentence, and what to do.
    pub fn message(&self) -> String {
        match self {
            Self::NothingToResume => "no shift of the register is in manual reconciliation — \
                 there is no stopped delivery to resume"
                .to_string(),
            Self::NotADrainStop { observed } => format!(
                "the register has no offline session being delivered ({observed}) — this stop was \
                 not made by the offline drain, so delivery is not resumed here; contact support"
            ),
            Self::NodeMode { mode } => format!(
                "the register is {mode}, not GOING_ONLINE — rule on the held document first \
                 (resolve-operator-pending), or lift the block, then resume delivery"
            ),
            Self::DeliveryPending => "a delivery reservation is open or awaits the operator's \
                 ruling — run resolve-operator-pending first"
                .to_string(),
            Self::DocumentNotDeliverable {
                lnd,
                doc_type,
                state,
                ruled_out,
            } => format!(
                "document lnd {lnd} ({doc_type}, {state}{}) of the offline session is not one \
                 the drain can carry on from — delivery is not resumed; contact support",
                if *ruled_out {
                    ", ruled out by a not-accepted-offline ruling"
                } else {
                    ""
                }
            ),
            Self::ShiftNotRestorable {
                shift_id,
                detached,
                why,
            } => format!(
                "the state the {}shift {shift_id} had before the stop cannot be derived from its \
                 documents ({why}) — delivery is not resumed; contact support",
                if *detached { "detached " } else { "" }
            ),
            Self::StopEvidenceMismatch {
                shift_id,
                derived,
                recorded,
            } => format!(
                "shift {shift_id}: its documents say it was {derived} before the stop, but the \
                 journal shows {recorded} — delivery is not resumed; contact support"
            ),
        }
    }
}

/// Delivery was not resumed: refused by a precondition, or a database / internal fault (the
/// transaction, if reached, rolled back).
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    #[error("delivery resume refused ({}): {}", .0.code(), .0.message())]
    Refused(ResumeRefused),
    #[error("delivery resume: {0}")]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for ResumeError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

/// One shift a resume returns, in the order it is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftToRestore {
    pub shift_id: ShiftId,
    /// Not the register's current shift (`shifts::detached_for_fn`).
    pub detached: bool,
    /// The state before the stop, derived from the ledger.
    pub to: ShiftState,
}

/// What [`check`] established — what the transaction applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The register's draining offline session.
    pub offline_session_id: OfflineSessionId,
    /// The current shift first (when it is in manual reconciliation), then every detached
    /// shift in manual reconciliation, oldest first.
    pub shifts: Vec<ShiftToRestore>,
    /// The documents of the session the drain still has to deliver (its cohort).
    pub documents_to_deliver: usize,
}

/// A shift a resume returned (the audit row's and the command line's words).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RestoredShift {
    pub shift_id: String,
    pub detached: bool,
    pub to: &'static str,
}

/// A resume that was carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resumed {
    pub fiscal_number: String,
    pub offline_session_id: String,
    pub shifts: Vec<RestoredShift>,
    pub documents_to_deliver: usize,
}

impl Resumed {
    /// What the command line prints for it — `prro admin resume-delivery`, and the ruling's
    /// post-step under `prro admin resolve-operator-pending`.
    pub fn report_line(&self) -> String {
        let shifts: Vec<String> = self
            .shifts
            .iter()
            .map(|s| {
                format!(
                    "{}:{}{}",
                    s.shift_id,
                    s.to,
                    if s.detached { "(detached)" } else { "" }
                )
            })
            .collect();
        format!(
            "ADMIN_RESUME_DELIVERY OK fiscal_number={} offline_session_id={} shifts={} \
             documents_to_deliver={}",
            self.fiscal_number,
            self.offline_session_id,
            shifts.join(","),
            self.documents_to_deliver
        )
    }
}

/// What the ruling's post-step did (`admin::ResolveOutcome::delivery_resume`); `None` there —
/// nothing to resume (D1), or not an `Accepted` ruling.
#[derive(Debug)]
pub enum DeliveryResumeOutcome {
    Resumed(Resumed),
    Refused(ResumeRefused),
    /// A database / internal fault: the ruling stands; resume with `prro admin resume-delivery`.
    Failed(String),
}

/// `node_state` columns the checks read: mode, shift state, current shift id.
type NodeRow = (String, String, Option<Vec<u8>>);

/// A document of the session: id, lnd, type, state, ruled out (`chain_superseded_at`).
type SessionDocRow = (Vec<u8>, i64, String, String, bool);

/// A live document of a shift: its offline session, state, server number.
type LiveDocRow = (Option<Vec<u8>>, String, Option<String>);

/// D1's reads: the register's node row, its current shift and that shift's row, and whether a
/// shift of the register is in manual reconciliation — the projection, the current shift's row,
/// or a detached row ([`ManualReconciliation::none`]). Shared, as the one definition of that fact,
/// with the held resolver (slice E2, `held_resolution::is_drain_hold`: a drain stop that sent a
/// shift to manual reconciliation leaves its hold to the operator).
pub(crate) struct ManualReconciliation {
    node: Option<NodeRow>,
    current: Option<ShiftId>,
    current_row: Option<String>,
    projection_rmr: bool,
    current_rmr: bool,
    detached: Vec<ShiftId>,
}

impl ManualReconciliation {
    /// No shift of the register is in manual reconciliation (D1's `NOTHING_TO_RESUME`).
    pub(crate) fn none(&self) -> bool {
        !self.current_rmr && self.detached.is_empty()
    }
}

/// [`ManualReconciliation`] of `fiscal_number`, on one connection. Reads only.
pub(crate) async fn manual_reconciliation(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<ManualReconciliation> {
    let node: Option<NodeRow> = sqlx::query_as(
        "SELECT mode, shift_state, current_shift_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let current = node
        .as_ref()
        .and_then(|(_, _, c)| c.as_deref())
        .and_then(|b| <[u8; 16]>::try_from(b).ok())
        .map(ShiftId::from_bytes);
    let current_row: Option<String> = match current {
        Some(id) => {
            sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ? AND fiscal_number = ?")
                .bind(DbShiftId(id))
                .bind(fiscal_number)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let projection_rmr = node.as_ref().is_some_and(|(_, state, _)| state == RMR);
    let current_rmr = projection_rmr || current_row.as_deref() == Some(RMR);
    let detached: Vec<ShiftId> = shifts::detached_for_fn(&mut *conn, fiscal_number)
        .await?
        .into_iter()
        .filter(|row| row.state == ShiftState::RequiresManualReconciliation)
        .map(|row| row.shift_id)
        .collect();
    Ok(ManualReconciliation {
        node,
        current,
        current_row,
        projection_rmr,
        current_rmr,
        detached,
    })
}

/// D1–D7 (module docs), in that order, on one connection — a pool connection before the
/// transaction, the write transaction's connection inside it. Reads only.
pub async fn check(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Result<Plan, ResumeRefused>> {
    // D1 — a shift of the register in manual reconciliation: the projection, the current
    // shift's row, or a detached row.
    let reads = manual_reconciliation(&mut *conn, fiscal_number).await?;
    if reads.none() {
        return Ok(Err(ResumeRefused::NothingToResume));
    }
    let ManualReconciliation {
        node,
        current,
        current_row,
        projection_rmr,
        current_rmr,
        detached,
    } = reads;

    // D2 — the register's one live offline session is DRAINING (`ux_offline_active` allows one).
    let sessions: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(&mut *conn)
    .await?;
    let session_id = match sessions.as_slice() {
        [(id, state)] if state == "DRAINING" => {
            let bytes = <[u8; 16]>::try_from(id.as_slice())
                .map_err(|_| sqlx::Error::Decode("offline_session_id is not 16 bytes".into()))?;
            OfflineSessionId::from_bytes(bytes)
        }
        [] => {
            return Ok(Err(ResumeRefused::NotADrainStop {
                observed: "no live offline session".into(),
            }))
        }
        [(_, state)] => {
            return Ok(Err(ResumeRefused::NotADrainStop {
                observed: format!("the live offline session is {state}"),
            }))
        }
        many => {
            return Ok(Err(ResumeRefused::NotADrainStop {
                observed: format!("{} live offline sessions", many.len()),
            }))
        }
    };

    // D3 — the held document is ruled: the node GOING_ONLINE.
    let mode = node
        .as_ref()
        .map(|(mode, _, _)| mode.clone())
        .unwrap_or_else(|| "without a node_state row".to_string());
    if mode != "GOING_ONLINE" {
        return Ok(Err(ResumeRefused::NodeMode { mode }));
    }

    // D4 — no reservation in flight or awaiting the ruling.
    if shift_release::delivery_pending(&mut *conn, fiscal_number).await? {
        return Ok(Err(ResumeRefused::DeliveryPending));
    }

    // D5 — every document of the session is ACK, in the drain's own cohort, or never issued and
    // passed over by the drain (`PASSED_OVER`), and none was ruled out.
    let cohort: HashSet<Vec<u8>> = fiscal_documents::list_drain_candidates_for_fn_ordered_by_lnd(
        &mut *conn,
        fiscal_number,
        session_id,
    )
    .await?
    .into_iter()
    .map(|doc| doc.document_id.as_bytes().to_vec())
    .collect();
    // ordering-justified: `lnd` is unique per register (`ux_fd_fn_lnd`) — a total order.
    let docs: Vec<SessionDocRow> = sqlx::query_as(
        "SELECT document_id, lnd, doc_type, state, chain_superseded_at IS NOT NULL \
         FROM fiscal_documents WHERE offline_session_id = ? ORDER BY lnd",
    )
    .bind(DbOfflineSessionId(session_id))
    .fetch_all(&mut *conn)
    .await?;
    for (document_id, lnd, doc_type, state, ruled_out) in docs {
        if ruled_out || !(state == "ACK" || state == PASSED_OVER || cohort.contains(&document_id)) {
            return Ok(Err(ResumeRefused::DocumentNotDeliverable {
                lnd,
                doc_type,
                state,
                ruled_out,
            }));
        }
    }
    // …and the session's END, which its row does not bind to the session (an online issuance,
    // `offline_session_id` NULL): found as the drain finds it, by its per-session request id. It
    // is never in the cohort, so by the same rule only `ACK` passes — a refused or held END must
    // not be resumed over (the crash-recovery finalize would close the session without it).
    let end_request_id = backlog_drain::session_end_request_id(fiscal_number, session_id);
    let end: Option<(i64, String, String)> =
        sqlx::query_as("SELECT lnd, doc_type, state FROM fiscal_documents WHERE request_id = ?")
            .bind(end_request_id.as_bytes().as_slice())
            .fetch_optional(&mut *conn)
            .await?;
    if let Some((lnd, doc_type, state)) = end.filter(|(_, _, state)| state != "ACK") {
        return Ok(Err(ResumeRefused::DocumentNotDeliverable {
            lnd,
            doc_type,
            state,
            ruled_out: false,
        }));
    }

    // D6 — the state before the stop, derived for every shift in manual reconciliation: the
    // current shift first, then the detached ones, oldest first.
    let mut plan = Vec::new();
    if current_rmr {
        let row_rmr = current_row.as_deref() == Some(RMR);
        let Some(shift_id) = current.filter(|_| projection_rmr && row_rmr) else {
            return Ok(Err(ResumeRefused::ShiftNotRestorable {
                shift_id: current
                    .map(|id| hex_lower(id.as_bytes()))
                    .unwrap_or_else(|| "none".into()),
                detached: false,
                why: format!(
                    "the register's projection is {} and its current shift row {}",
                    node.as_ref()
                        .map_or("missing", |(_, state, _)| state.as_str()),
                    current_row.as_deref().unwrap_or("missing")
                ),
            }));
        };
        match derive_current(conn, fiscal_number, shift_id, session_id).await? {
            Ok(to) => plan.push(ShiftToRestore {
                shift_id,
                detached: false,
                to,
            }),
            Err(why) => {
                return Ok(Err(ResumeRefused::ShiftNotRestorable {
                    shift_id: hex_lower(shift_id.as_bytes()),
                    detached: false,
                    why,
                }))
            }
        }
    }
    for shift_id in detached {
        match closing_state(conn, fiscal_number, shift_id, session_id).await? {
            Some(Ok(to)) => plan.push(ShiftToRestore {
                shift_id,
                detached: true,
                to,
            }),
            Some(Err(why)) => {
                return Ok(Err(ResumeRefused::ShiftNotRestorable {
                    shift_id: hex_lower(shift_id.as_bytes()),
                    detached: true,
                    why,
                }))
            }
            None => {
                return Ok(Err(ResumeRefused::ShiftNotRestorable {
                    shift_id: hex_lower(shift_id.as_bytes()),
                    detached: true,
                    why: "it has no live closing document (Z_REPORT / SHIFT_CLOSE)".into(),
                }))
            }
        }
    }

    // D7 — the drain's stop recorded exactly that state for each.
    for shift in &plan {
        if let Err(refusal) = stop_evidence(conn, shift.shift_id, shift.to).await? {
            return Ok(Err(refusal));
        }
    }

    Ok(Ok(Plan {
        offline_session_id: session_id,
        shifts: plan,
        documents_to_deliver: cohort.len(),
    }))
}

/// The live (not `ABORTED` / `REJECTED` / `CANCELLED`) documents of `doc_types` bound to
/// `shift_id`, by lnd.
async fn live_docs(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    doc_types: &str,
) -> sqlx::Result<Vec<LiveDocRow>> {
    // ordering-justified: `lnd` is unique per register — a total order.
    sqlx::query_as(&format!(
        "SELECT offline_session_id, state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? AND doc_type IN {doc_types} \
           AND state NOT IN ('ABORTED','REJECTED','CANCELLED') \
         ORDER BY lnd"
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_all(&mut *conn)
    .await
}

/// A shift closing in the drain: `None` — no live closing document; `Some(Ok(CLPD))` — exactly
/// one, a document of the draining session; `Some(Err(why))` otherwise.
async fn closing_state(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    session_id: OfflineSessionId,
) -> sqlx::Result<Option<Result<ShiftState, String>>> {
    let closing = live_docs(conn, fiscal_number, shift_id, CLOSING_TYPES).await?;
    Ok(match closing.as_slice() {
        [] => None,
        [(Some(session), _, _)] if session.as_slice() == session_id.as_bytes().as_slice() => {
            Some(Ok(ShiftState::ClosingLocalPendingDrain))
        }
        [(_, state, _)] => Some(Err(format!(
            "its closing document ({state}) is not a document of the draining offline session"
        ))),
        many => Some(Err(format!("it has {} live closing documents", many.len()))),
    })
}

/// The current shift's state before the stop (D6).
async fn derive_current(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    session_id: OfflineSessionId,
) -> sqlx::Result<Result<ShiftState, String>> {
    if let Some(closing) = closing_state(conn, fiscal_number, shift_id, session_id).await? {
        return Ok(closing);
    }
    let opens = live_docs(conn, fiscal_number, shift_id, OPENING_TYPES).await?;
    Ok(match opens.as_slice() {
        [(Some(session), _, _)] if session.as_slice() == session_id.as_bytes().as_slice() => {
            Ok(ShiftState::OpenedLocalPendingDrain)
        }
        [(_, state, server_fiscal_no)]
            if state == "ACK" && server_fiscal_no.as_deref().is_some_and(|s| !s.is_empty()) =>
        {
            Ok(ShiftState::Opened)
        }
        [(_, state, _)] => Err(format!(
            "its SHIFT_OPEN ({state}) is neither a document of the draining offline session nor \
             accepted by the tax service"
        )),
        [] => Err("it has no live SHIFT_OPEN".into()),
        many => Err(format!("it has {} live SHIFT_OPEN documents", many.len())),
    })
}

/// D7: the newest Critical row about the shift is the drain's stop and recorded `derived` as the
/// state before it.
async fn stop_evidence(
    conn: &mut SqliteConnection,
    shift_id: ShiftId,
    derived: ShiftState,
) -> sqlx::Result<Result<(), ResumeRefused>> {
    let shift_hex = hex_lower(shift_id.as_bytes());
    // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` — unique
    // and monotonic, a total order on its own.
    let newest: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, event_payload_json FROM audit_log \
         WHERE entity_type = 'shift' AND entity_id = ? AND severity = 'CRITICAL' \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(&shift_hex)
    .fetch_optional(&mut *conn)
    .await?;
    let recorded = match newest {
        None => "no record of a stop".to_string(),
        Some((event, _)) if event != DRAIN_STOP_EVENT => {
            format!("{event} as its newest critical entry, not the drain's stop")
        }
        Some((_, payload)) => {
            let before = payload
                .and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok())
                .and_then(|v| v["current_shift_state"].as_str().map(str::to_string));
            match before {
                Some(state) if state == derived.as_str() => return Ok(Ok(())),
                Some(state) => format!("the drain's stop recorded {state}"),
                None => "the drain's stop without the state before it".to_string(),
            }
        }
    };
    Ok(Err(ResumeRefused::StopEvidenceMismatch {
        shift_id: shift_hex,
        derived: derived.as_str().to_string(),
        recorded,
    }))
}

/// Which entrance asked: an explicit call (every refusal recorded) or the ruling's post-step
/// (D1 quiet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Explicit,
    AfterRuling,
}

/// D1 on the ruling's post-step is no refusal: nothing is recorded.
fn quiet(call: Call, refusal: &ResumeRefused) -> bool {
    call == Call::AfterRuling && *refusal == ResumeRefused::NothingToResume
}

fn refusal_payload(fiscal_number: &str, refusal: &ResumeRefused) -> serde_json::Value {
    serde_json::json!({
        "fiscal_number": fiscal_number,
        "code": refusal.code(),
        "message": refusal.message(),
    })
}

/// "Resume delivery" asked explicitly — `prro admin resume-delivery`, the maintenance page. The
/// caller holds the register's write lease. `Err(Refused)` — refused, a Warning
/// `DELIVERY_RESUME_REFUSED` row written (D1 too), nothing else changed; `Err(Internal)` — a
/// database fault, the transaction (if reached) rolled back.
pub async fn resume_delivery(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn Clock,
) -> Result<Resumed, ResumeError> {
    match run(pool, fiscal_number, actor, clock, Call::Explicit).await? {
        Some(resumed) => Ok(resumed),
        // An explicit call is never quiet: `run` returns `Some` or a refusal.
        None => Err(ResumeError::Refused(ResumeRefused::NothingToResume)),
    }
}

/// "Resume delivery" as the post-step of an `Accepted` ruling that committed
/// (`admin::resolve_operator_pending_by`): the same as [`resume_delivery`], except that D1 —
/// no shift in manual reconciliation, e.g. a lost answer, which never escalates a shift — is a
/// quiet `Ok(None)` with no row. The caller holds the register's write lease.
pub async fn resume_after_ruling(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn Clock,
) -> Result<Option<Resumed>, ResumeError> {
    run(pool, fiscal_number, actor, clock, Call::AfterRuling).await
}

/// The one implementation behind both entrances (module docs).
async fn run(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn Clock,
    call: Call,
) -> Result<Option<Resumed>, ResumeError> {
    // (1) The read-only checks.
    let checked = {
        let mut conn = pool.acquire().await?;
        check(&mut conn, fiscal_number).await?
    };
    if let Err(refusal) = checked {
        if quiet(call, &refusal) {
            return Ok(None);
        }
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            REFUSED_EVENT,
            Severity::Warning,
            actor,
            Some(&refusal_payload(fiscal_number, &refusal).to_string()),
        )
        .await?;
        return Err(ResumeError::Refused(refusal));
    }

    // (2) ONE transaction: every check again, then the shifts and the row.
    let fn_owned = fiscal_number.to_string();
    let actor_owned = actor.map(str::to_string);
    let at = clock.now_utc().to_rfc3339();
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let plan = match check(tx, &fn_owned).await? {
                Ok(plan) => plan,
                Err(refusal) => {
                    if !quiet(call, &refusal) {
                        audit_log::append_tx(
                            tx,
                            "node_state",
                            &fn_owned,
                            REFUSED_EVENT,
                            Severity::Warning,
                            actor_owned.as_deref(),
                            Some(&refusal_payload(&fn_owned, &refusal).to_string()),
                        )
                        .await?;
                    }
                    return Ok(Err(refusal));
                }
            };
            let mut restored = Vec::with_capacity(plan.shifts.len());
            for shift in &plan.shifts {
                let moved = if shift.detached {
                    transition::release_detached_shift_from_manual_reconciliation(
                        tx,
                        &fn_owned,
                        shift.shift_id,
                    )
                    .await?
                } else {
                    transition::resume_current_shift_after_stop(
                        tx,
                        &fn_owned,
                        shift.shift_id,
                        shift.to,
                    )
                    .await?
                };
                anyhow::ensure!(
                    moved == TransitionOutcome::Applied,
                    "delivery resume: shift {} moved while delivery was resumed ({moved:?}) — \
                     nothing was changed",
                    hex_lower(shift.shift_id.as_bytes())
                );
                restored.push(RestoredShift {
                    shift_id: hex_lower(shift.shift_id.as_bytes()),
                    detached: shift.detached,
                    to: shift.to.as_str(),
                });
            }
            let session_hex = hex_lower(plan.offline_session_id.as_bytes());
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "actor": actor_owned,
                "offline_session_id": session_hex,
                "shifts": restored,
                "documents_to_deliver": plan.documents_to_deliver,
                "at": at,
            });
            audit_log::append_tx(
                tx,
                "node_state",
                &fn_owned,
                RESUMED_EVENT,
                Severity::Critical,
                actor_owned.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<_, anyhow::Error>(Ok(Resumed {
                fiscal_number: fn_owned,
                offline_session_id: session_hex,
                shifts: restored,
                documents_to_deliver: plan.documents_to_deliver,
            }))
        })
    })
    .await?;
    match outcome {
        Ok(resumed) => Ok(Some(resumed)),
        Err(refusal) if quiet(call, &refusal) => Ok(None),
        Err(refusal) => Err(ResumeError::Refused(refusal)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every refusal has its own stable code, and its sentence says what stops the resume.
    #[test]
    fn every_refusal_says_what_stops_the_resume() {
        let cases: Vec<(ResumeRefused, &str, &str)> = vec![
            (
                ResumeRefused::NothingToResume,
                "DELIVERY_RESUME_NOTHING_TO_RESUME",
                "no shift of the register is in manual reconciliation",
            ),
            (
                ResumeRefused::NotADrainStop {
                    observed: "no live offline session".into(),
                },
                "DELIVERY_RESUME_NOT_A_DRAIN_STOP",
                "(no live offline session)",
            ),
            (
                ResumeRefused::NodeMode {
                    mode: "STOP_MODE".into(),
                },
                "DELIVERY_RESUME_NODE_MODE",
                "the register is STOP_MODE, not GOING_ONLINE",
            ),
            (
                ResumeRefused::DeliveryPending,
                "DELIVERY_RESUME_DELIVERY_PENDING",
                "run resolve-operator-pending first",
            ),
            (
                ResumeRefused::DocumentNotDeliverable {
                    lnd: 7,
                    doc_type: "SELL".into(),
                    state: "REQUIRES_MANUAL_RECONCILIATION".into(),
                    ruled_out: true,
                },
                "DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE",
                "lnd 7 (SELL, REQUIRES_MANUAL_RECONCILIATION, ruled out",
            ),
            (
                ResumeRefused::ShiftNotRestorable {
                    shift_id: "ab".into(),
                    detached: true,
                    why: "it has no live SHIFT_OPEN".into(),
                },
                "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE",
                "detached shift ab had before the stop",
            ),
            (
                ResumeRefused::StopEvidenceMismatch {
                    shift_id: "cd".into(),
                    derived: "OPENED".into(),
                    recorded: "the drain's stop recorded CLOSING".into(),
                },
                "DELIVERY_RESUME_STOP_EVIDENCE_MISMATCH",
                "it was OPENED before the stop, but the journal shows the drain's stop recorded \
                 CLOSING",
            ),
        ];
        let mut codes = HashSet::new();
        for (refusal, code, says) in cases {
            assert_eq!(refusal.code(), code);
            assert!(codes.insert(code), "{code} twice");
            let message = refusal.message();
            assert!(message.contains(says), "{code}: {message:?} lacks {says:?}");
        }
    }

    /// The command line's line names every returned shift, the detached ones as such.
    #[test]
    fn the_report_line_names_every_shift() {
        let resumed = Resumed {
            fiscal_number: "4000000001".into(),
            offline_session_id: "0a".into(),
            shifts: vec![
                RestoredShift {
                    shift_id: "b2".into(),
                    detached: false,
                    to: "OPENED_LOCAL_PENDING_DRAIN",
                },
                RestoredShift {
                    shift_id: "a1".into(),
                    detached: true,
                    to: "CLOSING_LOCAL_PENDING_DRAIN",
                },
            ],
            documents_to_deliver: 3,
        };
        assert_eq!(
            resumed.report_line(),
            "ADMIN_RESUME_DELIVERY OK fiscal_number=4000000001 offline_session_id=0a \
             shifts=b2:OPENED_LOCAL_PENDING_DRAIN,a1:CLOSING_LOCAL_PENDING_DRAIN(detached) \
             documents_to_deliver=3"
        );
    }
}
