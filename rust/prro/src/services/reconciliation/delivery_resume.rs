//! "Resume delivery" — the way out of an offline drain's stop after the operator's ruling on its
//! held document, `Accepted` or `NotAcceptedOffline` (bd `PRRO_GATE-frt`, operator decision
//! 2026-12-21).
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
//! After a `NotAcceptedOffline` ruling the document is in manual reconciliation, marked
//! `chain_superseded_at`, the offline documents behind it `CANCELLED`, the chain rewound — the
//! rest is the same: the drain then completes the session over them
//! (`fiscal_documents::session_drain_completable`).
//!
//! [`check`] — pure reads, D1 first, then D2–D7, each refusal a [`ResumeRefused`] with a stable
//! code and a sentence that says what to do:
//! * D1 `NOTHING_TO_RESUME` — no shift of the register in manual reconciliation (the
//!   projection, the current shift row, a detached row);
//! * D2 `NOT_A_DRAIN_STOP` — the register's one live offline session is not `DRAINING`;
//! * D3 `NODE_MODE` — the node is not `GOING_ONLINE`;
//! * D4 `DELIVERY_PENDING` — a reservation in flight or awaiting the ruling (the shift release's
//!   P3, [`shift_release::delivery_pending`]);
//! * D5 `DOCUMENT_NOT_DELIVERABLE` — a document of the session is neither `ACK` nor in the drain's
//!   own cohort ([`fiscal_documents::list_drain_candidates_for_fn_ordered_by_lnd`] — the one list
//!   of the states the drain carries on from) nor passed over by the drain: never owed to the tax
//!   service (`ABORTED`, `CANCELLED` — `PASSED_OVER`) or ruled out by a person (in manual
//!   reconciliation with `chain_superseded_at`); or the session's END (an online issuance, its row
//!   carries no session: `session_end::of_session`) is undecided
//!   (`session_end::SessionEnd::undecided`) — a taken one is finalized over, a dead one made again;
//! * D6 `SHIFT_NOT_RESTORABLE` — for every shift in manual reconciliation the state before the
//!   stop is DERIVED from the ledger and must be derivable: a detached shift →
//!   `CLOSING_LOCAL_PENDING_DRAIN` (exactly one live closing document, a document of the draining
//!   session); the current shift (projection and row both in manual reconciliation) →
//!   `CLOSING_LOCAL_PENDING_DRAIN` (the same, for its closing document), else
//!   `OPENED_LOCAL_PENDING_DRAIN` (its one live `SHIFT_OPEN` a document of the draining session),
//!   else `OPENED` (that `SHIFT_OPEN` `ACK` with a server number); anything else is refused. A
//!   ruled-out document is not live. Before that — before D5, and before D2's refusal, for the
//!   session may have been interrupted (`OPEN`) or finished already ([`check`]) —
//!   `SHIFTS_DOCUMENT_CANCELLED`: the current
//!   shift's own opening / closing document was cancelled by the ruling
//!   on a document before it: the state before the stop rested on it, so the shift does not
//!   return by itself, and the refusal names the way out ([`WayOut`]);
//! * D7 `STOP_EVIDENCE_MISMATCH` — the newest Critical `shift` row of each such shift is the
//!   drain's stop ([`DRAIN_STOP_EVENT`]) and recorded the derived state (`current_shift_state`,
//!   the state BEFORE the stop). The ledger drives the move; the journal only cross-checks it.
//!   A stop is spent once anything has returned the shift from it: `STOP_ALREADY_RESUMED` — a
//!   resume of the register, or a ruling that took the shift back, follows that row
//!   ([`stop_evidence`]), so what put the shift into manual reconciliation NOW is something else.
//!
//! [`resume_delivery`] (an explicit call: `prro admin resume-delivery`, the maintenance page)
//! and [`resume_after_ruling`] (the post-step of `admin::resolve_operator_pending_by` once an
//! `Accepted` / `NotAcceptedOffline` ruling — or a `NotAccepted` one on the END of the session being
//! delivered — committed; D1 there is a quiet no-op) are ONE implementation: the checks on
//! a pool connection, then ONE `with_immediate` that repeats every check and applies — the
//! current shift to its derived state, row and projection
//! ([`transition::resume_current_shift_after_stop`], operator-only seam #4), then every detached
//! shift, oldest first, back to `CLOSING_LOCAL_PENDING_DRAIN`
//! ([`transition::release_detached_shift_from_manual_reconciliation`], the row only), and one
//! Critical `DELIVERY_RESUMED_AFTER_STOP` row (entity: the register). Not the node mode, not the
//! session, not a document, not the chain seed, not a reservation. A refusal writes one Warning
//! `DELIVERY_RESUME_REFUSED` row and nothing else (D1 on the automatic call: nothing at all).
//!
//! A shift whose own document the ruling cancelled is not resumed; two things are done about it:
//! * its offline OPENING cancelled and nothing of it alive: the shift never was, so the operation
//!   closes it ([`close_unopened_shift`]) — by the seam and the edge a ruling on the opening itself
//!   uses, in one transaction, with the same Critical row;
//! * its Z cancelled: the shift waits for the senior cashier's Z (`shift_release`), and meanwhile
//!   the drain finishes the offline session beside it ([`session_to_finish_beside_the_shift`]) —
//!   the tax service may hold a document of the session, and until its END is delivered the
//!   senior's Z is refused (P10).
//!
//! Two more callers of the same checks:
//! * [`resume_ruled_out_stop`] — the drain's next pass repeats the post-step a "not accepted"
//!   ruling lost (the process died between the two transactions);
//! * [`return_held_documents_shift`] — inside a `NotAcceptedOffline` ruling's transaction, when
//!   the held document is the shift's own `SHIFT_OPEN` / Z: the shift first takes its state
//!   before the stop (D2, D6, D7 of the current shift), then the ruling's own edge.
//!
//! Invariant #1: pure SQL — no network, no crypto, no call to the tax service anywhere here.
//! Invariant #2: the caller holds the register's write lease.
//!
//! [`DRAIN_STOP_EVENT`]: crate::services::offline_sync::backlog_drain::DRAIN_STOP_EVENT

use std::collections::HashSet;

use sqlx::{SqliteConnection, SqlitePool};

use super::shift_release;
use crate::db::models::enums::{DocState, DocType, Severity, ShiftState};
use crate::db::models::ids::{OfflineSessionId, ShiftId};
use crate::db::repositories::shifts::{self, TransitionOutcome};
use crate::db::repositories::{audit_log, fiscal_documents};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::{DbOfflineSessionId, DbShiftId};
use crate::services::offline_sync::backlog_drain::DRAIN_STOP_EVENT;
use crate::services::offline_sync::session_end;
use crate::services::shift::transition;
use crate::services::time_budget::Clock;
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// The Critical row of a resume (entity `node_state`, the register).
pub const RESUMED_EVENT: &str = "DELIVERY_RESUMED_AFTER_STOP";
/// The Warning row of a refusal (entity `node_state`, the register).
pub const REFUSED_EVENT: &str = "DELIVERY_RESUME_REFUSED";

const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";

/// D5's never-owed terminals a document of the session can rest in that the drain simply passes
/// over (it is not in the cohort and blocks nothing after it) — the two of
/// `fiscal_documents::session_drain_completable`. `ABORTED`: an offline document is bound to its
/// session (`offline_session_id`, its code consumed) in `stage_sign`'s pin transaction, BEFORE it
/// is built and signed; a sign that then fails aborts it — `abort_deterministic_defect` (a
/// tax-summary defect of a sale or a return) or `inline::terminalise_inbox` (any refused
/// request's dangling PREPARED / SIGNED document) — and it was never issued. `CANCELLED`: written
/// only by a `NotAcceptedOffline` ruling's cohort cleanup, on the documents behind the ruled-out
/// one, the chain rewound past them. The third, `REJECTED`, stays refused: it cannot rest on a
/// session document (every session document is offline-origin — the stamp sets
/// `offline_session_id` with `offline_fiscal_no` — and a definite refusal of an offline-origin
/// document is held for the operator, whose `not-accepted` ruling is refused for that origin).
const PASSED_OVER: [&str; 2] = ["ABORTED", "CANCELLED"];

/// The actor of a resume the drain repeats ([`resume_ruled_out_stop`]).
const DRAIN_ACTOR: &str = "system:offline-drain";

const CLOSING_TYPES: &str = "('Z_REPORT','SHIFT_CLOSE')";
const OPENING_TYPES: &str = "('SHIFT_OPEN')";

/// The Critical rows that say how a shift whose own opening a ruling cancelled came into manual
/// reconciliation, each with the state before it (`current_shift_state`): the drain's stop, or the
/// escalation of the shift the ruling left without its document (`escalate_orphaned_pending_drain_shift`)
/// — by the ruling's own post-step, or repeated by the drain when that step was lost.
const UNOPENED_SHIFT_EVIDENCE: [&str; 3] = [
    DRAIN_STOP_EVENT,
    "OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
    "OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
];

/// What brings back a shift whose own document was cancelled by a ruling
/// ([`ResumeRefused::ShiftsDocumentCancelled`]). Judged now, by the checks of the action itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WayOut {
    /// A senior cashier's Z releases the shift and closes it: every check of the release that the
    /// ledger alone can answer passes (`shift_release::check`).
    SeniorZ,
    /// The gateway has its own step to make first, at the drain's next pass: it ends the offline
    /// session with the tax service (then the senior cashier's Z), or closes the shift that was
    /// never opened.
    GatewayFirst,
    /// Nothing the gateway knows of: support.
    Support,
}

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
    /// D6 — the current shift's own opening / closing document was cancelled with the documents
    /// behind the ruled-out one: not resumed, and `way_out` says what brings the shift back.
    ShiftsDocumentCancelled {
        shift_id: String,
        lnd: i64,
        doc_type: String,
        way_out: WayOut,
    },
    /// D7 — the journal's record of the stop does not agree with the derived state.
    StopEvidenceMismatch {
        shift_id: String,
        derived: String,
        recorded: String,
    },
    /// D7 — the shift was already returned from the stop the journal shows: that stop says nothing
    /// about why the shift is in manual reconciliation now.
    StopAlreadyResumed { shift_id: String },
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
            Self::ShiftsDocumentCancelled { .. } => "DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED",
            Self::StopEvidenceMismatch { .. } => "DELIVERY_RESUME_STOP_EVIDENCE_MISMATCH",
            Self::StopAlreadyResumed { .. } => "DELIVERY_RESUME_STOP_ALREADY_RESUMED",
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
            Self::ShiftsDocumentCancelled {
                shift_id,
                lnd,
                doc_type,
                way_out,
            } => format!(
                "shift {shift_id}: its own {doc_type} (lnd {lnd}) was cancelled with the \
                 documents behind the one ruled not accepted, so the shift does not return by \
                 itself — {}",
                match (way_out, doc_type.as_str()) {
                    (WayOut::SeniorZ, _) => {
                        "a Z-report by a senior cashier releases the shift and closes it"
                    }
                    (WayOut::GatewayFirst, "SHIFT_OPEN") => {
                        "the tax service never opened this shift: the gateway closes it at its next \
                         pass, then open the shift anew"
                    }
                    (WayOut::GatewayFirst, _) => {
                        "the tax service has a document of this offline session, and the gateway is \
                         finishing its delivery; when the register is ONLINE, the Z-report of a \
                         senior cashier releases the shift and closes it"
                    }
                    (WayOut::Support, "SHIFT_OPEN") => {
                        "the tax service never opened this shift, a senior cashier's Z-report is \
                         refused too; contact support"
                    }
                    (WayOut::Support, _) => {
                        "a senior cashier's Z-report is refused now too; contact support"
                    }
                }
            ),
            Self::StopEvidenceMismatch {
                shift_id,
                derived,
                recorded,
            } => format!(
                "shift {shift_id}: its documents say it was {derived} before the stop, but the \
                 journal shows {recorded} — delivery is not resumed; contact support"
            ),
            Self::StopAlreadyResumed { shift_id } => format!(
                "shift {shift_id}: the stop this register's journal shows was already resumed; the \
                 shift's present state has another cause — delivery is not resumed; contact support"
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
/// nothing to resume (D1), or a ruling on an online document other than `Accepted`.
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

    /// The current shift, when it is in manual reconciliation by its row AND by the projection.
    fn current_shift(&self) -> Option<ShiftId> {
        self.current
            .filter(|_| self.projection_rmr && self.current_row.as_deref() == Some(RMR))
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
    // D2 — the register's one live offline session is DRAINING. A shift whose own document a
    // ruling cancelled is judged by the shift, not by the session: the ruling may be given while
    // the drain is interrupted (the session OPEN), and the drain then finishes the session beside
    // the shift (none is live).
    let session = draining_session(&mut *conn, fiscal_number).await?;
    let cancelled = match reads.current_shift() {
        Some(shift_id) => {
            let of = session.as_ref().ok().copied();
            shifts_document_cancelled(&mut *conn, fiscal_number, shift_id, of).await?
        }
        None => None,
    };
    let session_id = match session {
        Ok(session_id) => session_id,
        Err(refusal) => return Ok(Err(cancelled.unwrap_or(refusal))),
    };

    // D3 — the held document is ruled: the node GOING_ONLINE.
    let mode = reads
        .node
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

    // The shift's own document cancelled: nothing below can return it.
    if let Some(refusal) = cancelled {
        return Ok(Err(refusal));
    }

    // D5 — every document of the session is ACK, in the drain's own cohort, or passed over by the
    // drain: never owed to the tax service (`PASSED_OVER`) or ruled out by a person.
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
        let deliverable = if ruled_out {
            state == RMR
        } else {
            state == "ACK" || PASSED_OVER.contains(&state.as_str()) || cohort.contains(&document_id)
        };
        if !deliverable {
            return Ok(Err(ResumeRefused::DocumentNotDeliverable {
                lnd,
                doc_type,
                state,
                ruled_out,
            }));
        }
    }
    // …and the session's END, which its row does not bind to the session (an online issuance,
    // `offline_session_id` NULL): `session_end::of_session`. Only an undecided one must not be
    // resumed over. One the tax service took is finalized over by the drain, whatever is left of
    // its confirmation; for a dead one the drain, or a person, makes the next.
    let end = session_end::of_session(&mut *conn, fiscal_number, session_id).await?;
    if let Some(end) = end.filter(session_end::SessionEnd::undecided) {
        return Ok(Err(ResumeRefused::DocumentNotDeliverable {
            lnd: end.lnd,
            doc_type: DocType::OfflineSessionEnd.as_str().to_string(),
            state: end.state.as_str().to_string(),
            ruled_out: false,
        }));
    }

    // D6 — the state before the stop, derived for every shift in manual reconciliation: the
    // current shift first, then the detached ones, oldest first.
    let mut plan = Vec::new();
    if reads.current_rmr {
        match current_before_stop(conn, fiscal_number, &reads, session_id).await? {
            Ok(shift) => plan.push(shift),
            Err(refusal) => return Ok(Err(refusal)),
        }
    }
    for shift_id in reads.detached {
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
        if let Err(refusal) = stop_evidence(conn, fiscal_number, shift.shift_id, shift.to).await? {
            return Ok(Err(refusal));
        }
    }

    Ok(Ok(Plan {
        offline_session_id: session_id,
        shifts: plan,
        documents_to_deliver: cohort.len(),
    }))
}

/// D2 — the register's one live offline session, `DRAINING` (`ux_offline_active` allows one).
async fn draining_session(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Result<OfflineSessionId, ResumeRefused>> {
    let sessions = live_sessions(conn, fiscal_number).await?;
    let observed = match sessions.as_slice() {
        [(id, state)] if state == "DRAINING" => return Ok(Ok(id.0)),
        [] => "no live offline session".into(),
        [(_, state)] => format!("the live offline session is {state}"),
        many => format!("{} live offline sessions", many.len()),
    };
    Ok(Err(ResumeRefused::NotADrainStop { observed }))
}

/// The register's live offline sessions with their states (`ux_offline_active` allows one).
async fn live_sessions(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Vec<(DbOfflineSessionId, String)>> {
    sqlx::query_as(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(&mut *conn)
    .await
}

/// D6 for the register's current shift, `reads.current_rmr`: the state it had before the stop.
async fn current_before_stop(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    reads: &ManualReconciliation,
    session_id: OfflineSessionId,
) -> sqlx::Result<Result<ShiftToRestore, ResumeRefused>> {
    let Some(shift_id) = reads.current_shift() else {
        return Ok(Err(ResumeRefused::ShiftNotRestorable {
            shift_id: reads
                .current
                .map(|id| hex_lower(id.as_bytes()))
                .unwrap_or_else(|| "none".into()),
            detached: false,
            why: format!(
                "the register's projection is {} and its current shift row {}",
                reads
                    .node
                    .as_ref()
                    .map_or("missing", |(_, state, _)| state.as_str()),
                reads.current_row.as_deref().unwrap_or("missing")
            ),
        }));
    };
    if let Some(refusal) =
        shifts_document_cancelled(conn, fiscal_number, shift_id, Some(session_id)).await?
    {
        return Ok(Err(refusal));
    }
    Ok(
        match derive_current(conn, fiscal_number, shift_id, session_id).await? {
            Ok(to) => Ok(ShiftToRestore {
                shift_id,
                detached: false,
                to,
            }),
            Err(why) => Err(ResumeRefused::ShiftNotRestorable {
                shift_id: hex_lower(shift_id.as_bytes()),
                detached: false,
                why,
            }),
        },
    )
}

/// The shift's own `SHIFT_OPEN` / Z / `SHIFT_CLOSE` cancelled by a ruling, as the refusal that names
/// it and the way out ([`ResumeRefused::ShiftsDocumentCancelled`]), or `None`.
async fn shifts_document_cancelled(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    session_id: Option<OfflineSessionId>,
) -> sqlx::Result<Option<ResumeRefused>> {
    let Some((lnd, doc_type)) =
        own_document_cancelled(conn, fiscal_number, shift_id, session_id).await?
    else {
        return Ok(None);
    };
    let way_out = way_out(conn, fiscal_number, &doc_type).await?;
    Ok(Some(ResumeRefused::ShiftsDocumentCancelled {
        shift_id: hex_lower(shift_id.as_bytes()),
        lnd,
        doc_type,
        way_out,
    }))
}

/// The one read of "a ruling cancelled the shift's own document": its `(lnd, type)`, the opening
/// first. `session_id` — a document of that session only (a cancelled one of an EARLIER session says
/// nothing about the stop of a session being delivered); `None` — of any offline session.
async fn own_document_cancelled(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    session_id: Option<OfflineSessionId>,
) -> sqlx::Result<Option<(i64, String)>> {
    // ordering-justified: `lnd` is unique per register — a total order.
    sqlx::query_as(
        "SELECT lnd, doc_type FROM fiscal_documents \
         WHERE fiscal_number = ?1 AND shift_id = ?2 AND offline_session_id IS NOT NULL \
           AND (?3 IS NULL OR offline_session_id = ?3) \
           AND doc_type IN ('SHIFT_OPEN','Z_REPORT','SHIFT_CLOSE') AND state = 'CANCELLED' \
         ORDER BY lnd LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .bind(session_id.map(DbOfflineSessionId))
    .fetch_optional(&mut *conn)
    .await
}

/// The way out of the current shift whose own `doc_type` a ruling cancelled ([`WayOut`]).
async fn way_out(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    doc_type: &str,
) -> sqlx::Result<WayOut> {
    use shift_release::ReleaseRefused;
    let gateway_first = if doc_type == "SHIFT_OPEN" {
        unopened_shift(conn, fiscal_number).await?.is_some()
    } else {
        match shift_release::check(conn, fiscal_number).await? {
            Ok(_) => return Ok(WayOut::SeniorZ),
            // P10, or P6 over the session's END on its way: the session is not over yet.
            Err(ReleaseRefused::SessionReachedTaxService { .. }) => {
                session_to_finish_beside_the_shift(conn, fiscal_number)
                    .await?
                    .is_some()
            }
            Err(ReleaseRefused::DocumentNotRuledOut { doc_type, .. })
                if doc_type == "OFFLINE_SESSION_END" =>
            {
                session_to_finish_beside_the_shift(conn, fiscal_number)
                    .await?
                    .is_some()
            }
            Err(_) => false,
        }
    };
    Ok(if gateway_first {
        WayOut::GatewayFirst
    } else {
        WayOut::Support
    })
}

/// **"The offline session is finished beside a shift in manual reconciliation"** — the ONE
/// definition: the live offline session of `fiscal_number` the drain completes although the current
/// shift rests in manual reconciliation, or `None` (every other shift in manual reconciliation stops
/// the drain). A ruling cancelled the shift's own document with the rest of the session, so nothing
/// of the session is left to deliver, and the shift is not the session's to move: it waits for the
/// senior cashier's Z, which is refused while the tax service holds the session open. All of:
/// * the current shift in manual reconciliation (row and projection), no detached shift;
/// * the live session (`OPEN` after an interrupted drain, or `DRAINING`) is done over a ruled-out
///   document (`fiscal_documents::session_drain_completable`);
/// * the shift's own opening / Z / close of that session `CANCELLED` ([`own_document_cancelled`]);
/// * the session's END is not one for a person ([`end_is_for_a_person`]).
///
/// Read by the drain (its entry and the finalize), by `held_resolution::is_held_session_end` — the
/// END sent this way and held is a held END like any other — and by [`way_out`]. Reads only.
pub(crate) async fn session_to_finish_beside_the_shift(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<OfflineSessionId>> {
    let reads = manual_reconciliation(&mut *conn, fiscal_number).await?;
    let Some(shift_id) = reads.current_shift() else {
        return Ok(None);
    };
    if !shifts::detached_for_fn(&mut *conn, fiscal_number)
        .await?
        .is_empty()
    {
        return Ok(None);
    }
    let session_id = match live_sessions(&mut *conn, fiscal_number).await?.as_slice() {
        [(id, state)] if state == "OPEN" || state == "DRAINING" => id.0,
        _ => return Ok(None),
    };
    let done = fiscal_documents::session_drain_completable(&mut *conn, session_id).await?;
    if !matches!(done, Some(fiscal_documents::DrainCompletable::RuledOut))
        || own_document_cancelled(&mut *conn, fiscal_number, shift_id, Some(session_id))
            .await?
            .is_none()
        || end_is_for_a_person(&mut *conn, fiscal_number, shift_id, session_id).await?
    {
        return Ok(None);
    }
    Ok(Some(session_id))
}

/// Do the register's shifts let the drain finish its session: none is in manual reconciliation, or
/// the session is finished beside the one that is ([`session_to_finish_beside_the_shift`]). Asked of
/// the session's END: is a held one a hold like any other (`held_resolution::is_held_session_end`),
/// may a person order the next one (`delivery_retry::end_to_make_again`). Reads only.
pub(crate) async fn shifts_let_the_session_finish(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    Ok(manual_reconciliation(&mut *conn, fiscal_number)
        .await?
        .none()
        || session_to_finish_beside_the_shift(&mut *conn, fiscal_number)
            .await?
            .is_some())
}

/// Whether the END of `session_id` exists and is a person's: standing, not issued, and one the drain
/// stopped over (its Critical row about the shift names it: an answer that cannot be used), or in
/// manual reconciliation. The shift was in manual reconciliation before that stop, so the shift's
/// state cannot tell it from a hold; the row does. A refused END is not one: another is made in its
/// place (`session_end`).
async fn end_is_for_a_person(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    session_id: OfflineSessionId,
) -> sqlx::Result<bool> {
    let end = match session_end::of_session(&mut *conn, fiscal_number, session_id).await? {
        Some(end) if !end.dead => end,
        _ => return Ok(false),
    };
    if end.state == DocState::RequiresManualReconciliation {
        return Ok(true);
    }
    if end.issued {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
                       WHERE entity_type = 'shift' AND entity_id = ? AND event_type = ? \
                         AND json_extract(event_payload_json, '$.document_id') = ?)",
    )
    .bind(hex_lower(shift_id.as_bytes()))
    .bind(DRAIN_STOP_EVENT)
    .bind(hex_lower(end.document_id.as_bytes()))
    .fetch_one(&mut *conn)
    .await
}

/// A shift the tax service never opened, left in manual reconciliation by a ruling on a document
/// before its opening ([`unopened_shift`]).
struct UnopenedShift {
    shift_id: ShiftId,
    /// The offline session its opening belonged to.
    session_id: OfflineSessionId,
    /// The state the journal recorded before manual reconciliation.
    before: String,
}

/// The register's current shift, when it never was: it is in manual reconciliation, its OFFLINE
/// opening was cancelled by a ruling, and it has no live document at all; and what put it there is on
/// record and not spent ([`UNOPENED_SHIFT_EVIDENCE`], [`returned_after`]) — with the node
/// `GOING_ONLINE` / `ONLINE`, nothing in flight or awaiting a ruling, no detached shift. Reads only.
async fn unopened_shift(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<UnopenedShift>> {
    let reads = manual_reconciliation(&mut *conn, fiscal_number).await?;
    let Some(shift_id) = reads.current_shift() else {
        return Ok(None);
    };
    let ruled = (reads.node.as_ref())
        .is_some_and(|(mode, _, _)| matches!(mode.as_str(), "GOING_ONLINE" | "ONLINE"));
    if !ruled || shift_release::delivery_pending(&mut *conn, fiscal_number).await? {
        return Ok(None);
    }
    let detached = shifts::detached_for_fn(&mut *conn, fiscal_number).await?;
    if !detached.is_empty() {
        return Ok(None);
    }
    // ordering-justified: `lnd` is unique per register — a total order.
    let opening: Option<DbOfflineSessionId> = sqlx::query_scalar(
        "SELECT offline_session_id FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? AND doc_type = 'SHIFT_OPEN' \
           AND state = 'CANCELLED' AND offline_fiscal_no IS NOT NULL \
           AND offline_session_id IS NOT NULL \
         ORDER BY lnd DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(session_id) = opening else {
        return Ok(None);
    };
    let alive: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM fiscal_documents \
                       WHERE fiscal_number = ? AND shift_id = ? AND NOT {})",
        shift_release::dead_sql()
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_one(&mut *conn)
    .await?;
    if alive {
        return Ok(None);
    }
    let before = match newest_critical(&mut *conn, shift_id).await? {
        Some((stop, event, payload))
            if UNOPENED_SHIFT_EVIDENCE.contains(&event.as_str())
                && !returned_after(&mut *conn, fiscal_number, shift_id, stop).await? =>
        {
            payload["current_shift_state"].as_str().map(str::to_string)
        }
        _ => None,
    };
    let pending = [
        ShiftState::OpenedLocalPendingDrain.as_str(),
        ShiftState::ClosingLocalPendingDrain.as_str(),
    ];
    Ok(before
        .filter(|state| pending.contains(&state.as_str()))
        .map(|before| UnopenedShift {
            shift_id,
            session_id: session_id.0,
            before,
        }))
}

/// Close the shift that never was ([`unopened_shift`]; `Ok(None)` — there is none, nothing written):
/// in ONE transaction, every check again, then the way a ruling on the opening itself takes
/// ([`return_held_documents_shift`] and its edge): manual reconciliation → `OPENED_LOCAL_PENDING_DRAIN`
/// (operator-only seam #4) → `CLOSED` (edge 17: no closing drawer is counted, the shift hands on the
/// cash it was opened with), and the resume's Critical row, by which this stop is spent. The post-step
/// of the ruling, `resume-delivery`, and the drain when the post-step was lost.
/// The caller holds the register's write lease.
async fn close_unopened_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn Clock,
) -> anyhow::Result<Option<Resumed>> {
    {
        let mut conn = pool.acquire().await?;
        if unopened_shift(&mut conn, fiscal_number).await?.is_none() {
            return Ok(None);
        }
    }
    let fn_owned = fiscal_number.to_string();
    let actor_owned = actor.map(str::to_string);
    let at = clock.now_utc().to_rfc3339();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let Some(shift) = unopened_shift(tx, &fn_owned).await? else {
                return Ok(None);
            };
            let opened = ShiftState::OpenedLocalPendingDrain;
            let back =
                transition::resume_current_shift_after_stop(tx, &fn_owned, shift.shift_id, opened)
                    .await?;
            let closed = transition::apply_shift_transition(
                tx,
                &fn_owned,
                shift.shift_id,
                opened,
                ShiftState::Closed,
            )
            .await?;
            let shift_hex = hex_lower(shift.shift_id.as_bytes());
            anyhow::ensure!(
                back == TransitionOutcome::Applied && closed == TransitionOutcome::Applied,
                "shift {shift_hex}, never opened at the tax service, moved while it was closed \
                 ({back:?}, {closed:?}) — nothing was changed"
            );
            let shifts = vec![RestoredShift {
                shift_id: shift_hex,
                detached: false,
                to: ShiftState::Closed.as_str(),
            }];
            let session_hex = hex_lower(shift.session_id.as_bytes());
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "actor": actor_owned,
                "offline_session_id": session_hex,
                "shifts": shifts,
                "never_opened": true,
                "state_before": shift.before,
                "documents_to_deliver": 0,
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
            Ok::<_, anyhow::Error>(Some(Resumed {
                fiscal_number: fn_owned,
                offline_session_id: session_hex,
                shifts,
                documents_to_deliver: 0,
            }))
        })
    })
    .await
}

/// The live ([`fiscal_documents::LIVE_SHIFT_DOCUMENT_SQL`]) documents of `doc_types` bound to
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
         WHERE fiscal_number = ? AND shift_id = ? AND doc_type IN {doc_types} AND {} \
         ORDER BY lnd",
        fiscal_documents::LIVE_SHIFT_DOCUMENT_SQL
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

/// The newest Critical row about the shift: its `audit_id`, event and payload (`null` — none, or
/// not JSON).
async fn newest_critical(
    conn: &mut SqliteConnection,
    shift_id: ShiftId,
) -> sqlx::Result<Option<(i64, String, serde_json::Value)>> {
    // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` — unique
    // and monotonic, a total order on its own.
    let newest: Option<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT audit_id, event_type, event_payload_json FROM audit_log \
         WHERE entity_type = 'shift' AND entity_id = ? AND severity = 'CRITICAL' \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(hex_lower(shift_id.as_bytes()))
    .fetch_optional(&mut *conn)
    .await?;
    Ok(newest.map(|(audit_id, event, payload)| {
        let payload = payload
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or_default();
        (audit_id, event, payload)
    }))
}

/// Whether the shift was returned after the journal row `stop` (by `audit_id`, the order the rows
/// were written in — not by time): a resume, which returns every shift of the register, or a ruling
/// on the shift's own `SHIFT_OPEN` / Z, which takes that shift alone back itself
/// ([`return_held_documents_shift`]) and records it as `shift_before_stop` of its own row (entity:
/// the reservation) — a detached shift beside it still waits for the resume.
async fn returned_after(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    stop: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
                       WHERE entity_type = 'node_state' AND entity_id = ?1 \
                         AND event_type = ?2 AND audit_id > ?3) \
             OR EXISTS(SELECT 1 FROM delivery_reservation dr \
                       JOIN audit_log a ON a.entity_type = 'delivery_reservation' \
                        AND a.entity_id = lower(hex(dr.reservation_id)) \
                       JOIN fiscal_documents fd ON fd.document_id = dr.document_id \
                       WHERE dr.fiscal_number = ?1 AND a.audit_id > ?3 AND fd.shift_id = ?4 \
                         AND a.event_type = 'OPERATOR_COMPLETION' \
                         AND json_extract(a.event_payload_json, '$.shift_before_stop') \
                             IS NOT NULL)",
    )
    .bind(fiscal_number)
    .bind(RESUMED_EVENT)
    .bind(stop)
    .bind(DbShiftId(shift_id))
    .fetch_one(&mut *conn)
    .await
}

/// D7: the newest Critical row about the shift is the drain's stop, recorded `derived` as the
/// state before it, and is not SPENT: a stop is spent once anything has returned the shift from
/// it ([`returned_after`]). What returns a shift writes no row about the shift, so the old stop
/// stays the newest one: read again, it would take a shift some other cause sent to manual
/// reconciliation out of it with no person (invariant 8).
/// The one place the evidence is judged — for `resume-delivery`, the ruling and the drain's repair.
async fn stop_evidence(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
    derived: ShiftState,
) -> sqlx::Result<Result<(), ResumeRefused>> {
    let shift_hex = hex_lower(shift_id.as_bytes());
    let recorded = match newest_critical(conn, shift_id).await? {
        None => "no record of a stop".to_string(),
        Some((_, event, _)) if event != DRAIN_STOP_EVENT => {
            format!("{event} as its newest critical entry, not the drain's stop")
        }
        Some((stop, _, _)) if returned_after(conn, fiscal_number, shift_id, stop).await? => {
            return Ok(Err(ResumeRefused::StopAlreadyResumed {
                shift_id: shift_hex,
            }))
        }
        Some((_, _, payload)) => {
            let before = payload["current_shift_state"].as_str().map(str::to_string);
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

/// "Resume delivery" as the post-step of an `Accepted` / `NotAcceptedOffline` ruling, or of a
/// `NotAccepted` one on the END of the session being delivered, that committed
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

/// The post-step of a "not accepted" ruling, repeated by the drain's next pass when the
/// process died between the ruling's transaction and the post-step's: the start leaves a
/// `GOING_ONLINE` register to the drain, and the drain does nothing over a shift in manual
/// reconciliation. Only for that stop — the newest Critical row of the current shift (of a detached
/// one, when the current is not there) is the drain's stop on a document that is ruled out now, and
/// every check passes (D7: the shift was not returned from that stop already) — else a quiet
/// `Ok(None)`, nothing written (the pass repeats every minute). A ruled-out document is never sent
/// again, so no later stop can name it: the repair cannot loop.
/// A stop whose document was ruled `Accepted` is not repeated here: the tax service may not show
/// that document after all and the drain stops on it again — that is for a person
/// (`resume-delivery`, «Продовжити передачу»).
/// The other half of the lost post-step — the close of a shift that never was — is repeated here
/// first ([`close_unopened_shift`]; its own evidence says which stops it takes).
/// The caller holds the register's write lease.
pub(crate) async fn resume_ruled_out_stop(
    pool: &SqlitePool,
    fiscal_number: &str,
    clock: &dyn Clock,
) -> anyhow::Result<Option<Resumed>> {
    if let Some(closed) =
        close_unopened_shift(pool, fiscal_number, Some(DRAIN_ACTOR), clock).await?
    {
        return Ok(Some(closed));
    }
    {
        let mut conn = pool.acquire().await?;
        if !stopped_on_a_ruled_out_document(&mut conn, fiscal_number).await?
            || check(&mut conn, fiscal_number).await?.is_err()
        {
            return Ok(None);
        }
    }
    match run(
        pool,
        fiscal_number,
        Some(DRAIN_ACTOR),
        clock,
        Call::AfterRuling,
    )
    .await
    {
        Ok(resumed) => Ok(resumed),
        Err(ResumeError::Refused(_)) => Ok(None),
        Err(ResumeError::Internal(e)) => Err(e),
    }
}

/// Whether the newest Critical row of the shift in manual reconciliation is the drain's stop on a
/// document that a person ruled out since. The current shift's; when it is not there — the ruling was
/// on its own Z and took it back itself — the oldest detached one's: a stop writes the same document
/// into the row of every shift it moves.
async fn stopped_on_a_ruled_out_document(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let reads = manual_reconciliation(&mut *conn, fiscal_number).await?;
    let current = reads.current.filter(|_| reads.current_rmr);
    let Some(shift_id) = current.or(reads.detached.first().copied()) else {
        return Ok(false);
    };
    let document = match newest_critical(&mut *conn, shift_id).await? {
        Some((_, event, payload)) if event == DRAIN_STOP_EVENT => {
            match payload["document_id"].as_str() {
                Some(document) => document.to_string(),
                None => return Ok(false),
            }
        }
        _ => return Ok(false),
    };
    let ruled_out: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'REQUIRES_MANUAL_RECONCILIATION' \
           AND chain_superseded_at IS NOT NULL AND lower(hex(document_id)) = ?",
    )
    .bind(fiscal_number)
    .bind(document)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(ruled_out.is_some())
}

/// Why a `NotAcceptedOffline` ruling cannot take the shift of its held `SHIFT_OPEN` / Z back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeldShiftRefused {
    /// The shift is in manual reconciliation and the state it had before the stop cannot be told.
    #[error(
        "the state the held document's shift had before the stop cannot be told ({}): {}",
        .0.code(),
        .0.message()
    )]
    StateBeforeStopUnknown(ResumeRefused),
    /// The ruling's edge leaves another state — today only a held `SHIFT_OPEN` whose shift was
    /// also closed offline: the Z behind it was issued on the opening that is being ruled out.
    #[error(
        "the held document's shift was {before} before the stop, and this ruling takes it back \
         only from {needed} (a shift opened AND closed offline is not taken back) — contact support"
    )]
    NotAtTheEdge {
        before: &'static str,
        needed: &'static str,
    },
}

/// Inside a `NotAcceptedOffline` ruling's transaction, BEFORE its document moves: the held
/// document is `shift_id`'s own `SHIFT_OPEN` / Z, and the ruling's edge takes the shift back from
/// `needed`. A shift in manual reconciliation by the drain's stop is first returned to the state
/// it had before it — D2, D6 and D7 for the current shift, the derivation "resume delivery"
/// itself makes, with the same move — and that state returned (`Ok(Ok(Some(..)))`); a shift the
/// stop did not move (a lost answer) stays where it is (`Ok(Ok(None))`). Refused — nothing
/// written — when that state cannot be told or is not `needed`.
pub(crate) async fn return_held_documents_shift(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    needed: ShiftState,
) -> anyhow::Result<Result<Option<ShiftState>, HeldShiftRefused>> {
    let reads = manual_reconciliation(tx, fiscal_number).await?;
    let stopped = reads.current_rmr;
    let before = if stopped {
        match before_stop(tx, fiscal_number, &reads, shift_id).await? {
            Ok(before) => before,
            Err(refusal) => return Ok(Err(HeldShiftRefused::StateBeforeStopUnknown(refusal))),
        }
    } else {
        match shifts::get_tx(tx, shift_id).await? {
            Some(row) => row.state,
            // The edge itself reports a missing row.
            None => return Ok(Ok(None)),
        }
    };
    if before != needed {
        return Ok(Err(HeldShiftRefused::NotAtTheEdge {
            before: before.as_str(),
            needed: needed.as_str(),
        }));
    }
    if !stopped {
        return Ok(Ok(None));
    }
    let moved =
        transition::resume_current_shift_after_stop(tx, fiscal_number, shift_id, before).await?;
    anyhow::ensure!(
        moved == TransitionOutcome::Applied,
        "the held document's shift {} moved while the ruling took it back ({moved:?}) — nothing \
         was changed",
        hex_lower(shift_id.as_bytes())
    );
    Ok(Ok(Some(before)))
}

/// D2, D6 and D7 for the register's current shift, which must be `shift_id`.
async fn before_stop(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    reads: &ManualReconciliation,
    shift_id: ShiftId,
) -> sqlx::Result<Result<ShiftState, ResumeRefused>> {
    let session_id = match draining_session(&mut *conn, fiscal_number).await? {
        Ok(session_id) => session_id,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let shift = match current_before_stop(conn, fiscal_number, reads, session_id).await? {
        Ok(shift) => shift,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if shift.shift_id != shift_id {
        return Ok(Err(ResumeRefused::ShiftNotRestorable {
            shift_id: hex_lower(shift_id.as_bytes()),
            detached: false,
            why: "it is not the register's current shift".into(),
        }));
    }
    Ok(stop_evidence(conn, fiscal_number, shift_id, shift.to)
        .await?
        .map(|()| shift.to))
}

/// The one implementation behind both entrances (module docs).
async fn run(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn Clock,
    call: Call,
) -> Result<Option<Resumed>, ResumeError> {
    // (0) A shift the tax service never opened is not returned: it is closed.
    if let Some(closed) = close_unopened_shift(pool, fiscal_number, actor, clock).await? {
        return Ok(Some(closed));
    }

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
                ResumeRefused::ShiftsDocumentCancelled {
                    shift_id: "ef".into(),
                    lnd: 9,
                    doc_type: "Z_REPORT".into(),
                    way_out: WayOut::SeniorZ,
                },
                "DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED",
                "its own Z_REPORT (lnd 9) was cancelled",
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
            (
                ResumeRefused::StopAlreadyResumed {
                    shift_id: "0b".into(),
                },
                "DELIVERY_RESUME_STOP_ALREADY_RESUMED",
                "shift 0b: the stop this register's journal shows was already resumed; the shift's \
                 present state has another cause",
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

    /// A shift whose own document was cancelled: the sentence names the way out, or that there is
    /// none.
    #[test]
    fn the_cancelled_document_refusal_names_the_way_out() {
        let says = |doc_type: &str, way_out| {
            ResumeRefused::ShiftsDocumentCancelled {
                shift_id: "ef".into(),
                lnd: 9,
                doc_type: doc_type.into(),
                way_out,
            }
            .message()
        };
        // The words a person (and the fuzzer's person) acts on.
        let now = "a Z-report by a senior cashier releases the shift and closes it";
        assert!(says("Z_REPORT", WayOut::SeniorZ).ends_with(now));
        let first = says("Z_REPORT", WayOut::GatewayFirst);
        assert!(
            first.contains("the gateway is finishing its delivery; when the register is ONLINE")
                && first.contains("senior cashier")
                && !first.contains(now)
                && !first.contains("support"),
            "{first}"
        );
        assert!(says("SHIFT_OPEN", WayOut::GatewayFirst).contains("the gateway closes it"));
        assert!(says("SHIFT_OPEN", WayOut::Support).contains("never opened this shift"));
        for no_exit in [
            says("Z_REPORT", WayOut::Support),
            says("SHIFT_OPEN", WayOut::Support),
        ] {
            assert!(no_exit.ends_with("contact support"), "{no_exit}");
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
