//! B1 v1 — online-convergence tick (audit pass-2, item 3).
//!
//! Online documents resting in `SENT` / `KVT1` converge today ONLY on boot
//! (and an online `KVT1` never converges at all — the boot arm is
//! [`super::boot_phase::passive_hold_kvt1`], and drain serves only the offline
//! cohort).  On a 24/7 lane a receipt can hang in `KVT1` for days (OCF-5).
//! This module is the runtime owner that closes that gap: a periodic tick that,
//! for one FN, drives resting `SENT → (probe Match) → KVT1 → (evidence) → ACK`
//! by **reusing the existing recovery arms** — it invents no state transition
//! and opens no new write envelope.
//!
//! Reuse map (spec §2):
//! - `SENT`: the boot Sent-arm [`super::boot_phase::dispatch_sent_via_probe`]
//!   (same function, not a copy): the document → `Sent→Kvt1`; nothing of ours
//!   → manual reconciliation; anything else leaves it `SENT`.
//! - `KVT1`: the drain `Kvt1Reentry` confirm path
//!   [`crate::services::offline_sync::kvt2_confirm::confirm_drain_doc`] —
//!   `last_chk` → Acked(non-empty) → `kvt2_advance::advance_to_ack(.., Kvt1)`
//!   → ACK + inbox DONE; Hold(empty) → stays `KVT1` until the next tick.
//!
//! A `SENT` doc cascades `SENT → KVT1 → ACK` within ONE tick (SENT-handler
//! then KVT1-handler on the re-read row) — see spec §3c + test 1.
//!
//! Invariants:
//! - **#1** (no wire/crypto inside a write tx): the tick opens NO
//!   `with_immediate`; the wire calls (`last_chk`) live inside the reused arms,
//!   which already keep them strictly between their own committed envelopes.
//! - **#4** (idempotency): every advance is a CAS-guarded transition owned by
//!   the reused arms — a second tick on a converged doc is a no-op (test 6).
//! - **#8** (recovery preserves the state machine): no new transition; only the
//!   whitelisted arm functions move state.
//! - **SELECT-first**: an empty tick (or a non-`Online` FN) issues ZERO wire
//!   calls (tests 3, 4) — so no per-FN backoff is needed.
//!
//! The per-FN A4 write-path gate is acquired by the caller
//! ([`crate::app::App::converge_online_for_fn`]), serialising the tick against
//! the live write-path for that FN (invariant #2).

use sqlx::SqlitePool;

use crate::db::models::enums::{DocState, DocType, NodeMode, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, ShiftId};
use crate::db::repositories::fiscal_documents::{self, DocumentRow};
use crate::db::repositories::{audit_log, node_state};
use crate::db::types::{DbDocumentId, DbShiftId};
use crate::services::offline_sync::backlog_drain::EscalationOutcome;
use crate::services::offline_sync::kvt2_confirm::{self, ConfirmDrainOutcome, Kvt2ConfirmSource};

use super::boot_phase::{self, DispatchHistogram};
use super::tax_answer::Reading;
use super::RuntimeView;

const LOG_TARGET: &str = "prro::services::reconciliation::online_convergence";

/// Per-FN outcome counters for one tick (operator log surface).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickSummary {
    pub fiscal_number: String,
    /// FN was not `Online` (Offline / GoingOnline are drain / return-probe
    /// jurisdiction) — the tick read `node_state` and issued zero wire calls.
    pub mode_skipped: bool,
    /// Number of resting `SENT` / `KVT1` docs the SELECT returned this tick.
    pub scanned: usize,
    /// `SENT` docs advanced to `KVT1` this tick (probe Match).
    pub advanced_sent_to_kvt1: usize,
    /// `KVT1` docs (incl. ones just cascaded from `SENT`) finalised to `ACK`.
    pub acked_from_kvt1: usize,
    /// `SENT` / `KVT1` docs finalised to `ACK` because the tax service's latest check is a newer
    /// element of our own chain (`boot_phase::held_by_newer_chain_check`) — their own `lastChk`
    /// answer can never come back.
    pub acked_held_by_newer_chain_check: usize,
    /// `SENT` arm left the doc off the convergence ladder this tick
    /// (a check that is nothing of ours → manual reconciliation, or a hold at `SENT`).
    pub sent_not_converged: usize,
    /// `KVT1` confirm held (empty / transient `last_chk`) — doc stays `KVT1`.
    pub held_kvt1: usize,
    /// `KVT1` confirm held because its DPS `last_chk` tip was SUPERSEDED by a
    /// newer submitted doc (benign supersession per AUD-L5-1 / SEAM-B-3 /
    /// M2-N4) — doc stays `KVT1`, no error.  Distinct dashboard signal from
    /// `held_kvt1` (transient/empty hold) and from `errors` (structural drift).
    pub superseded_held_kvt1: usize,
    /// Per-doc errors that were logged-and-skipped (isolation).
    pub errors: usize,
    /// `KVT1`/`SENT` confirm hit a `ChainSeedMismatch` (chain-integrity breach)
    /// and the FN was escalated to `RequiresManualReconciliation` (AUD-L2-1b) —
    /// a distinct operator signal vs `errors` (per-doc isolation skips).
    pub chain_seed_mismatch_escalated: usize,
    /// T1 (RULING 1 / PRRO_GATE-eid) — a SHIFT-LIFECYCLE doc
    /// (`SHIFT_OPEN`/`Z_REPORT`/`SHIFT_CLOSE`) hit its BOUNDED superseded-hold
    /// (`SUPERSEDED_SHIFT_HOLD_TICKS` consecutive `SupersededHeld` ticks) and the
    /// FN was escalated to `RequiresManualReconciliation` this tick.  A stuck
    /// `Opening`/`Closing` shift wedges (can neither open nor close); RMR is the
    /// designed operator surface.  Distinct signal vs `superseded_held_kvt1`
    /// (the still-benign per-tick hold, incl. unbounded RECEIPT holds) and
    /// `chain_seed_mismatch_escalated` (chain-integrity breach).
    pub superseded_shift_bound_escalated: usize,
    /// A.3 PR-C — resting `ERROR_RETRYABLE` docs re-driven via `stage_send`
    /// this tick (policy verdict `Redrive`): ER→Sending→Sent, un-gating the FN.
    pub er_redriven: usize,
    /// A.3 PR-C — ER docs escalated to `RequiresManualReconciliation` this tick
    /// (policy `BudgetExhausted` / `EscalateManual` / `EscalateInconsistent`).
    pub er_escalated_to_manual: usize,
    /// A.3 PR-C — ER docs HELD this tick (policy `HoldProbeRequired` /
    /// `HoldIndeterminate`): the FN stays gated, audit-only (no state change).
    pub er_held: usize,
}

impl TickSummary {
    fn new(fiscal_number: &str) -> Self {
        Self {
            fiscal_number: fiscal_number.to_string(),
            ..Default::default()
        }
    }

    fn skipped_mode(fiscal_number: &str) -> Self {
        Self {
            fiscal_number: fiscal_number.to_string(),
            mode_skipped: true,
            ..Default::default()
        }
    }
}

/// Run one online-convergence tick for a single FN.
///
/// SELECT-first: reads `node_state` (mode-guard) and the read-only pending
/// list, and only touches the wire for docs actually resting in `SENT`/`KVT1`.
/// Per-doc failures are logged and skipped so one stuck doc cannot abort the
/// rest of the FN's cohort (spec §3d).
pub async fn run_tick_for_fn(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
) -> anyhow::Result<TickSummary> {
    // (b) mode-guard — Online only.  A missing node_state row means the FN was
    // never booted; there is nothing to converge (boot bootstraps it).
    //
    // M1 review item 5 (M1-05/M1-H2 ruling, 2026-06-11) — this `Online`-only
    // guard is LOAD-BEARING for concurrency: the convergence tick holds the
    // `fn_write_gate`, the offline drain holds the SEPARATE `reconcile_mutex`
    // (see `App::drain_offline_backlog_with`).  Both reuse the same SENT/KVT1
    // arms under non-overlapping locks, so mutual exclusion relies on this
    // mode-partition (drain ⇒ `GoingOnline`; convergence ⇒ `Online`) + per-row
    // CAS — NOT a shared lock.  Unification under `fn_gate` is deferred to A2.4.
    let Some(ns) = node_state::get(pool, fiscal_number).await? else {
        return Ok(TickSummary::new(fiscal_number));
    };
    if ns.mode != NodeMode::Online {
        return Ok(TickSummary::skipped_mode(fiscal_number));
    }

    // sweep SW-2 — RMR re-entry guard (AUD-K8-1 parity).  A FN escalated to
    // shift_state==RMR while mode stayed Online (Batch-C convergence / boot-KVT2
    // escalation leaves mode) is HALTED until operator resolution — it must NOT
    // re-probe its resting SENT/KVT1 siblings (wire-traffic on a halted FN).
    // SELECT-first: return an empty skip BEFORE the pending SELECT (zero wire).
    if ns.shift_state == ShiftState::RequiresManualReconciliation {
        return Ok(TickSummary::new(fiscal_number));
    }

    // (a) SELECT-first — reuse the read-only pending list and filter to the two
    // resting online states.  ZERO wire calls if nothing is resting.
    // A.3 PR-C — the ER (pre-SENT) cohort joins the resting set: an online
    // ErrorRetryable doc is a NON-ISSUED D5-gate blocker (it stalls every
    // successor on the FN), so the tick is its runtime re-driver (via
    // er_redrive_policy) — otherwise the gate would be an FN-wide stall until
    // reboot (only boot re-drives ER today).
    let resting: Vec<DocumentRow> = fiscal_documents::list_pending_for_fn(pool, fiscal_number)
        .await?
        .into_iter()
        .filter(|d| {
            matches!(
                d.state,
                DocState::Sent | DocState::Kvt1 | DocState::ErrorRetryable
            )
        })
        .collect();

    let mut summary = TickSummary::new(fiscal_number);
    summary.scanned = resting.len();
    if resting.is_empty() {
        return Ok(summary);
    }

    // (c)/(d) per-doc cascade with per-doc error isolation.
    for doc in resting {
        let doc_id = doc.document_id;
        if let Err(e) = converge_one_doc(pool, view, doc, &mut summary).await {
            tracing::warn!(
                target: LOG_TARGET,
                fiscal_number,
                document_id = ?doc_id,
                error = ?e,
                "online-convergence: doc skipped this tick (per-doc isolation)"
            );
            summary.errors += 1;
        }
    }
    Ok(summary)
}

/// bd `PRRO_GATE-6bj` step 2 — converge ONE document `SENT → KVT1 → ACK` with the same arms as
/// the tick, right after an `Accepted` hold resolution (`held_resolution::converge_after_accept`),
/// so the next sale cannot supersede its `lastChk` first.
///
/// Same guards as [`run_tick_for_fn`] (node `Online`, no RMR shift), and only a `SENT` / `KVT1`
/// row: an `ERROR_RETRYABLE` sibling is NOT re-driven here, so this never calls `send_chk`. The
/// caller holds the register's write lease. A document not resting `SENT` / `KVT1` is a no-op.
///
/// Returns what the tax service's answer said about a `SENT` document; `None` — it was not asked
/// about as one. What became of the document is in the ledger.
pub async fn converge_document(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    document_id: DocumentId,
) -> anyhow::Result<Option<Reading>> {
    let Some(ns) = node_state::get(pool, fiscal_number).await? else {
        return Ok(None);
    };
    if ns.mode != NodeMode::Online || ns.shift_state == ShiftState::RequiresManualReconciliation {
        return Ok(None);
    }
    let Some(doc) = fiscal_documents::list_pending_for_fn(pool, fiscal_number)
        .await?
        .into_iter()
        .find(|d| d.document_id == document_id)
    else {
        return Ok(None);
    };
    // Explicit, not folded into the lookup: ONLY a `SENT` / `KVT1` row converges here (an
    // `ERROR_RETRYABLE` one would be a re-send, which this path must never make).
    if !matches!(doc.state, DocState::Sent | DocState::Kvt1) {
        return Ok(None);
    }
    converge_one_doc(pool, view, doc, &mut TickSummary::new(fiscal_number)).await
}

/// Cascade one doc `SENT → KVT1 → ACK` using the reused arms.  A `SENT` doc
/// runs the SENT-handler, is re-read, and (if it advanced to `KVT1`) falls
/// through to the KVT1-handler in the same tick; a `KVT1` doc runs only the
/// KVT1-handler.  Returns what the SENT-handler's question was answered.
async fn converge_one_doc(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    doc: DocumentRow,
    summary: &mut TickSummary,
) -> anyhow::Result<Option<Reading>> {
    let doc_id = doc.document_id;
    let fiscal_number = doc.fiscal_number.clone();
    let mut doc = doc;

    // A.3 PR-C — ER resolver branch.  An `ErrorRetryable` doc is a non-issued
    // D5-gate blocker, NOT part of the SENT→KVT1→ACK convergence cascade; route
    // it through `er_redrive_policy` and return.  (A `Redrive` that advances the
    // doc to `Sent` un-gates the FN; the next tick converges Sent→ACK.)
    if doc.state == DocState::ErrorRetryable {
        converge_error_retryable_doc(pool, view, &doc, summary).await?;
        return Ok(None);
    }
    let mut told = None;

    // SENT-handler — the boot Sent-arm, invoked outside boot (same function).
    if doc.state == DocState::Sent {
        let mut hist = DispatchHistogram::default();
        told = boot_phase::dispatch_sent_via_probe(pool, view, &doc, &mut hist).await?;
        // Completed `SENT → ACK` by the arm itself (the tax service's latest check is a newer
        // element of our chain): nothing left for the KVT1-handler.
        if hist.sent_held_by_newer_chain_check > 0 {
            summary.acked_held_by_newer_chain_check += 1;
            return Ok(told);
        }
        // Re-read to observe the committed advance (Sent → Kvt1 on Match) via
        // the read-only pending list.  NB (architect review fix): Mismatch CASes
        // the doc to `REQUIRES_MANUAL_RECONCILIATION`, which is NOT in the
        // pending-list state filter — so a vanished doc here is the EXPECTED
        // Mismatch outcome (the arm already audited the escalation), not just a
        // defensive race branch.  Count it as not-converged for the tick log.
        let Some(reread) = fiscal_documents::list_pending_for_fn(pool, &fiscal_number)
            .await?
            .into_iter()
            .find(|d| d.document_id == doc_id)
        else {
            // Mismatch → REQUIRES_MANUAL_RECONCILIATION left the pending cohort
            // (or, defensively, a concurrent delete).  The arm owns the audit
            // trail; the tick only records the non-convergence.
            summary.sent_not_converged += 1;
            return Ok(told);
        };
        doc = reread;
        if doc.state == DocState::Kvt1 {
            summary.advanced_sent_to_kvt1 += 1;
            // fall through to the KVT1-handler — cascade within this tick.
        } else {
            // The arm left it where it is: SENT, or manual reconciliation.
            summary.sent_not_converged += 1;
            return Ok(told);
        }
    }

    // KVT1-handler — the drain Kvt1Reentry confirm path (same function).
    if doc.state == DocState::Kvt1 {
        let Some(sfn) = doc.server_fiscal_no.clone() else {
            // KVT1 ALWAYS implies server_fiscal_no was stamped at SENT (stage_send
            // 4-b invariant).  A NULL here is a structural breach — surface as a
            // per-doc error so the isolation path logs it and moves on.
            anyhow::bail!(
                "online-convergence: KVT1 doc {doc_id:?} has NULL server_fiscal_no \
                 (stage_send 4-b stamp invariant breach)"
            );
        };
        match kvt2_confirm::confirm_drain_doc(
            pool,
            view.dps,
            &doc,
            &sfn,
            view.fn_sign,
            Kvt2ConfirmSource::Kvt1Reentry,
            // No fresh wire attempt this tick (Kvt1Reentry issues only last_chk).
            None,
        )
        .await?
        {
            // `AdvancedOverLostRequest` stops the DRAIN only: online the outstanding request is
            // settled before the next document (`offline_code_replenish::settle_before_document`).
            ConfirmDrainOutcome::Advanced | ConfirmDrainOutcome::AdvancedOverLostRequest => {
                summary.acked_from_kvt1 += 1
            }
            // An answer that is behind (nothing at all, one of our own OLDER taken documents, what
            // stood before this one) is a hold too: the document stays `KVT1`, recorded, and is
            // asked about again on the next pass, as the SENT probe does.
            ConfirmDrainOutcome::HoldFnDrain { .. }
            | ConfirmDrainOutcome::AnswerBehindHeld { .. } => summary.held_kvt1 += 1,
            ConfirmDrainOutcome::SupersededHeld => {
                // The newer check may prove this document held (a newer element of our own
                // chain): then it completes with the KVT1 evidence it already has, instead of
                // resting `KVT1` for good (its own `lastChk` answer can never come back) and
                // blocking the shift's Z quiescence.
                let proof = complete_kvt1_held_by_newer_chain_check(pool, view, &doc, &sfn).await?;
                if proof == ChainProof::Completed {
                    summary.acked_held_by_newer_chain_check += 1;
                    return Ok(told);
                }
                // **AUD-L5-1 (2026-06-14)**: a resting KVT1 whose DPS last_chk
                // tip was superseded by a newer submitted doc is a BENIGN hold,
                // NOT an error.  Kvt1Reentry is now superseded-capable
                // (kvt2_confirm fetch-gate widened); confirm_drain_doc already
                // emitted the TIP_SUPERSEDED (Warning) audit + left the doc at
                // KVT1 (no CAS).  The online tick has NO chain-head (unlike the
                // offline drain, which escalates Manual per ruling B over the
                // same outcome), so we HOLD and count a distinct dashboard
                // signal.  No doc-state change here.
                summary.superseded_held_kvt1 += 1;

                // T1 (RULING 1 / PRRO_GATE-eid) — BOUNDED hold for SHIFT-
                // LIFECYCLE docs.  A held SHIFT_OPEN / Z_REPORT / SHIFT_CLOSE
                // wedges the shift in `Opening`/`Closing` (can neither open nor
                // close, compounding the shift time-limit).  Receipts (SELL/
                // RETURN) stay UNBOUNDED-benign (AUD-L5-1 verbatim): a held
                // receipt does not wedge the shift.  For a shift-lifecycle doc we
                // increment a DURABLE (audit-derived, crash-safe) per-doc
                // superseded-held tick counter and, at
                // `SUPERSEDED_SHIFT_HOLD_TICKS`, escalate the FN to
                // `RequiresManualReconciliation` via the SAME escalate CAS the
                // ChainSeedMismatch arm uses (doc state untouched).  A confirm-
                // success on a later tick advances the doc to ACK ⇒ it leaves
                // the pending cohort ⇒ the counter is never revisited (reset).
                //
                // Only a tick that LEARNT the proof does not hold counts: a proof
                // that could not be asked (`NotAsked`) says nothing about a wedge —
                // the hold above, and no marker row.
                if proof == ChainProof::NotProven
                    && matches!(
                        doc.doc_type,
                        DocType::ShiftOpen | DocType::ZReport | DocType::ShiftClose
                    )
                {
                    let escalated =
                        handle_superseded_shift_hold(pool, &fiscal_number, &doc).await?;
                    if escalated {
                        summary.superseded_shift_bound_escalated += 1;
                    }
                }
            }
            ConfirmDrainOutcome::ChainSeedMismatch { document_id } => {
                // **AUD-L2-1b (2026-06-14)**: the Kvt2→Ack step hit a chain-seed
                // breach (node_state seed != doc.previous_hash, online-origin).
                // confirm_drain_doc committed Envelope 1 (Kvt1→Kvt2) and rolled
                // back the finalize, so the doc rests at KVT2.  Escalate the FN to
                // Manual (durable operator surface) instead of a silent per-doc
                // isolation skip.  Re-read node_state for the shift context (the
                // tick's `ns` is not threaded down here); escalate is idempotent
                // so a re-ticking FN already at RMR is a clean no-op.
                let ns = node_state::get(pool, &fiscal_number)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "online-convergence: node_state row vanished for \
                         {fiscal_number} during ChainSeedMismatch escalation"
                        )
                    })?;
                match crate::services::offline_sync::backlog_drain::escalate_fn_to_manual_recon(
                    pool,
                    &fiscal_number,
                    &ns,
                    document_id,
                    "chain_seed_mismatch",
                    0,
                    "CONVERGE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL",
                    "CONVERGE_CHAIN_SEED_MISMATCH_NO_SHIFT",
                )
                .await?
                {
                    EscalationOutcome::Escalated => summary.chain_seed_mismatch_escalated += 1,
                    // sweep SW-3: residual SEAM-D-1 mirror-desync (the tick's shift
                    // is normally Opened/escalatable).  The no-shift audit is the
                    // operator surface; the FN was NOT CAS'd to RMR → NOT counted as
                    // an escalation.  Proceed (per-doc isolation).
                    EscalationOutcome::NoEscalatableShift => {}
                }
            }
        }
    }
    Ok(told)
}

/// The audit `event_type` of a `KVT1` document completed because the tax service's latest check is
/// a newer element of our own chain ([`complete_kvt1_held_by_newer_chain_check`]).
pub const KVT1_HELD_BY_NEWER_CHAIN_CHECK_EVENT: &str = "KVT1_HELD_BY_NEWER_CHAIN_CHECK";

/// What one tick learnt from the chain proof of a superseded `KVT1` document
/// ([`complete_kvt1_held_by_newer_chain_check`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainProof {
    /// Proven: the document went `KVT1 → ACK`.
    Completed,
    /// The proof cannot hold (our delivered tip is not strictly newer than the document — not even
    /// asked; no `KVT1_RAW` evidence row) or did not hold on an answer that can be read.
    NotProven,
    /// Nothing learnt against the document, so nothing counted: the second `lastChk` said nothing
    /// about what the tax service holds (no answer, an error status, `-3` / `-4`, a body that does
    /// not decode, a check that cannot be opened), or is late — empty, what stood before the
    /// document, one of our older ones, a request of ours, a document of ours a person has yet to
    /// rule on. A late answer never walks a shift to manual reconciliation.
    NotAsked,
}

/// The KVT1 twin of the SENT probe's chain proof: a `KVT1` document whose confirm came back
/// `SupersededHeld` (the latest check is a newer submitted document of ours, matched by id).
///
/// The confirm path does not hand back the check's content, so this asks `lastChk` once more —
/// read-only, outside every transaction (invariant #1), only on a superseded hold — and decides with
/// the SAME proof as the SENT probe ([`boot_phase::held_by_newer_chain_check`]: the check's content
/// is our delivered chain tip, strictly newer than this document).  Proven →
/// [`complete_kvt1_by_chain_proof`].  Not proven → the caller keeps its existing superseded hold; a
/// tick of the T1 bound ([`ChainProof::NotProven`]) is only an answer that can be read and does not
/// prove the chain — a foreign check, a later document of ours that is not our tip, one a person
/// ruled out, one never owed, a definite refusal of the question.  Everything else is
/// [`ChainProof::NotAsked`].
async fn complete_kvt1_held_by_newer_chain_check(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    doc: &DocumentRow,
    server_fiscal_no: &str,
) -> anyhow::Result<ChainProof> {
    use super::tax_answer::{Content, Raw, RequestState};
    // A proof needs our delivered chain tip to be strictly newer than this document (the check's
    // content must equal it and differ from this document's own).  If locally it is not, no
    // `lastChk` answer can prove anything — do not ask (no wire call that cannot succeed).
    let Some(own) = doc.unsigned_xml_sha256 else {
        return Ok(ChainProof::NotProven);
    };
    let delivered =
        fiscal_documents::delivered_chain_tip_unsigned_xml_sha256(pool, &doc.fiscal_number).await?;
    if delivered.is_none_or(|tip| tip.as_slice() == own.as_slice()) {
        return Ok(ChainProof::NotProven);
    }
    let asked = super::tax_answer::ask_whole(view.dps, view.fn_sign).await;
    let about = super::tax_answer_rows::read_about_document(
        pool,
        &doc.fiscal_number,
        doc.document_id,
        &asked,
        "kvt1_chain_proof",
    )
    .await?;
    // The proof is the check's content: one that does not open proves nothing either way, whatever
    // number it came under.
    if matches!(
        asked.raw,
        Raw::Check {
            content: Content::Unopenable,
            ..
        }
    ) {
        return Ok(ChainProof::NotAsked);
    }
    match about.reading {
        Reading::NoAnswer | Reading::SaysNothing(_) => return Ok(ChainProof::NotAsked),
        // An answer that is late, or names something not settled yet: it does not prove the chain
        // and says nothing against it.
        Reading::Empty { .. }
        | Reading::This
        | Reading::Predecessor
        | Reading::OwnBehind { .. }
        | Reading::OwnUndecided { .. }
        | Reading::OwnRequest {
            state: RequestState::Superseded,
        } => return Ok(ChainProof::NotAsked),
        // The question refused with a definite code is an answer.
        Reading::Refused { .. }
        | Reading::OwnLater { .. }
        | Reading::OwnRequest { .. }
        | Reading::OwnRuledOut { .. }
        | Reading::OwnNeverOwed { .. }
        | Reading::Foreign => {}
    }
    let Some(check) = asked.as_probe() else {
        return Ok(ChainProof::NotProven);
    };
    if boot_phase::held_by_newer_chain_check(pool, doc, &check).await?
        && complete_kvt1_by_chain_proof(pool, doc, server_fiscal_no, asked.check_id()).await?
    {
        return Ok(ChainProof::Completed);
    }
    // A code request of ours is settled by the request's own rule, never by this bound.
    Ok(match about.reading {
        Reading::OwnRequest { .. } => ChainProof::NotAsked,
        _ => ChainProof::NotProven,
    })
}

/// Complete a `KVT1` document the chain check has proven the tax service holds: the
/// [`KVT1_HELD_BY_NEWER_CHAIN_CHECK_EVENT`] row, then `KVT1 → ACK` with the document's OWN
/// `KVT1_RAW` — no send, the evidence unchanged.  `false` — it has no such evidence, nothing
/// written.  Shared by the superseded hold above and by the confirmation of a `KVT1` document over a
/// code request of ours (`kvt2_confirm`).
pub(crate) async fn complete_kvt1_by_chain_proof(
    pool: &SqlitePool,
    doc: &DocumentRow,
    server_fiscal_no: &str,
    dps_tip_id: &str,
) -> anyhow::Result<bool> {
    let own_kvt1_raw: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT content FROM document_files WHERE document_id = ? AND kind = 'KVT1_RAW'",
    )
    .bind(crate::db::types::DbDocumentId(doc.document_id))
    .fetch_optional(pool)
    .await?;
    let Some(own_kvt1_raw) = own_kvt1_raw.filter(|bytes| !bytes.is_empty()) else {
        return Ok(false);
    };
    let id_hex = crate::services::write_path::types::hex_encode_lower(doc.document_id.as_bytes());
    let payload = serde_json::json!({
        "document_id": id_hex,
        "doc_lnd": doc.lnd,
        "server_fiscal_no": server_fiscal_no,
        "dps_tip_id": dps_tip_id,
        "kvt1_raw_is": "this document's own (persisted when its probe matched), unchanged",
        "rationale":
            "KVT1 doc superseded: the tax service's latest check is our delivered chain tip, or a code request of ours made after this document, strictly newer than it; it chain-checks every check it takes, so it holds this document — completed KVT1 -> ACK, no send",
    });
    audit_log::append(
        pool,
        "fiscal_document",
        &id_hex,
        KVT1_HELD_BY_NEWER_CHAIN_CHECK_EVENT,
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    crate::services::write_path::kvt2_advance::advance_to_ack(
        pool,
        doc.document_id,
        own_kvt1_raw,
        server_fiscal_no,
        DocState::Kvt1,
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!("chain-proven KVT1 doc {:?} -> ACK: {e}", doc.document_id))?;
    Ok(true)
}

// ─── T1 (RULING 1 / PRRO_GATE-eid) — bounded superseded-hold for shift docs ───

/// Bound on consecutive `SupersededHeld` ticks for a SHIFT-LIFECYCLE doc before
/// the FN escalates to `RequiresManualReconciliation` (RULING 1.3).  Default 5:
/// deliberately `> HOLD_INDETERMINATE_CRITICAL_TICKS (=3)` because supersession
/// has a benign self-resolution path (the superseding doc settles → the KVT
/// confirm succeeds within 1-2 ticks on healthy traffic), so a bound must NOT
/// fire on normal traffic — it fires only on a genuine wedge (a shift stuck in
/// `Opening`/`Closing` that can neither open nor close).  Tunable const.
const SUPERSEDED_SHIFT_HOLD_TICKS: i64 = 5;

/// Per-tick durable marker for a shift-doc superseded hold — its COUNT is the
/// crash-safe bound (audit-derived, no schema churn; mirrors
/// `count_converge_indeterminate_audits`).  Distinct from `TIP_SUPERSEDED` (the
/// benign hold that `confirm_drain_doc` emits for ALL superseded docs incl.
/// receipts) so the shift-doc bound counter cannot be conflated with the
/// receipt-arm signal.
const CONVERGE_SUPERSEDED_SHIFT_HELD: &str = "CONVERGE_SUPERSEDED_SHIFT_HELD";

/// The dedicated escalation event (RULING 1.4) — doc-keyed, carries the full
/// `{document_id, doc_type, held_ticks}` forensic so operators distinguish this
/// from chain-seed / indeterminate escalations.  Emitted EXACTLY ONCE per
/// escalation (the shared CAS audit below uses a DISTINCT shift-keyed event so
/// this contract event is not double-counted).
const CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL: &str =
    "CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL";
/// The shift-keyed CAS audit event inside `escalate_fn_to_manual_recon` (the
/// canonical shift→RMR operator surface, parity with the ChainSeedMismatch
/// arm's `CONVERGE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL`).  Kept DISTINCT from
/// the doc-keyed contract event above so neither is conflated.
const CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS: &str = "CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS";
/// The no-escalatable-shift fallback event for the bound (parity with the
/// ChainSeedMismatch arm's `CONVERGE_CHAIN_SEED_MISMATCH_NO_SHIFT`).
const CONVERGE_SUPERSEDED_SHIFT_NO_SHIFT: &str = "CONVERGE_SUPERSEDED_SHIFT_NO_SHIFT";

/// One shift-lifecycle superseded-held tick (T1).  Records the DURABLE per-doc
/// held-tick marker, then — if the accrued count reaches
/// `SUPERSEDED_SHIFT_HOLD_TICKS` — escalates the FN to Manual via the shared
/// `escalate_fn_to_manual_recon` CAS (doc state untouched).  Returns `true` iff
/// the FN was escalated this tick.
///
/// Only a document of the register's CURRENT shift counts: the escalation moves the current
/// shift, and a document of any other shift (an old Z resting `KVT1` under the next shift)
/// wedges nothing of it.  Such a document — and one with no shift, or a register with no
/// current shift — rests like a receipt's benign hold: nothing is written here.
///
/// Durability: the bound is the COUNT of `CONVERGE_SUPERSEDED_SHIFT_HELD` audit
/// rows for the doc — a crash between ticks is transparent (the rows persist;
/// the count on reboot equals the pre-reboot count).  No in-memory tick state.
///
/// Idempotency (INV #4): `escalate_fn_to_manual_recon` is a narrow no-op once
/// the shift is already RMR, so a doc that keeps returning `SupersededHeld`
/// after the bound has fired does not re-escalate or flood the ledger (the SW-2
/// RMR-re-entry guard in `run_tick_for_fn` also short-circuits the whole FN once
/// its shift is RMR, so subsequent ticks never reach this arm).
///
/// Recovery (INV #8): NO new state transition is invented — the doc rests where
/// it is; the ONLY state change is the whitelisted shift→RMR CAS the arm reuses.
async fn handle_superseded_shift_hold(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc: &DocumentRow,
) -> anyhow::Result<bool> {
    let doc_id = doc.document_id;
    let entity = doc_hex(doc_id);

    // 0) The bound is the current shift's own — before anything is written.  This read
    //    is also the shift context of the escalation below (the caller holds the
    //    register's write lease: nothing moves the shift in between).
    let Some(ns) = node_state::get(pool, fiscal_number).await? else {
        anyhow::bail!(
            "online-convergence: node_state row vanished for {fiscal_number} \
             during a superseded-shift hold"
        );
    };
    let own_shift = shift_of_document(pool, doc_id).await?;
    if own_shift.is_none() || own_shift != ns.current_shift_id {
        return Ok(false);
    }

    // 1) Record this tick's durable held marker (the audit-derived counter).
    let held_marker = serde_json::json!({
        "document_id": entity,
        "doc_type": doc.doc_type.as_str(),
        "branch": "converge-superseded-shift-held",
    });
    audit_log::append(
        pool,
        "fiscal_document",
        &entity,
        CONVERGE_SUPERSEDED_SHIFT_HELD,
        Severity::Warning,
        None,
        Some(&held_marker.to_string()),
    )
    .await?;

    // 2) Read the accrued count (including THIS tick's just-appended row).  The
    //    bound fires exactly at `SUPERSEDED_SHIFT_HOLD_TICKS`.
    let held_ticks = count_converge_superseded_shift_held_audits(pool, &entity).await?;
    if held_ticks < SUPERSEDED_SHIFT_HOLD_TICKS {
        return Ok(false);
    }

    // 3) Bound reached → escalate the FN to Manual via the shared CAS.
    let payload = serde_json::json!({
        "document_id": entity,
        "doc_type": doc.doc_type.as_str(),
        "held_ticks": held_ticks,
    });
    match crate::services::offline_sync::backlog_drain::escalate_fn_to_manual_recon(
        pool,
        fiscal_number,
        &ns,
        doc_id,
        "superseded_shift_bound",
        held_ticks as usize,
        CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS,
        CONVERGE_SUPERSEDED_SHIFT_NO_SHIFT,
    )
    .await?
    {
        EscalationOutcome::Escalated => {
            // Emit the CONTRACT event (RULING 1.4): doc-keyed, carrying the full
            // {document_id, doc_type, held_ticks} forensic.  The shared CAS audit
            // above is shift-keyed under a DISTINCT event; this is the single,
            // un-conflatable operator surface for the T1 bound.
            audit_log::append(
                pool,
                "fiscal_document",
                &entity,
                CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL,
                Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok(true)
        }
        // Parity with the ChainSeedMismatch arm (sweep SW-3): a non-escalatable
        // shift emits the no-shift audit (operator surface) but is NOT counted as
        // an escalation.  Proceed (per-doc isolation).
        EscalationOutcome::NoEscalatableShift => Ok(false),
    }
}

/// The shift a document was minted in (`None`: a document with no shift, or no such row).
/// Pool-bound read ([`DocumentRow`] does not carry it).
async fn shift_of_document(
    pool: &SqlitePool,
    document_id: DocumentId,
) -> sqlx::Result<Option<ShiftId>> {
    let shift: Option<Option<DbShiftId>> =
        sqlx::query_scalar("SELECT shift_id FROM fiscal_documents WHERE document_id = ?")
            .bind(DbDocumentId(document_id))
            .fetch_optional(pool)
            .await?;
    Ok(shift.flatten().map(|s| s.0))
}

/// Count prior `CONVERGE_SUPERSEDED_SHIFT_HELD` audit rows for a doc — the
/// durable per-doc tick counter backing the T1 bound (no schema churn: the audit
/// trail IS the counter; mirrors `count_converge_indeterminate_audits`).
async fn count_converge_superseded_shift_held_audits(
    pool: &SqlitePool,
    entity: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE entity_type = 'fiscal_document' AND entity_id = ? AND event_type = ?",
    )
    .bind(entity)
    .bind(CONVERGE_SUPERSEDED_SHIFT_HELD)
    .fetch_one(pool)
    .await
}

// ─── A.3 PR-C — ER (pre-SENT) resolver ───────────────────────────────────────

/// Consecutive `HoldIndeterminate` ticks before the audit escalates
/// `Warning → Critical`.  `HoldIndeterminate` means the durable `retry_class`
/// is missing (no `transport_trace` row / NULL / unrecognized) — re-driving is
/// impossible, but the indeterminacy MAY resolve if a late-arriving trace
/// lands.  `N = 3` grants two grace ticks (Warning) before surfacing a CRITICAL
/// operator ticket — ambiguous-wire is a manual-recon family (CLAUDE.md), so a
/// prompt-but-not-spammy escalation is correct (this is a HOLD, never a spin:
/// the doc is not re-driven and the FN stays gated regardless of severity).
const HOLD_INDETERMINATE_CRITICAL_TICKS: i64 = 3;

const CONVERGE_ER_HOLD_INDETERMINATE: &str = "CONVERGE_ER_HOLD_INDETERMINATE";
const CONVERGE_ER_PROBE_DEFERRED: &str = "CONVERGE_ER_PROBE_DEFERRED";
// CS-3 S7-1 (R6): `CONVERGE_ER_REDRIVE_ERROR` audit constant removed — the ER re-wire branch that
// emitted it was deleted (transient ER now escalates to RMR, no re-wire, no redrive-error event).

fn doc_hex(doc_id: DocumentId) -> String {
    use std::fmt::Write;
    doc_id.as_bytes().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Resolve one resting `ErrorRetryable` doc via the EXISTING `er_redrive_policy`
/// (no policy-semantics change — the tick only ROUTES around its verdicts):
///   - `Redrive` → `stage_send::run` (the boot re-drive mechanism, now in the
///     tick): ErrorRetryable→Sending→Sent; the sfn stamp at the Sending→Sent
///     CAS makes the doc ISSUED ⇒ the D5 gate opens.
///   - `BudgetExhausted` / `EscalateManual` / `EscalateInconsistent` → escalate
///     the doc to `RequiresManualReconciliation` (reuse the boot CAS).
///   - `HoldProbeRequired` → HOLD + Warning audit (submit-time `last_chk`
///     reconciliation is deferred to M5, same as boot).
///   - `HoldIndeterminate` → fail-closed HOLD: the FN stays gated (doc
///     unchanged) + an audit that escalates Warning→Critical after N ticks.
///
/// Per-doc isolation: a `Redrive` `stage_send` error audits + counts, never
/// aborts the FN's cohort (the caller's per-doc guard also catches a bubbled
/// `Err`).  No wire/crypto inside a write tx (INV #1): `stage_send` and the
/// escalate CAS own their own envelopes; audit appends are pool-bound.
async fn converge_error_retryable_doc(
    pool: &SqlitePool,
    // CS-3 S7-1 (R6): escalation-only now — the transient re-wire arm (`stage_send::run`) was
    // deleted, so the DPS view is intentionally unused. Kept for signature stability with the
    // online convergence dispatch call-site; full param drop deferred to the R7 sweep.
    _view: &RuntimeView<'_>,
    doc: &DocumentRow,
    summary: &mut TickSummary,
) -> anyhow::Result<()> {
    use crate::services::reconciliation::er_redrive_policy::{
        evaluate_er_redrive, ErRedriveDecision,
    };
    use crate::services::write_path::error_routing::RetryClass;

    let doc_id = doc.document_id;
    let entity = doc_hex(doc_id);

    match evaluate_er_redrive(pool, doc_id).await? {
        // CS-3 S7-1 (R6): the `Redrive` arm is DELETED — a transient ErrorRetryable no longer
        // re-invokes `stage_send::run` (a second wire for an already CALL_STARTED doc =
        // double-issue). `evaluate_er_redrive` now returns `EscalateManual { TransientRetry }`,
        // handled by the EscalateManual arm below → RMR.
        ErRedriveDecision::BudgetExhausted { .. } => {
            boot_phase::cas_error_retryable_to_manual_reconciliation(
                pool,
                doc_id,
                RetryClass::TransientRetry.as_str(),
                Severity::Error,
            )
            .await?;
            summary.er_escalated_to_manual += 1;
        }
        ErRedriveDecision::EscalateManual { class } => {
            boot_phase::cas_error_retryable_to_manual_reconciliation(
                pool,
                doc_id,
                class.as_str(),
                Severity::Error,
            )
            .await?;
            summary.er_escalated_to_manual += 1;
        }
        ErRedriveDecision::EscalateInconsistent { class } => {
            boot_phase::cas_error_retryable_to_manual_reconciliation(
                pool,
                doc_id,
                class.as_str(),
                Severity::Critical,
            )
            .await?;
            summary.er_escalated_to_manual += 1;
        }
        ErRedriveDecision::HoldProbeRequired => {
            let payload = serde_json::json!({
                "document_id": entity,
                "branch": "converge-er-hold",
                "retry_class": "ProbeRequired",
            });
            audit_log::append(
                pool,
                "fiscal_document",
                &entity,
                CONVERGE_ER_PROBE_DEFERRED,
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            summary.er_held += 1;
        }
        ErRedriveDecision::HoldIndeterminate => {
            // Fail-closed HOLD: the FN stays gated (doc unchanged).  Escalate the
            // audit Warning→Critical once N consecutive HoldIndeterminate ticks
            // have accrued (durable evidence missing → operator triage surface).
            let prior = count_converge_indeterminate_audits(pool, &entity).await?;
            let severity = if prior + 1 >= HOLD_INDETERMINATE_CRITICAL_TICKS {
                Severity::Critical
            } else {
                Severity::Warning
            };
            let payload = serde_json::json!({
                "document_id": entity,
                "branch": "converge-er-hold",
                "retry_class": "indeterminate",
                "tick_no": prior + 1,
            });
            audit_log::append(
                pool,
                "fiscal_document",
                &entity,
                CONVERGE_ER_HOLD_INDETERMINATE,
                severity,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            summary.er_held += 1;
        }
    }
    Ok(())
}

/// Count prior `CONVERGE_ER_HOLD_INDETERMINATE` audit rows for a doc — the
/// durable per-doc tick counter backing the Warning→Critical escalation (no
/// schema churn: the audit trail IS the counter).
async fn count_converge_indeterminate_audits(pool: &SqlitePool, entity: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE entity_type = 'fiscal_document' AND entity_id = ? AND event_type = ?",
    )
    .bind(entity)
    .bind(CONVERGE_ER_HOLD_INDETERMINATE)
    .fetch_one(pool)
    .await
}
