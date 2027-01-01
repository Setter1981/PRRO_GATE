//! Lift a block the boot tip guard put on a tip MISMATCH, or on a document ruled "not accepted" the
//! tax service was seen to hold, once the tax service confirms that its latest check is our tip.
//!
//! One core ([`recheck`]), two callers, told apart by [`Asker`] only for the audit event
//! names:
//! - the operator — `prro admin recheck-tip` (`admin::recheck_tip`), with the service
//!   stopped;
//! - the start — `App::reconcile_one_fn` runs [`recheck_at_boot`] for a `BLOCKED` register
//!   BEFORE its boot reconciliation, so a register blocked by a false MISMATCH (e.g. a start
//!   after a request for offline codes, by a binary that did not recognise it as our tip)
//!   trades again after a restart, with no operator command (operator decision 2026-12-09).
//!
//! The verdict is [`boot_phase::tip_consistency`] — the SAME decision the guard makes — so
//! the guard, the start and the operator cannot drift apart. A real divergence (a stale
//! restore, someone else fiscalising on our register) stays blocked whoever asks. An answer that
//! settles nothing — behind, empty, naming a document that waits for a person — neither lifts the
//! block nor confirms it: nothing is written, ask again.
//!
//! A latest check that is our OWN outstanding code request (its answer was lost, offline documents
//! were chained past it), [`MATCHED_BY_OWN_REQUEST`], lifts the block exactly as a confirmed tip
//! does: the guard would not block it now, and only the drain, which a `BLOCKED` register never
//! runs, can settle it. A request already granted (or confirmed late) that is not our tip leaves
//! nothing to settle: our chain has moved past it, so the answer is behind.
//!
//! [`boot_phase::tip_consistency`]: super::boot_phase::tip_consistency

use sqlx::{SqliteConnection, SqlitePool};

use super::boot_phase::{
    read_tip, tip_consistency, TipConsistency, Unanswered, DIVERGENCE_RULED_OUT_DOCUMENT_TAKEN,
};
use super::tax_answer::{self, RequestState};
use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, fiscal_documents};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// The audit events written in the same transaction as EVERY move of a register to
/// `BLOCKED` — one per writer of `node_state.mode = 'BLOCKED'`:
///
/// - `TIP_GUARD_STALE_LEDGER` — the boot tip guard (`boot_phase::block_on_stale_tip`);
///   entity `node_state` / the register; payload `divergence` = `MISMATCH` |
///   `RULED_OUT_DOCUMENT_TAKEN` | `MALFORMED_TAIL` (and `NOT_FOUND`, of earlier versions).
/// - `BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED` — boot found the ledger but no `node_state`
///   row (NC-03, `boot_phase`); entity `node_state` / the register.
/// - `STAGE_SEND_NODE_BLOCKED` — the tax service's `-11` (over the offline ceiling):
///   `delivery_reservation::record_outcome` blocks, `apply_outcome` re-applies the same
///   block; the audit is written by `stage_send` in the record transaction, entity
///   `fiscal_document` / `format!("{doc:?}")` of the document (its payload has no register).
/// - `REGISTRATION_NOT_CONFIRMED` — version 0.2.5 blocked a register the tax service had once
///   called not registered. No writer any more: a suspicion moves no mode now
///   (`services::registration_check`, which lifts such a block at the start), and its row is a
///   block's cause only where it says so (payload `mode_after` = `BLOCKED`); entity `node_state` /
///   the register.
///
/// `tests/admin_recheck_tip.rs` counts the writers in the source: a new writer of
/// `BLOCKED` fails it until its event is added here.
pub const BLOCK_CAUSE_EVENTS: [&str; 4] = [
    "TIP_GUARD_STALE_LEDGER",
    "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED",
    "STAGE_SEND_NODE_BLOCKED",
    crate::services::deregistered::REGISTRATION_NOT_CONFIRMED,
];

/// `matched_by` of a lift whose reason is not our tip but our own outstanding code request
/// (`TipConsistency::OwnOutstandingRequest`): the drain has still to settle it.
pub const MATCHED_BY_OWN_REQUEST: &str = "OWN_OUTSTANDING_REQUEST";

/// [`Recheck::Unavailable`]'s reason when the tax service DID answer, with something older of ours
/// (`TipConsistency::AnswerBehind`, or a code request already granted): it settles nothing, the
/// block is neither lifted nor confirmed. The admin page words this case by it.
pub const REASON_ANSWER_BEHIND: &str = "its answer is behind: it names an older check of this \
     register (a document or a code request), not the latest one";

/// The same for "no document of this register" (`TipConsistency::EmptyAnswer`).
pub const REASON_EMPTY_ANSWER: &str =
    "its answer is behind: it names no document of this register at all";

/// The same for a document of ours that waits for a person (`TipConsistency::UndecidedDocument`).
pub const REASON_UNDECIDED_DOCUMENT: &str =
    "it names a document of this register that waits for a person in manual reconciliation";

/// Why a verdict settles nothing about the tip — the reason a person reads; `None` — it does.
/// One for the recheck and the release of a shift (`shift_release`).
pub(crate) fn settles_nothing(verdict: &TipConsistency) -> Option<&'static str> {
    match verdict {
        TipConsistency::OwnOutstandingRequest {
            state: RequestState::Outstanding,
            ..
        } => None,
        TipConsistency::AnswerBehind { .. } | TipConsistency::OwnOutstandingRequest { .. } => {
            Some(REASON_ANSWER_BEHIND)
        }
        TipConsistency::EmptyAnswer => Some(REASON_EMPTY_ANSWER),
        TipConsistency::UndecidedDocument { .. } => Some(REASON_UNDECIDED_DOCUMENT),
        TipConsistency::Consistent { .. }
        | TipConsistency::RuledOutDocumentTaken { .. }
        | TipConsistency::Diverged { .. } => None,
    }
}

/// Who asks for the recheck — decides only the audit event names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    /// `prro admin recheck-tip`.
    Operator,
    /// The service's start (`App::reconcile_one_fn`).
    Boot,
}

impl Asker {
    fn lifted_event(self) -> &'static str {
        match self {
            Asker::Operator => "ADMIN_TIP_BLOCK_LIFTED",
            Asker::Boot => "TIP_GUARD_BLOCK_LIFTED_AT_BOOT",
        }
    }
    fn kept_event(self) -> &'static str {
        match self {
            Asker::Operator => "ADMIN_TIP_BLOCK_KEPT",
            Asker::Boot => "TIP_GUARD_BLOCK_KEPT_AT_BOOT",
        }
    }
}

/// What [`recheck`] found. Only `Lifted` and `Kept` wrote anything (one audit row each,
/// and `Lifted` the mode); every other outcome wrote nothing, and only `Kept`, `Lifted`
/// and `Unavailable` asked the tax service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recheck {
    /// The tax service confirmed our tip — or its latest check is our own outstanding code
    /// request ([`MATCHED_BY_OWN_REQUEST`]); the block was lifted to `mode_after`
    /// (`GOING_ONLINE` with an offline session to drain, else `ONLINE`).
    Lifted {
        expected_server_fiscal_no: String,
        dps_last_chk_id: String,
        matched_by: &'static str,
        mode_after: &'static str,
    },
    /// The tax service's latest check is not our tip: the register stays `BLOCKED`.
    Kept {
        expected_server_fiscal_no: String,
        dps_last_chk_id: String,
    },
    /// No `node_state` row.
    NoNodeState,
    /// The register is not `BLOCKED`.
    NotBlocked { observed_mode: String },
    /// The newest block event is not one a matching tip explains ([`BlockCause::TipMismatch`];
    /// `cause` names it).
    NotTipMismatch { cause: String },
    /// An `OUTCOME_OBSERVED + PENDING_APPLY` reservation awaits operator completion.
    PendingApply,
    /// No submitted document — no tip to recheck.
    NoSubmittedTip,
    /// The tax service could not be asked (transport / decode / unexpected error), or its answer
    /// settles nothing ([`settles_nothing`]): ask again later.
    Unavailable { reason: String },
}

/// What the newest block event of a register says ([`block_cause`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockCause {
    /// No block event of the register is recorded.
    Unrecorded,
    /// The boot tip guard's, on a check that is not our tip — a MISMATCH, or a document of ours
    /// ruled "not accepted" that the tax service holds — the one block a matching tip can explain
    /// (the recheck) or the operator's re-adoption can lift (`adopt`). The ids its row names: the
    /// tax service's latest document and our newest submitted one.
    TipMismatch {
        dps_last_chk_id: Option<String>,
        expected_server_fiscal_no: Option<String>,
    },
    /// Any other: the event, with the tip guard's divergence when it is one
    /// (`TIP_GUARD_STALE_LEDGER (NOT_FOUND)`).
    Other(String),
}

/// The cause of the register's block: its newest event among [`BLOCK_CAUSE_EVENTS`]. Read-only,
/// on `conn` (a pool connection, or a write transaction's).
pub async fn block_cause(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<BlockCause> {
    let Some((event, payload)) = newest_block_cause(conn, fiscal_number).await? else {
        return Ok(BlockCause::Unrecorded);
    };
    if event != "TIP_GUARD_STALE_LEDGER" {
        return Ok(BlockCause::Other(event));
    }
    let parsed = payload
        .as_deref()
        .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok());
    let field = |key: &str| {
        parsed
            .as_ref()
            .and_then(|v| v[key].as_str().map(str::to_string))
    };
    Ok(match field("divergence").as_deref() {
        Some("MISMATCH" | DIVERGENCE_RULED_OUT_DOCUMENT_TAKEN) => BlockCause::TipMismatch {
            dps_last_chk_id: field("dps_last_chk_id"),
            expected_server_fiscal_no: field("expected_server_fiscal_no"),
        },
        Some(divergence) => BlockCause::Other(format!("{event} ({divergence})")),
        None => BlockCause::Other(event),
    })
}

/// The newest block event of this register among [`BLOCK_CAUSE_EVENTS`], by `audit_id`:
/// `(event_type, event_payload_json)`. A `STAGE_SEND_NODE_BLOCKED` row belongs to the
/// register when its `entity_id` is one of the register's documents, formatted exactly as
/// the writer formats it (`format!("{doc:?}")` of a `DocumentId`).
async fn newest_block_cause(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<(String, Option<String>)>> {
    use crate::db::types::DbDocumentId;
    let docs: Vec<DbDocumentId> =
        sqlx::query_scalar("SELECT document_id FROM fiscal_documents WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_all(&mut *conn)
            .await?;
    let doc_entities: std::collections::HashSet<String> =
        docs.into_iter().map(|d| format!("{:?}", d.0)).collect();
    // ordering-justified: `audit_id` is the table's INTEGER PRIMARY KEY AUTOINCREMENT —
    // unique and only growing, so `audit_id DESC` is a total order and the first row of
    // this register is the block event written last. Never a clock column.
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, entity_type, entity_id, event_payload_json FROM audit_log \
         WHERE event_type IN (?, ?, ?, ?) ORDER BY audit_id DESC",
    )
    .bind(BLOCK_CAUSE_EVENTS[0])
    .bind(BLOCK_CAUSE_EVENTS[1])
    .bind(BLOCK_CAUSE_EVENTS[2])
    .bind(BLOCK_CAUSE_EVENTS[3])
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .find(|(event, entity_type, entity_id, payload)| {
            if event == "STAGE_SEND_NODE_BLOCKED" {
                entity_type == "fiscal_document" && doc_entities.contains(entity_id)
            } else if event == crate::services::deregistered::REGISTRATION_NOT_CONFIRMED
                && !moved_to_blocked(payload.as_deref())
            {
                false
            } else {
                entity_type == "node_state" && entity_id == fiscal_number
            }
        })
        .map(|(event, _, _, payload)| (event, payload)))
}

/// Does a `REGISTRATION_NOT_CONFIRMED` row's payload say it blocked the register?
fn moved_to_blocked(payload: Option<&str>) -> bool {
    payload
        .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
        .is_some_and(|v| v["mode_after"] == "BLOCKED")
}

/// Recheck a `BLOCKED` register's tip with the tax service and lift the block when the
/// tax service's latest check is our tip.
///
/// In order, all fail-closed; nothing is written and the tax service is not asked before
/// step 5:
/// 1. `node_state` row present and `mode = BLOCKED`.
/// 2. The newest block event of the register is `TIP_GUARD_STALE_LEDGER` with divergence
///    `MISMATCH` or `RULED_OUT_DOCUMENT_TAKEN` (a `NOT_FOUND` / `MALFORMED_TAIL` block, or any
///    other cause, is not something a matching tip can explain).
/// 3. No `OUTCOME_OBSERVED + PENDING_APPLY` delivery reservation.
/// 4. A submitted tip exists (`last_submitted_server_fiscal_no`).
/// 5. ONE `lastChk`, outside any transaction (invariant #1).
/// 6. Our tip, or our own outstanding code request → ONE `with_immediate`: CAS `BLOCKED →
///    GOING_ONLINE` / `ONLINE` ([`lift_block_tx`] — the drain never promotes a session-less
///    `GOING_ONLINE` register); exactly one row or the envelope rolls back (`Err`); plus a
///    CRITICAL lifted event. Not our tip → a WARNING kept event, mode untouched. An answer that
///    settles nothing → `Unavailable`, nothing written.
///
/// `Err` only for a database failure or a lift that found the register no longer
/// `BLOCKED` (nothing written).
pub async fn recheck(
    pool: &SqlitePool,
    fiscal_number: &str,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    asker: Asker,
) -> anyhow::Result<Recheck> {
    recheck_as(pool, fiscal_number, dps, fn_sign, asker, None).await
}

/// [`recheck`] with `actor` in the actor column of its lifted / kept row: `None` for the
/// start and the command line (as it always was), the admin page's name for the page. The
/// decision is the same.
pub async fn recheck_as(
    pool: &SqlitePool,
    fiscal_number: &str,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    asker: Asker,
    actor: Option<&str>,
) -> anyhow::Result<Recheck> {
    // (1) The register must be BLOCKED.
    let observed: Option<String> =
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    let Some(observed_mode) = observed else {
        return Ok(Recheck::NoNodeState);
    };
    if observed_mode != "BLOCKED" {
        return Ok(Recheck::NotBlocked { observed_mode });
    }

    // (2) The block must be the tip guard's, on a check that is not our tip.
    let cause = {
        let mut conn = pool.acquire().await?;
        block_cause(&mut conn, fiscal_number).await?
    };
    match cause {
        BlockCause::TipMismatch { .. } => {}
        BlockCause::Unrecorded => {
            return Ok(Recheck::NotTipMismatch {
                cause: "no recorded block event".to_string(),
            })
        }
        BlockCause::Other(cause) => return Ok(Recheck::NotTipMismatch { cause }),
    }

    // (3) An unresolved pending-apply reservation is the operator-completion surface.
    let pending_apply: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM delivery_reservation \
         WHERE fiscal_number = ? AND state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY' \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    if pending_apply.is_some() {
        return Ok(Recheck::PendingApply);
    }

    // (4) Our tip.
    let Some(expected) =
        fiscal_documents::last_submitted_server_fiscal_no(pool, fiscal_number).await?
    else {
        return Ok(Recheck::NoSubmittedTip);
    };

    // (5) ONE lastChk, outside any transaction (invariant #1).
    let asked = tax_answer::ask_whole(dps, fn_sign).await;
    if let Some(returned) = asked.as_probe() {
        // 2026-12-21 — a block left by an outstanding lost code-request answer: settled with
        // THIS answer first, as the start's guard does.
        crate::services::offline_sync::offline_code_replenish::settle_with_latest_check(
            pool,
            fiscal_number,
            &returned,
            crate::services::offline_sync::offline_code_replenish::TRIGGER_TIP_RECHECK,
        )
        .await;
    }
    let reading = read_tip(pool, fiscal_number, &asked, "tip_recheck").await?;
    if let Some(unanswered) = Unanswered::of(reading, &asked) {
        return Ok(Recheck::Unavailable {
            reason: unanswered.reason,
        });
    }
    let verdict = tip_consistency(reading, &asked.raw, &expected);
    if let Some(reason) = settles_nothing(&verdict) {
        return Ok(Recheck::Unavailable {
            reason: reason.to_string(),
        });
    }

    let (dps_last_chk_id, matched_by) = match verdict {
        TipConsistency::Consistent {
            dps_last_chk_id,
            matched_by,
        } => (dps_last_chk_id, matched_by.as_str()),
        // Outstanding: a granted one has returned above.
        TipConsistency::OwnOutstandingRequest {
            dps_last_chk_id, ..
        } => (dps_last_chk_id, MATCHED_BY_OWN_REQUEST),
        // Not our tip; what settles nothing has returned above.
        other => {
            let dps_last_chk_id = other.dps_last_chk_id().to_string();
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "expected_server_fiscal_no": expected,
                "dps_last_chk_id": dps_last_chk_id,
                "answer": reading.name(),
                "rationale": "tip recheck: the tax service's latest check is not our tip — the register stays BLOCKED",
            });
            audit_log::append(
                pool,
                "node_state",
                fiscal_number,
                asker.kept_event(),
                Severity::Warning,
                actor,
                Some(&payload.to_string()),
            )
            .await?;
            return Ok(Recheck::Kept {
                expected_server_fiscal_no: expected,
                dps_last_chk_id,
            });
        }
    };

    // (6) The lift: target mode + CAS + audit in ONE envelope.
    let fn_owned = fiscal_number.to_string();
    let expected_owned = expected.clone();
    let id_owned = dps_last_chk_id.clone();
    let lifted_event = asker.lifted_event();
    let actor_owned = actor.map(str::to_string);
    let mode_after: &'static str = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let mode_after = lift_block_tx(tx, &fn_owned).await?;
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "expected_server_fiscal_no": expected_owned,
                "dps_last_chk_id": id_owned,
                "matched_by": matched_by,
                "mode_before": "BLOCKED",
                "mode_after": mode_after,
            });
            audit_log::append_tx(
                tx,
                "node_state",
                &fn_owned,
                lifted_event,
                Severity::Critical,
                actor_owned.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<&'static str, anyhow::Error>(mode_after)
        })
    })
    .await?;
    Ok(Recheck::Lifted {
        expected_server_fiscal_no: expected,
        dps_last_chk_id,
        matched_by,
        mode_after,
    })
}

/// THE rule of a lifted block, in the caller's transaction: `BLOCKED → GOING_ONLINE` when the
/// register has an offline session to drain (`OPENING`/`OPEN`/`DRAINING`), else `BLOCKED → ONLINE`
/// (operator completion's rule). The mode after; `Err` — the register is no longer `BLOCKED`,
/// nothing is changed. The caller writes the row.
///
/// Called over no unresolved delivery reservation: a resting hold is not what a lifted block may
/// let go of ([`recheck`]'s step 3; `registration_check::lift_tx` stops the register over it
/// instead).
pub(crate) async fn lift_block_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> anyhow::Result<&'static str> {
    let active_session: Option<String> = sqlx::query_scalar(
        "SELECT state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await?;
    let mode_after = if active_session.is_some() {
        "GOING_ONLINE"
    } else {
        "ONLINE"
    };
    let moved =
        sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ? AND mode = 'BLOCKED'")
            .bind(mode_after)
            .bind(fiscal_number)
            .execute(&mut **tx)
            .await?
            .rows_affected();
    anyhow::ensure!(
        moved == 1,
        "the register left BLOCKED while it was rechecked (rows moved: {moved}) — nothing was \
         changed"
    );
    Ok(mode_after)
}

/// The start's recheck of ONE register, run by `App::reconcile_one_fn` BEFORE the register's
/// boot reconciliation, on the runtime path (`deps` present) with the tip guard enabled.
///
/// A register the guard blocked on another check than our tip is asked about once more: lifted → the normal
/// boot work follows (and the guard after it reports `TIP_GUARD_OK`); kept → it stays
/// `BLOCKED` and the boot preserves it. Every other register — not blocked, blocked for
/// another reason, a pending apply, no submitted tip — gets no wire call and no audit row,
/// exactly as before. An unreachable tax service leaves the block and does NOT fail the
/// start (offline-first). `Err` only for a database failure.
pub async fn recheck_at_boot(
    _guard: &super::ReconcileGuard<'_>,
    pool: &SqlitePool,
    fiscal_number: &str,
    deps: &super::RuntimeView<'_>,
) -> anyhow::Result<Recheck> {
    let outcome = recheck(pool, fiscal_number, deps.dps, deps.fn_sign, Asker::Boot).await?;
    match &outcome {
        Recheck::Lifted {
            matched_by,
            mode_after,
            ..
        } => tracing::info!(
            fiscal_number = %fiscal_number,
            matched_by = %matched_by,
            mode_after = %mode_after,
            "start: the tax service's latest check is ours — the tip-guard block is lifted"
        ),
        Recheck::Kept {
            expected_server_fiscal_no,
            dps_last_chk_id,
        } => tracing::info!(
            fiscal_number = %fiscal_number,
            expected_server_fiscal_no = %expected_server_fiscal_no,
            dps_last_chk_id = %dps_last_chk_id,
            "start: the tax service's latest check is still not our tip — the register stays BLOCKED"
        ),
        Recheck::Unavailable { reason } => tracing::info!(
            fiscal_number = %fiscal_number,
            reason = %reason,
            "start: a tip-guard block could not be checked with the tax service — the register \
             stays BLOCKED; rechecked at the next start"
        ),
        Recheck::NoNodeState
        | Recheck::NotBlocked { .. }
        | Recheck::NotTipMismatch { .. }
        | Recheck::PendingApply
        | Recheck::NoSubmittedTip => {}
    }
    Ok(outcome)
}
