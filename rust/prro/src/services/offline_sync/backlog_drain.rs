//! W9b backlog drain orchestration — types, API-level invariants,
//! orchestrator skeleton, and per-doc loop (Commits 2-4).
//!
//! This module is shipped in stages:
//!
//! - **Commit 2** — pure types: [`W12ConfirmOutcome`] typed seam,
//!   [`DrainSummary`] with private counters + invariant-enforcing
//!   API, [`FinalizeEligibility`] decision enum, [`failure_class_for`]
//!   stable-string taxonomy.
//! - **Commit 3** — orchestrator skeleton: pure-function entry that
//!   reads prerequisites (mode, backlog, offline session state),
//!   transitions session Open → Draining via inline `with_immediate`
//!   envelope, emits `OFFLINE_DRAIN_STARTED` audit.
//! - **Commit 4 (this file, [`drain`])** — per-doc loop: iterates the
//!   backlog in strict `lnd ASC` order, invokes `stage_send::run`,
//!   then routes Sent outcome through the W12 chain (see W12
//!   subsection below).  Audits per-doc `OFFLINE_DRAIN_KVT2_ADVANCED`
//!   (Envelope 1a) + `STAGE_FINALIZE_ACK` (Envelope 2) on Acked path;
//!   `OFFLINE_DRAIN_DOC_FAILED` on stage_send failures.  Routes
//!   manual-recon-class failures on pending-drain shifts to
//!   `RequiresManualReconciliation` and halts the drain (per spec
//!   amendment 2026-05-21 and `LEGAL_INVARIANTS.md` §INV-19).
//!   Sibling-continue applies ONLY to per-doc failures on
//!   non-pending-drain shifts.
//! - **Commits 5-7** — widen walker to the unfinished cohort
//!   (`OFFLINE_LOCAL_ACK | SENT | KVT1 | ERROR_RETRYABLE | KVT2`
//!   post W12 Commit 3), add lastChk pre-flight, add the
//!   finalization branch, and add the App entry.
//!
//! ## M3b W12 wiring (2026-05-22)
//!
//! - **W12 Commit 3** widens drain cohort to include `KVT2` (post-
//!   crash advance via `stage_finalize::run` per
//!   `process_via_w12_kvt2_advance`).
//! - **W12 Commit 4b** wires `process_via_stage_send` Sent branch to
//!   `kvt2_confirm::confirm_drain_doc(SentFresh, ...)` —
//!   Envelope 1a (Kvt1Raw + Sent→Kvt1 + Kvt1→Kvt2 + KVT2_ADVANCED
//!   audit) + Envelope 2 (`stage_finalize::run` Kvt2→Ack).
//!   Non-Acked outcomes emit `KVT2_CONFIRM_HOLD` (Warning) or
//!   `KVT2_CONFIRM_STRUCTURAL_DRIFT` (Error) audit-only envelope
//!   before `BootError::Internal` halt per plan §311 +
//!   MED-PR70-R12-01.
//! - **W12 Commit 5** wires Kvt1Reentry source via
//!   `process_via_w12_only` → `kvt2_confirm::confirm_drain_doc(
//!   Kvt1Reentry, ...)` → Envelope 1b (Kvt1Raw + Kvt1→Kvt2 +
//!   KVT2_ADVANCED audit; NO Sent→Kvt1 since doc is already at
//!   Kvt1) + Envelope 2 (`stage_finalize::run` Kvt2→Ack).  Caller
//!   sources `expected_server_fiscal_no` from persisted
//!   `doc.server_fiscal_no` with caller-level
//!   `BootError::Internal` + KVT2_CONFIRM_STRUCTURAL_DRIFT audit
//!   on None (state-machine invariant breach per MED-W12C5-01).
//! - **W12 Commits 5b/6 (pending)** — SentReplay source wiring
//!   with `transport_trace` recovery row, HoldFnDrain projection
//!   (replaces current Hold-path `BootError::Internal` defensive
//!   marker with `DocVerdict::HoldFnDrain { HeldAtSent |
//!   HeldAtKvt1 }` per plan §413).
//!
//! ## C4 known gaps (C5 blocker before "C4 approved")
//!
//! - **SENT rediscovery on restart**: C4 scans only `OFFLINE_LOCAL_
//!   ACK` (see C1 helper `list_offline_local_ack_for_fn_ordered_by_
//!   lnd`).  A crashed-mid-drain SENT or KVT1 doc is NOT re-discovered
//!   by W9b drain on next tick — the M3a `boot_phase` reconciliation
//!   handles SENT → Kvt1 advance pre-W12, but spec §6 I4 mandates
//!   that drain itself owns the rediscovery path.
//! - **TransientRetry-stranded pending-drain shifts (HIGH-C4-8,
//!   2026-05-21; historical — since the CS-3 S7-1 cutover a transient
//!   send outcome is HELD `SENDING` + STOP, never `ErrorRetryable`; see
//!   "A link lost in the middle of the drain" below)**: a doc that hits
//!   `RetryClass::TransientRetry` during C4 drain moves OFFLINE_LOCAL_ACK → Sending →
//!   ErrorRetryable (via stage_send Pattern B routing).  C4 sibling-
//!   continue is correct (non-manual-recon), but the doc exits the
//!   C4 OFFLINE_LOCAL_ACK-only scan while the shift remains in
//!   `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain`.  Next
//!   drain tick will not rediscover the doc, leaving the shift
//!   stranded.
//!
//! **C5 closes both gaps** by widening the walker to
//! `state IN ('OFFLINE_LOCAL_ACK','SENT','KVT1','ERROR_RETRYABLE')`
//! (KVT2 deferred to W12 PR per MED-C5-4) and dispatching by
//! `doc.state` (ErrorRetryable → stage_send re-drive via W9a 4-pre
//! source whitelist).  C5 is a blocker before any "C4 approved"
//! verdict at the PR level.
//!
//! ## Pre-W12 invariant pin (operator-flagged 2026-05-20, sign-off pin)
//!
//! W9b alone (before W12 PR plugs in lastChk → Kvt1 → Kvt2 → Ack
//! confirmation) MUST NEVER finalize the drain.  Concretely:
//!
//! 1. [`W12ConfirmOutcome::DeferredKvt1`] CANNOT be routed into
//!    [`DrainSummary::advanced_to_ack`] — routing is centralized in
//!    [`DrainSummary::record_doc_advanced`] which matches the variant
//!    and dispatches.  No public field setter exists.
//! 2. [`DrainSummary::finalize_eligibility`] returns
//!    [`FinalizeEligibility::NotEligible`] with
//!    [`NotEligibleReason::DocsDeferredAtKvt1`] if ANY doc was
//!    `DeferredKvt1` (`advanced_to_kvt1 > 0` blocks finalize).
//! 3. [`DrainSummary::mark_finalized`] errors with
//!    [`FinalizeError::NotEligible`] if eligibility check fails —
//!    cannot accidentally set `finalized = true` outside the typed
//!    contract.
//! 4. Pre-W12 audit chain MUST end with `OFFLINE_DRAIN_PARTIAL`, never
//!    `OFFLINE_DRAIN_COMPLETED` (consumer enforcement in Commit 6).
//!
//! Tests in `tests/backlog_drain_types.rs` (Commit 2) lock all four
//! invariants at the API boundary.
//!
//! ## A link lost in the middle of the drain (bd `PRRO_GATE-e69`, today)
//!
//! What the drain does when the tax service stops answering mid-delivery — and what it leaves to
//! others:
//!
//! - **A send with no answer** (a lost answer, a send that never left, `-3`): `record_outcome`
//!   holds the document `SENDING` under an `OUTCOME_OBSERVED` + `PENDING_APPLY` reservation and
//!   stops the register (`STOP_MODE`). The document leaves the cohort; it does NOT go to
//!   `ERROR_RETRYABLE` and is NOT retried by the next tick (the drain skips a register in
//!   `STOP_MODE`). The held resolver (`reconciliation::held_resolution`, slice E2) accepts it
//!   from `lastChk` or sends the same bytes again; the supervisor's held-probe tick interrupts
//!   the drain while that `lastChk` cannot be asked (`drain_interrupt`).
//! - **A send answered `-13`**, "this register is not registered" (bd `PRRO_GATE-6ax5`): the answer
//!   is about the register and says nothing of the document. The document is held exactly as after a
//!   lost answer (`delivery_reservation::held_as_not_registered`), no shift is escalated
//!   ([`answer_is_for_a_person`]), and the summary says so
//!   ([`DrainSummary::register_not_registered`]): the supervisor interrupts the drain, the register
//!   sells offline in the same session, and the held resolver settles the document once the tax
//!   service knows the register again. `-14` stays a definite refusal.
//! - **A `SENT` / `KVT1` head whose `lastChk` said nothing about what the tax service holds** (no
//!   answer, an error status, `-3` / `-4`, `-13`, a body that does not decode, a check that cannot be
//!   opened under a number that is not ours):
//!   held as before (`HoldFnDrain`, the `consecutive_holds` counter, Tier 1 / Tier 2), and
//!   REPORTED in the summary (`DrainSummary::held_because_lastchk_not_asked`). The drain decides
//!   nothing about the register's mode: the supervisor's scheduled drain tick interrupts the drain
//!   on that report (`drain_interrupt`: the register `OFFLINE`, the session `OPEN` again, the
//!   drain back-off kept) — the register sells offline while the tax service cannot be asked;
//!   once the drain is due the return-online probe brings it back, and the drain resumes with
//!   that document's replay.
//!   An answer that can be read is not this (the document's own number without a receipt, a refusal
//!   of the question): it stays the hold, as before. An explicit drain (the operator's) does not
//!   interrupt.
//! - **An answer that is behind** (bd `PRRO_GATE-acif`): `lastChk` about a just-sent, `SENT` or
//!   `KVT1` document names one of this register's own OLDER taken documents, what stood before it (a
//!   code request of ours too), one a person ruled out or has yet to rule on — or nothing at all: the
//!   tax service answered this document's own send, so "no document" is late too. The document waits
//!   where it is, recorded by the SENT probe's own rows
//!   (`boot_phase::append_answer_behind_rows_tx`), with no `consecutive_holds` and no tier; the run
//!   ends there and REPORTS it ([`DrainSummary::held_because_answer_behind`]), and the supervisor's
//!   scheduled drain tick interrupts the drain on that report as on the one above: the register
//!   sells offline and the next due drain asks again. About the session's END it is any other hold
//!   (`drain_session_end_doc`).
//! - **An unresolved delivery reservation rests** when the drain would start (a hold under an
//!   interrupted drain, the register put to `GOING_ONLINE` by hand): the tick is skipped
//!   (`OFFLINE_DRAIN_SKIPPED_HOLD_RESTS`) before the `OPEN → DRAINING` CAS — its send would meet
//!   the S7-2 fence and escalate a shift. Only the hold's completion takes such a register to
//!   `GOING_ONLINE`. The same skip when only the session's END is left and its own hold rests.
//! - **The session's END with no answer** is a hold like the first case: the END rests `SENDING`,
//!   the register is stopped, NO shift is escalated and no CRITICAL row is written. The held
//!   resolver accepts it from `lastChk` or sends the same bytes again
//!   (`held_resolution::is_held_session_end`); once it is accepted the next tick finalizes over
//!   the issued END (the crash-recovery finalize below in [`drain`]). Unlike a backlog document's
//!   hold it is not interrupted while `lastChk` cannot be asked (`drain_interrupt`, I2): the
//!   register stays stopped and heals when the tax service answers. A definite refusal of the END,
//!   and any answer whose verdict cannot be read, still escalate the shifts
//!   (`drain_session_end_doc`).
//!
//! ## The drain looks before it sends (design "the chain heals at delivery", part B)
//!
//! A code request (T=112) whose answer was lost, but which the tax service processed, is a link of
//! ITS chain: the offline documents issued meanwhile chain past it, and the first of them would earn
//! `-12`. So the supervisor's scheduled drain, handed the register's keys ([`DrainSigners`]), asks
//! `lastChk` once before the first undelivered document goes on the wire — only while such a request
//! is outstanding — and when the tip IS that request puts the whole undelivered tail onto it
//! (`rechain::rechain_tail`: re-chained, re-signed, the ambiguity settled, one transaction, one
//! Warning row `OFFLINE_TAIL_RECHAINED`), then goes on in the SAME run
//! ([`look_before_the_first_send`]). The same after a person ruled a held document "not accepted —
//! deliver the rest" (`OperatorResolution::NotAcceptedOfflineDeliverRest`): the first undelivered
//! document chains from one the tax service never took, so the drain asks, and when the tip is what
//! stands before the ruled-out document the tail is put onto it. And after the register sold offline
//! over an ONLINE document whose answer was lost and the tax service had taken it (bd
//! `PRRO_GATE-hdgz`): the tail chains from what stood before that document and is put onto it. A
//! drain handed no keys sends nothing then (`OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED`, `NO_KEYS`).
//! It re-chains only onto a tip it can explain: every other
//! answer leaves the drain as it was; a `-12` in the middle of a run stays what it is. If the tail
//! must be re-chained and may not be (a cashier's key is not loaded, …), nothing is sent: one
//! Warning `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED` with the named reason. With no answer to the
//! question — or "no document of the register" where it took one before — nothing is sent either
//! (`OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ`): the first document's bytes
//! leaving is the one thing that would make the tail un-re-chainable for good. Either way the drain
//! REPORTS it ([`DrainSummary::nothing_may_be_sent`]) and decides nothing about the register's mode:
//! the supervisor interrupts the drain (`drain_interrupt`), so the register sells offline — a sale
//! made meanwhile joins the tail — until the drain is due again (its back-off, as after a hold) and
//! the return-online probe brings it back. An explicit [`drain`] is handed no keys, does not look and
//! never reports it.

use crate::app::BootError;
use crate::db::models::enums::{DocState, NodeMode, OfflineSessionState, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, OfflineSessionId, ShiftId};
use crate::db::repositories::fiscal_documents::{DrainCompletable, TransitionOutcome};
use crate::db::repositories::{
    audit_log, delivery_reservation, fiscal_documents, node_state, offline_sessions, shifts,
};
use crate::db::tx::with_immediate;
use crate::db::types::DbDocumentId;
use crate::services::offline_sync::kvt2_confirm;
use crate::services::offline_sync::session_end::{self, SessionEnd};
use crate::services::reconciliation::delivery_resume;
use crate::services::reconciliation::guard::ReconcileGuard;
use crate::services::reconciliation::runtime::RuntimeView;
use crate::services::registration_check::is_not_registered_code;
use crate::services::shift::transition as shift_transition;
use crate::services::time_budget::{Clock, SystemClock};
use crate::services::write_path::error_routing::RetryClass;
use crate::services::write_path::stage_send::{self, StageSendError, StageSendOutcome};
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use sqlx::SqlitePool;

// ─── Typed W12 seam ──────────────────────────────────────────────────

/// Per-doc confirmation result between W9b drain orchestrator and the
/// (deferred) W12 `lastChk` evidence path.  Pre-W12: stub
/// (Commit 5) ALWAYS returns `DeferredKvt1`.  W12 PR replaces stub
/// body with real `lastChk(fn_sign)` + Kvt1→Kvt2→Ack via
/// `stage_finalize::run`, returning `Acked { server_fiscal_no }`.
///
/// **C2 guarantees** (LOW-C2-2: `Acked` IS constructible by callers;
/// genuine unforgeability needs opaque proof type — deferred):
/// (1) `DeferredKvt1` always routes to `advanced_to_kvt1` via the
/// match in [`DrainSummary::record_doc_advanced`]; (2)
/// `advanced_to_kvt1 > 0` blocks finalize via
/// [`DrainSummary::finalize_eligibility`].  "No real Ack pre-W12"
/// is enforced by the stub-return constraint, not by the type
/// system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum W12ConfirmOutcome {
    /// W9b pre-W12 default — doc reached `Kvt1` via `stage_send::run`
    /// (wire-sent + DPS Ack received) but KVT2 confirmation has not
    /// been implemented yet.  Drain counts in `advanced_to_kvt1`;
    /// finalize branch refuses to fire.
    DeferredKvt1,
    /// W12 post-PR path — `lastChk` evidence accepted + doc advanced
    /// Kvt1 → Kvt2 → Ack via `stage_finalize::run`.  Drain counts in
    /// `advanced_to_ack`.
    Acked {
        /// Server-assigned fiscal number echoed back by DPS on the
        /// `lastChk` response; for forensic audit row attribution.
        server_fiscal_no: String,
    },
}

impl W12ConfirmOutcome {
    /// Stable string for audit row `to_state` field per spec §4.
    pub fn final_state_str(&self) -> &'static str {
        match self {
            Self::DeferredKvt1 => "KVT1",
            Self::Acked { .. } => "ACK",
        }
    }

    /// Stable string for audit row `w12_status` field per spec §2.3
    /// Step C + §9 OQ-2 resolution.
    pub fn w12_status_str(&self) -> &'static str {
        match self {
            Self::DeferredKvt1 => "DeferredKvt1",
            Self::Acked { .. } => "Acked",
        }
    }
}

// ─── DrainSummary — invariant-enforcing API ──────────────────────────

/// Aggregate per-FN drain outcome for the caller (App entry / boot
/// reconciliation).  **All fields are PRIVATE** — only mutated via
/// invariant-enforcing setter methods; no public field-level write
/// surface exists.  This prevents accidental `advanced_to_ack += 1`
/// outside the typed routing contract.
///
/// MED-C2-1 fix (operator-flagged 2026-05-20): `fiscal_number` +
/// `backlog_size_before` are ALSO private — caller cannot mutate
/// `backlog_size_before` post-construction to game the
/// `AckCountMismatch` finalize guard.  Read via accessors below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainSummary {
    fiscal_number: String,
    backlog_size_before: usize,
    advanced_to_ack: usize,
    advanced_to_kvt1: usize,
    advanced_via_lastchk_replay: usize,
    /// **M3b W12 Commit 2** — counter for `HoldFnDrainProjection::HeldAtKvt1`
    /// (Kvt1 re-entry Hold).  Blocks finalize via `DocsHeldAtKvt1` reason.
    held_at_kvt1: usize,
    /// **M3b W12 Commit 2** — counter for `HoldFnDrainProjection::HeldAtSent`
    /// (SentFresh + SentReplay Hold).  Blocks finalize via `DocsHeldAtSent` reason.
    held_at_sent: usize,
    /// **M3b W12 Commit 2** — counter for `HoldFnDrainProjection::ErRedriveQueued`
    /// (no producer any more).  Blocks finalize via `DocsErRedriveQueued` reason;
    /// distinct from KVT1 hold because durable state is `ErrorRetryable`,
    /// awaiting next-tick ER class-guard bounded redrive.
    er_redrive_queued: usize,
    per_doc_failures: Vec<(DocumentId, String)>,
    finalized: bool,
    /// bd `PRRO_GATE-e69` step 3 — the tick was held because the `lastChk` of a `SENT` / `KVT1`
    /// head said nothing about what the tax service holds. Reported only: the drain decides
    /// nothing about the register's mode; the supervisor's scheduled tick reads it.
    held_because_lastchk_not_asked: bool,
    /// bd `PRRO_GATE-acif` — the tick was held because the tax service's answer about the head is
    /// behind (module docs). Reported only, like the field above.
    held_because_answer_behind: bool,
    /// The look before the first send ended in "nothing may be sent" (module docs, "The drain looks
    /// before it sends"). Reported only, like the field above.
    nothing_may_be_sent: bool,
    /// bd `PRRO_GATE-6ax5` — the tax service answered a document of this run `-13` (module docs).
    /// Reported only, like the fields above.
    register_not_registered: bool,
    /// The mode gate: the register is not `GOING_ONLINE`, so no drain ran.
    not_going_online: bool,
}

impl DrainSummary {
    /// New summary for an FN drain attempt.  All counters start at 0;
    /// `finalized` starts false.
    pub fn new(fiscal_number: String, backlog_size_before: usize) -> Self {
        Self {
            fiscal_number,
            backlog_size_before,
            advanced_to_ack: 0,
            advanced_to_kvt1: 0,
            advanced_via_lastchk_replay: 0,
            held_at_kvt1: 0,
            held_at_sent: 0,
            er_redrive_queued: 0,
            per_doc_failures: Vec::new(),
            finalized: false,
            held_because_lastchk_not_asked: false,
            held_because_answer_behind: false,
            nothing_may_be_sent: false,
            register_not_registered: false,
            not_going_online: false,
        }
    }

    /// The tick the mode gate skipped: no drain ran.
    fn of_not_going_online(fiscal_number: String) -> Self {
        Self {
            not_going_online: true,
            ..Self::new(fiscal_number, 0)
        }
    }

    /// The register is not on its way back online (`GOING_ONLINE`): no drain ran — neither a
    /// success nor a failure of one, so the scheduled back-off stays as it is
    /// (`App::drain_offline_backlog_scheduled`).
    pub fn not_going_online(&self) -> bool {
        self.not_going_online
    }

    /// The tick in which the look before the first send ended in "nothing may be sent": no document
    /// was touched.
    fn of_nothing_may_be_sent(fiscal_number: String) -> Self {
        Self {
            nothing_may_be_sent: true,
            ..Self::new(fiscal_number, 0)
        }
    }

    /// The drain looked before its first send and may send nothing: the tax service's tip could not
    /// be read, or the undelivered tail must be re-chained and could not be (the Warning row written
    /// with it says which). Only a drain handed the register's keys looks — the supervisor's; its
    /// tick interrupts the drain on this report (`drain_interrupt`), the drain itself does not.
    pub fn nothing_may_be_sent(&self) -> bool {
        self.nothing_may_be_sent
    }

    /// bd `PRRO_GATE-e69` step 3 — record that the tick was held because the head's `lastChk`
    /// could not be asked.
    fn record_held_because_lastchk_not_asked(&mut self) {
        self.held_because_lastchk_not_asked = true;
    }

    /// bd `PRRO_GATE-e69` step 3 — the tick was held because the `lastChk` of a `SENT` / `KVT1`
    /// head could not be asked or its answer says nothing about what the tax service holds (not an
    /// answer that can be read). The supervisor's scheduled drain tick interrupts the drain on it
    /// (`drain_interrupt`); the drain itself does not.
    pub fn held_because_lastchk_not_asked(&self) -> bool {
        self.held_because_lastchk_not_asked
    }

    /// bd `PRRO_GATE-acif` — record that the tick was held because the answer about the head is
    /// behind.
    fn record_held_because_answer_behind(&mut self) {
        self.held_because_answer_behind = true;
    }

    /// bd `PRRO_GATE-acif` — the tick was held because the tax service, asked about the head, named
    /// one of this register's own OLDER taken documents, or nothing: its answer is behind. The supervisor's
    /// scheduled drain tick interrupts the drain on it (`drain_interrupt`); the drain itself does
    /// not.
    pub fn held_because_answer_behind(&self) -> bool {
        self.held_because_answer_behind
    }

    /// bd `PRRO_GATE-6ax5` — a document this run sent was answered "this register is not registered"
    /// and rests as a hold, as after a lost answer. The supervisor interrupts the drain on it
    /// (`drain_interrupt`); the drain itself does not.
    pub fn register_not_registered(&self) -> bool {
        self.register_not_registered
    }

    /// Count a held document by the state it waits in (a [`DocVerdict::HoldFnDrain`] or a
    /// [`DocVerdict::AnswerBehindHeld`]).
    fn record_doc_held(
        &mut self,
        doc_id: DocumentId,
        projection: HoldFnDrainProjection,
        class: String,
    ) {
        match projection {
            HoldFnDrainProjection::HeldAtKvt1 => self.record_doc_held_at_kvt1(doc_id, class),
            HoldFnDrainProjection::HeldAtSent => self.record_doc_held_at_sent(doc_id, class),
            HoldFnDrainProjection::ErRedriveQueued => {
                self.record_doc_er_redrive_queued(doc_id, class)
            }
        }
    }

    /// Record a successful per-doc advancement.  Routing is governed
    /// by the typed [`W12ConfirmOutcome`] — the ONLY way to increment
    /// `advanced_to_ack` is via [`W12ConfirmOutcome::Acked`].
    ///
    /// `via_lastchk_replay` is the spec §4 boolean flag — caller sets
    /// `true` when the doc short-circuited via lastChk pre-flight, OR
    /// `false` for wire-send completions.  Counted in
    /// `advanced_via_lastchk_replay` regardless of W12 outcome
    /// (replay can land at Kvt1 too if W12 stub is in place).
    pub fn record_doc_advanced(&mut self, outcome: &W12ConfirmOutcome, via_lastchk_replay: bool) {
        match outcome {
            W12ConfirmOutcome::DeferredKvt1 => self.advanced_to_kvt1 += 1,
            W12ConfirmOutcome::Acked { .. } => self.advanced_to_ack += 1,
        }
        if via_lastchk_replay {
            self.advanced_via_lastchk_replay += 1;
        }
    }

    /// Record a per-doc failure.  Sibling docs continue per plan §Task
    /// 9 "try-and-audit shim".  `failure_class` is a stable string per
    /// spec §4 taxonomy (see [`failure_class_for`]).
    pub fn record_doc_failure(&mut self, document_id: DocumentId, failure_class: String) {
        self.per_doc_failures.push((document_id, failure_class));
    }

    /// **M3b W12 Commit 2** — record a `HoldFnDrainProjection::HeldAtKvt1`
    /// outcome.  Fed by `Kvt2ConfirmSource::Kvt1Reentry` Hold ONLY (per
    /// MED-PR70-R7-02 projection matrix).  Doc state stays `Kvt1`.
    /// Blocks `finalize_eligibility` with `DocsHeldAtKvt1` reason.
    ///
    /// **Aggregation rationale (REC-7, Phase 2b 2026-05-24)**:
    /// `_doc_id` and `_hold_class` are intentionally underscore-
    /// prefixed (accepted-but-unused) per operator-pinned design
    /// (memory `feedback_db_vs_log_separation`): detailed per-doc
    /// forensic trace lives в `audit_log` (`KVT2_CONFIRM_HOLD`
    /// events з payload {document_id, source, hold_reason,
    /// hold_reason_detail, dispatch_via, trace_attempt_no}); the
    /// in-memory `DrainSummary` deliberately aggregates only
    /// counters для maximum CPU/RAM efficiency in the per-tick
    /// drain hot path.  Args preserved для:
    /// (a) API parity з `record_doc_failure` (which DOES persist
    ///     per-doc detail в `per_doc_failures: Vec<(DocumentId, String)>`);
    /// (b) future-readiness — Phase 3 might activate per-doc Hold
    ///     tracking for advanced analytics (REC-1 admin CLI Tier 3
    ///     surface, REC-8 W8 race detection telemetry, etc.) without
    ///     a downstream API break.
    pub fn record_doc_held_at_kvt1(&mut self, _doc_id: DocumentId, _hold_class: String) {
        self.held_at_kvt1 += 1;
    }

    /// **M3b W12 Commit 2** — record a `HoldFnDrainProjection::HeldAtSent`
    /// outcome.  Fed by `Kvt2ConfirmSource::SentFresh` Hold (pre-Envelope-1a)
    /// AND `Kvt2ConfirmSource::SentReplay` Hold (post-Envelope-1c-hold).
    /// Doc state stays `Sent`.  Blocks `finalize_eligibility` with
    /// `DocsHeldAtSent` reason.
    ///
    /// **Aggregation rationale (REC-7, Phase 2b 2026-05-24)**: see
    /// [`record_doc_held_at_kvt1`] — same intentional aggregation
    /// design; per-doc detail в `audit_log.KVT2_CONFIRM_HOLD` event
    /// payload.
    pub fn record_doc_held_at_sent(&mut self, _doc_id: DocumentId, _hold_class: String) {
        self.held_at_sent += 1;
    }

    /// **M3b W12 Commit 2** — record a `HoldFnDrainProjection::ErRedriveQueued`
    /// outcome.  No producer any more ([`HoldFnDrainProjection`]).  Durable state is
    /// `ErrorRetryable` after Envelope 1c-post; awaiting next-tick W9b ER
    /// class-guard bounded redrive (`MAX_BOOT_ATTEMPTS=5`).  Blocks
    /// `finalize_eligibility` with `DocsErRedriveQueued` reason (NOT
    /// `DocsHeldAtKvt1` — durable state is ER, not Kvt1).
    ///
    /// **Aggregation rationale (REC-7, Phase 2b 2026-05-24)**: see
    /// [`record_doc_held_at_kvt1`] — same intentional aggregation
    /// design; per-doc detail в `audit_log.OFFLINE_DRAIN_DOC_FAILED`
    /// event payload (з `dispatch_via=kvt2_confirm` +
    /// `probe_outcome=NotFound` + `downgrade_to=ERROR_RETRYABLE`).
    pub fn record_doc_er_redrive_queued(&mut self, _doc_id: DocumentId, _downgrade_class: String) {
        self.er_redrive_queued += 1;
    }

    /// Decide whether the drain may finalize (node mode + offline
    /// session transitions).  Returns the typed eligibility — caller
    /// MUST pattern-match.
    ///
    /// Precedence (any single nonzero blocker returns `NotEligible`):
    /// 1. `per_doc_failures` non-empty (W9b);
    /// 2. **M3b W12 Commit 2** — any of three W12 hold counters > 0:
    ///    - `held_at_kvt1` → `DocsHeldAtKvt1`,
    ///    - `held_at_sent` → `DocsHeldAtSent`,
    ///    - `er_redrive_queued` → `DocsErRedriveQueued`;
    /// 3. `advanced_to_kvt1` > 0 → `DocsDeferredAtKvt1` (legacy
    ///    `W12ConfirmOutcome::DeferredKvt1`; inert post-W12 once full
    ///    helper wiring lands in Commits 4 / 5 / 5b);
    /// 4. `advanced_to_ack != backlog_size_before` → `AckCountMismatch`
    ///    (defensive accounting drift guard).
    ///
    /// Forensic note: the chosen reason is the highest-precedence
    /// blocker; `OFFLINE_DRAIN_PARTIAL` audit payload via
    /// [`build_finalize_payload`] reports ALL counter values
    /// regardless of which reason was selected, so operator
    /// dashboards see the full per-counter breakdown when multiple
    /// blockers coexist (multi-reason payload per plan §11).
    pub fn finalize_eligibility(&self) -> FinalizeEligibility {
        if !self.per_doc_failures.is_empty() {
            return FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::PerDocFailuresPresent {
                    count: self.per_doc_failures.len(),
                },
            };
        }
        if self.held_at_kvt1 > 0 {
            return FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsHeldAtKvt1 {
                    count: self.held_at_kvt1,
                },
            };
        }
        if self.held_at_sent > 0 {
            return FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsHeldAtSent {
                    count: self.held_at_sent,
                },
            };
        }
        if self.er_redrive_queued > 0 {
            return FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsErRedriveQueued {
                    count: self.er_redrive_queued,
                },
            };
        }
        if self.advanced_to_kvt1 > 0 {
            return FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsDeferredAtKvt1 {
                    count: self.advanced_to_kvt1,
                },
            };
        }
        if self.advanced_to_ack != self.backlog_size_before {
            return FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::AckCountMismatch {
                    expected: self.backlog_size_before,
                    actual: self.advanced_to_ack,
                },
            };
        }
        FinalizeEligibility::Eligible
    }

    /// Set `finalized = true` ONLY if `finalize_eligibility()` returns
    /// [`FinalizeEligibility::Eligible`].  Returns the eligibility
    /// reason on failure so the caller can emit the right audit
    /// (`OFFLINE_DRAIN_PARTIAL`) without re-computing.
    pub fn mark_finalized(&mut self) -> Result<(), FinalizeError> {
        match self.finalize_eligibility() {
            FinalizeEligibility::Eligible => {
                self.finalized = true;
                Ok(())
            }
            FinalizeEligibility::NotEligible { reason } => Err(FinalizeError::NotEligible(reason)),
        }
    }

    // ─── Read-only accessors (audit emit + tests) ────────────────────

    pub fn fiscal_number(&self) -> &str {
        &self.fiscal_number
    }

    pub fn backlog_size_before(&self) -> usize {
        self.backlog_size_before
    }

    pub fn advanced_to_ack(&self) -> usize {
        self.advanced_to_ack
    }

    pub fn advanced_to_kvt1(&self) -> usize {
        self.advanced_to_kvt1
    }

    pub fn advanced_via_lastchk_replay(&self) -> usize {
        self.advanced_via_lastchk_replay
    }

    pub fn per_doc_failures(&self) -> &[(DocumentId, String)] {
        &self.per_doc_failures
    }

    /// **M3b W12 Commit 2** — count of Kvt1Reentry Hold outcomes
    /// recorded via [`record_doc_held_at_kvt1`].
    pub fn held_at_kvt1(&self) -> usize {
        self.held_at_kvt1
    }

    /// **M3b W12 Commit 2** — count of SentFresh + SentReplay Hold
    /// outcomes recorded via [`record_doc_held_at_sent`].
    pub fn held_at_sent(&self) -> usize {
        self.held_at_sent
    }

    /// **M3b W12 Commit 2** — count of the outcomes recorded via [`record_doc_er_redrive_queued`].
    pub fn er_redrive_queued(&self) -> usize {
        self.er_redrive_queued
    }

    pub fn finalized(&self) -> bool {
        self.finalized
    }
}

/// Result of [`DrainSummary::finalize_eligibility`] — typed so caller
/// cannot bypass the invariant by reading raw counters and deciding
/// themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeEligibility {
    /// All N docs reached Ack via `W12ConfirmOutcome::Acked`; no
    /// per-doc failures; finalize allowed.
    Eligible,
    /// At least one structural condition blocks finalize.  Caller
    /// emits `OFFLINE_DRAIN_PARTIAL` audit using the `reason` payload.
    NotEligible { reason: NotEligibleReason },
}

/// Why the drain cannot finalize.  Used in `OFFLINE_DRAIN_PARTIAL`
/// audit payload for operator forensic triage.
///
/// `#[non_exhaustive]` — semver-stability for downstream pattern
/// matching as new finalize-blocker categories arrive (W12 Commit 2
/// added 3 new W12-projection variants; future tasks may add more).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotEligibleReason {
    /// At least one doc failed per-doc processing.  Sibling docs
    /// may have succeeded but at least one failure prevents finalize.
    PerDocFailuresPresent { count: usize },
    /// **M3b W12 Commit 2** — at least one doc returned
    /// `DocVerdict::HoldFnDrain { projection: HeldAtKvt1 }` from
    /// `Kvt2ConfirmSource::Kvt1Reentry`.  Durable state stays `Kvt1`;
    /// drain stopped at the held doc this tick.  Next tick re-enters
    /// via Kvt1 cohort dispatch.
    DocsHeldAtKvt1 { count: usize },
    /// **M3b W12 Commit 2** — at least one doc returned
    /// `DocVerdict::HoldFnDrain { projection: HeldAtSent }` from
    /// `Kvt2ConfirmSource::SentFresh` (pre-Envelope-1a) OR
    /// `Kvt2ConfirmSource::SentReplay` (post-Envelope-1c-hold).
    /// Durable state stays `Sent`; drain stopped at the held doc
    /// this tick.  Next tick re-enters via Sent-replay cohort dispatch.
    DocsHeldAtSent { count: usize },
    /// **M3b W12 Commit 2** — at least one doc returned
    /// `DocVerdict::HoldFnDrain { projection: ErRedriveQueued }`
    /// (no producer any more).  Durable state
    /// advanced `Sent → ErrorRetryable` via Envelope 1c-post; awaiting
    /// next-tick W9b ER class-guard bounded Pattern B redrive.
    /// Distinct from `DocsHeldAtKvt1` because durable state is ER, not
    /// Kvt1 (MED-PR70-R6-02 projection-correct reason).
    DocsErRedriveQueued { count: usize },
    /// At least one doc returned `W12ConfirmOutcome::DeferredKvt1` —
    /// legacy W9b pre-W12 stub pin.  Inert post-W12 once full helper
    /// wiring lands (W12ConfirmOutcome::DeferredKvt1 no longer
    /// produced by W12-aware paths); kept for backward-compat with
    /// crash-recovered docs from pre-W12 history.
    DocsDeferredAtKvt1 { count: usize },
    /// `advanced_to_ack != backlog_size_before` despite no recorded
    /// failures.  Defensive: should be unreachable in practice
    /// because failures + deferred + acked should sum to backlog
    /// size; this variant catches accounting drift.
    AckCountMismatch { expected: usize, actual: usize },
}

/// Error type for [`DrainSummary::mark_finalized`] — typed wrapper
/// so caller can pattern-match without re-reading the summary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FinalizeError {
    #[error("drain not eligible to finalize: {0:?}")]
    NotEligible(NotEligibleReason),
}

// ─── failure_class taxonomy ──────────────────────────────────────────

/// Stable string per spec §4 — operator dashboards filter on these.
/// Matches W8a `dps_error_class` convention (no Debug-repr instability).
pub fn failure_class_for(class: FailureClass) -> &'static str {
    match class {
        FailureClass::SignerRefused => "signer_refused",
        FailureClass::StateConflict => "state_conflict",
        FailureClass::WireRoutingTerminalReject => "wire_routing_terminal_reject",
        FailureClass::WireRoutingProbeRequired => "wire_routing_probe_required",
        FailureClass::WireRoutingTransientRetry => "wire_routing_transient_retry",
        FailureClass::Transport => "transport",
        FailureClass::Authorization => "authorization",
        FailureClass::Server => "server",
        FailureClass::Decode => "decode",
        FailureClass::Internal => "internal",
        FailureClass::NotFound => "not_found",
        FailureClass::OfflineFiscalNoMissing => "offline_fiscal_no_missing",
        // M3b W9b ER-class-guard: TransientRetry with exhausted
        // boot-attempt budget — operator triage required, doc CAS to
        // RequiresManualReconciliation.  Distinct dashboard signal vs.
        // the per-class manual escalation classes above so operators
        // can spot "infinite retry loop" stuck docs separately.
        FailureClass::BudgetExhausted => "budget_exhausted",
        // M3b W9b ER-class-guard: durable `retry_class` missing OR
        // unknown — drain has no evidence to choose a redrive path.
        // Sibling-continue + hold (no CAS): matches boot semantics from
        // `boot_phase::dispatch_error_retryable_by_class` HoldIndeterminate
        // arm.  Reclassification to manual-class halt is a separate spec
        // decision (operator-confirmed 2026-05-22 scope).
        FailureClass::RetryClassIndeterminate => "retry_class_indeterminate",
        // M2-04 defense-in-depth (2026-06-12): stage_finalize returned
        // ChainSeedMismatch — the doc's previous_hash does not match the
        // FN's current chain seed.  After the M2-01 fix this should be
        // unreachable for offline-origin docs (finalize skips the guard),
        // but any future drift must NOT silent-loop the FN drain tick:
        // escalate the shift to RequiresManualReconciliation (spec §16.7).
        FailureClass::ChainSeedMismatch => "chain_seed_mismatch",
    }
}

/// Closed-enum failure taxonomy for drain per-doc outcomes.  Pre-W12,
/// covers all failure modes the orchestrator emits.  W12 PR may add
/// `LastChkMismatch` variants — `#[non_exhaustive]` allows extension
/// without compile-breaking dashboard consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureClass {
    SignerRefused,
    StateConflict,
    WireRoutingTerminalReject,
    WireRoutingProbeRequired,
    WireRoutingTransientRetry,
    Transport,
    Authorization,
    Server,
    Decode,
    Internal,
    NotFound,
    OfflineFiscalNoMissing,
    /// M3b W9b ER-class-guard — TransientRetry boot-attempt budget cap
    /// (`attempts_used >= MAX_BOOT_ATTEMPTS`) exhausted; manual-recon.
    BudgetExhausted,
    /// M3b W9b ER-class-guard — no durable `retry_class` recorded for
    /// the ER doc; sibling-continue hold (non-manual).
    RetryClassIndeterminate,
    /// M2-04 defense (2026-06-12) — `stage_finalize::run` returned
    /// `ChainSeedMismatch` (doc `previous_hash` ≠ FN chain seed).
    /// Manual-recon class: escalates the shift to
    /// `RequiresManualReconciliation` instead of aborting the FN drain
    /// tick every cycle (the M2-04 silent-loop).
    ChainSeedMismatch,
}

// ─── C3 + C4: orchestrator section ───────────────────────────────────

/// Audit entity_type for FN-scoped drain lifecycle events
/// (`OFFLINE_DRAIN_STARTED` / `_SKIPPED_*` / `_COMPLETED` / `_PARTIAL`).
/// Mirrors the `return_online_probe` convention — drain is an
/// FN-scoped operation, indexed by `fiscal_number`.  Per-session
/// transition events (`OFFLINE_SESSION_DRAIN_STARTED`) continue to
/// use `entity_type = "offline_session"` per W5 convention.
const AUDIT_ENTITY_DRAIN_FN: &str = "node_state";

/// How a drain pass records its `OFFLINE_DRAIN_SKIPPED_*` rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipRows {
    /// Every skip is recorded — an explicit drain ([`drain`]) is an event of its own.
    Every,
    /// The same skip is not recorded twice in a row for a register ([`drain_on_schedule`]).
    NotRepeated,
}

/// Write an `OFFLINE_DRAIN_SKIPPED_*` row on the register's `node_state` entity.
///
/// With [`SkipRows::NotRepeated`] the row is NOT written when the register's newest
/// `node_state` row is already this same skip. The supervisor's drain loop ticks every minute
/// on every register; a register that is simply ONLINE would otherwise get one identical row
/// per tick (2590 in a day and a half, live), burying the evidence the log exists for. Any
/// other row on the register's `node_state` entity in between makes the next skip visible
/// again. The read is a plain indexed read (`ix_audit_entity (entity_type, entity_id,
/// audit_id DESC)`), outside any transaction, like the append it guards; both run under the
/// App reconcile mutex the drain entry holds, so two drain passes cannot interleave here.
///
/// With [`SkipRows::Every`] the row is always written, as before.
async fn append_skip_row(
    pool: &SqlitePool,
    fiscal_number: &str,
    event_type: &str,
    payload: &serde_json::Value,
    skip_rows: SkipRows,
) -> Result<(), BootError> {
    append_skip_row_as(
        pool,
        fiscal_number,
        event_type,
        Severity::Info,
        payload,
        skip_rows,
    )
    .await
}

/// [`append_skip_row`] with the row's severity.
async fn append_skip_row_as(
    pool: &SqlitePool,
    fiscal_number: &str,
    event_type: &str,
    severity: Severity,
    payload: &serde_json::Value,
    skip_rows: SkipRows,
) -> Result<(), BootError> {
    if skip_rows == SkipRows::NotRepeated && newest_row_is(pool, fiscal_number, event_type).await? {
        tracing::debug!(
            fiscal_number,
            event_type,
            "drain skip {event_type} not re-recorded for register {fiscal_number}: its newest \
             node_state audit row is already this skip"
        );
        return Ok(());
    }
    audit_log::append(
        pool,
        AUDIT_ENTITY_DRAIN_FN,
        fiscal_number,
        event_type,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await
    .map_err(BootError::Database)?;
    Ok(())
}

/// Step 3b of the drain: does an unresolved delivery reservation of the register rest? Then `true`,
/// its `OFFLINE_DRAIN_SKIPPED_HOLD_RESTS` row written — the tick must send nothing (its send would
/// meet the S7-2 fence and escalate a shift). Asked before the backlog is sent, and before the
/// session's END when only that is left.
async fn skipped_over_a_resting_hold(
    pool: &SqlitePool,
    ns: &node_state::NodeStateRow,
    session_id: OfflineSessionId,
    session_state: OfflineSessionState,
    skip_rows: SkipRows,
) -> Result<bool, BootError> {
    let fiscal_number = ns.fiscal_number.as_str();
    if !delivery_reservation::fn_fence_active_pool(pool, fiscal_number)
        .await
        .map_err(BootError::Database)?
    {
        return Ok(false);
    }
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "current_mode": ns.mode.as_str(),
        "session_id": hex_lower(session_id.as_bytes()),
        "session_state": session_state.as_str(),
    });
    append_skip_row(
        pool,
        fiscal_number,
        "OFFLINE_DRAIN_SKIPPED_HOLD_RESTS",
        &payload,
        skip_rows,
    )
    .await?;
    Ok(true)
}

/// Is the register's newest `node_state` audit row an `event_type` row?
async fn newest_row_is(
    pool: &SqlitePool,
    fiscal_number: &str,
    event_type: &str,
) -> Result<bool, BootError> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT —
    // unique and strictly increasing in insertion order, so "the newest row" has exactly one
    // winner and it is the row written last.
    let newest: Option<String> = sqlx::query_scalar(
        "SELECT event_type FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(AUDIT_ENTITY_DRAIN_FN)
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await
    .map_err(BootError::Database)?;
    Ok(newest.as_deref() == Some(event_type))
}

/// Audit entity_type for per-doc drain events
/// (`OFFLINE_DRAIN_DOC_ADVANCED` / `_DOC_FAILED`).  Matches the
/// M3a / W7 convention: per-doc events anchor on `entity_type =
/// "fiscal_document"` + `entity_id = doc_id_hex`.
///
/// **W12 Commit 4a hygiene (LOW-W12C4A-02, 2026-05-22)**:
/// `pub(crate)` so sibling modules in `services::offline_sync` (W12
/// `kvt2_confirm`'s SentReplay / Hold / Drift envelopes) can share the
/// literal instead of duplicating `"fiscal_document"` strings.  Audit
/// dashboards filter on this exact value; co-locating the const
/// eliminates rename drift between drain orchestrator and helper writes.
/// (RS-3 A2.1a moved the Sent/Kvt1-entry Envelope 1a/1b writes to
/// `write_path::kvt2_advance`, which mirrors this literal locally to stay
/// runtime-neutral — no backwards dependency on `offline_sync`.)
pub(crate) const AUDIT_ENTITY_DOC: &str = "fiscal_document";

/// W9b §2.1 entry (b) — pure-function drain entry for the boot
/// reconciliation path and integration tests.  The App-owned entry
/// `App::drain_offline_backlog_with` (C7) wraps this with the App
/// reconcile mutex (OQ-5 operator pin).
///
/// **Commit 3 scope (skeleton):** runs the spec §2.2 prerequisites
/// only — mode-check, backlog read, offline-session transition, and
/// `OFFLINE_DRAIN_STARTED` audit emit.  **No per-doc loop yet** —
/// Commit 4 invokes `stage_send::run` per doc in `lnd ASC` order;
/// Commits 5-6 add lastChk pre-flight + finalization branch.
///
/// `_recon_guard` is the W2 lock-token proving the caller holds the
/// App reconcile mutex (NIT-C7-R1 hardening 2026-05-21).  Production
/// callers construct it via `App::drain_offline_backlog_with`;
/// integration tests use `ReconcileGuard::for_integration_test_only()`
/// (gated behind `test-support` feature).  Without the token, the
/// drain entry physically cannot be called — closes the W2 bypass
/// hole symmetric to `boot_phase::run_boot_reconciliation`.
///
/// `deps` is the per-FN runtime bundle (`dps`, `signing_ctx`,
/// `fn_sign`).  The prerequisites pass touches nothing on it (I1
/// guard); the per-doc loop consumes `deps.dps` + `deps.signing_ctx`
/// when invoking [`stage_send::run`].  `deps.fn_sign` is reserved for
/// the C5 `lastChk` pre-flight + W12 stub.
///
/// ## Return contract
///
/// On prerequisite skip (mode ≠ `GoingOnline` OR empty backlog) the
/// returned [`DrainSummary`] has `backlog_size_before = 0`; an
/// `OFFLINE_DRAIN_SKIPPED_*` audit row is emitted to the entity row
/// `(AUDIT_ENTITY_DRAIN_FN, fiscal_number)` — on every call of this
/// explicit entry.  The supervisor's scheduled entry
/// [`drain_on_schedule`] does not repeat the same skip row for a
/// register (see [`append_skip_row`]).
///
/// Otherwise the summary carries `backlog_size_before = backlog.len()`
/// and per-doc counters reflecting actual processing: post W12 Commit
/// 4b each successful wire send + lastChk Acked converges through
/// `confirm_drain_doc(SentFresh)` → Envelope 1a + Envelope 2 → Ack,
/// incrementing `advanced_to_ack`; each non-Sent outcome appends to
/// `per_doc_failures`.  On a pending-drain shift, the loop halts
/// early on a manual-recon-class failure (see
/// [`is_manual_recon_retry_class`]), transitions shift and the
/// node_state mirror to `RequiresManualReconciliation`, and emits a
/// Critical `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL` audit; in that
/// case the summary reflects state up to the halt position.
///
/// Post W12 Commit 4b (SentFresh production-wired), the SentFresh
/// happy-path drain can reach the Eligible arm and emit
/// `OFFLINE_DRAIN_COMPLETED` + close session/node/shift in the same
/// public entry call.  Other source contexts (Kvt1Reentry /
/// SentReplay) are scope-guarded at `confirm_drain_doc` until
/// Commits 5/5b wire their Envelope 1b / 1c-pre chains; Hold paths
/// return `BootError::Internal` until Commit 6 lands the
/// `HoldFnDrain` projection.  Caller should check
/// `summary.finalized()` to distinguish completed-Eligible from
/// PARTIAL outcomes — `summary.mark_finalized()` only flips on the
/// Eligible-arm envelope commit, so the flag is a reliable signal.
///
/// ## Errors
///
/// - `BootError::Database` — sqlx error on a read/append/CAS.
/// - `BootError::Internal` — structural drift: missing `node_state`
///   row, backlog non-empty without active session, or session CAS
///   Open→Draining produced non-`Applied` outcome (Conflict / NotFound
///   under App mutex implies racing writer — invariant breach).
/// - `BootError::ReconciliationFailed` — `with_immediate` envelope
///   propagated a non-sqlx anyhow chain (e.g. audit insert failure).
///
/// An explicit drain — an operator's, a boot's, a test's — is an event of
/// its own, so every skip it meets is recorded.
pub async fn drain<'a>(
    recon_guard: &ReconcileGuard<'a>,
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
) -> Result<DrainSummary, BootError> {
    drain_with_clock(recon_guard, pool, deps, fiscal_number, &SystemClock).await
}

/// [`drain`] stamping the times the offline limits are computed from — the END's
/// `business_ts` and the session's `closed_at` — from `clock` (the wall clock in [`drain`] and
/// [`drain_on_schedule`]; a caller that judges the limits by an injected clock passes it here).
pub async fn drain_with_clock<'a>(
    recon_guard: &ReconcileGuard<'a>,
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    clock: &dyn Clock,
) -> Result<DrainSummary, BootError> {
    drain_recording(
        recon_guard,
        pool,
        deps,
        None,
        fiscal_number,
        SkipRows::Every,
        clock,
        EndBy::Drain,
    )
    .await
}

/// The drain a person orders over a refused END («Передати ще раз»,
/// `reconciliation::delivery_retry::make_the_end_again`): the next END is made now, then all as in
/// any drain.
pub(crate) async fn drain_making_the_end_again<'a>(
    recon_guard: &ReconcileGuard<'a>,
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    clock: &dyn Clock,
) -> Result<DrainSummary, BootError> {
    drain_recording(
        recon_guard,
        pool,
        deps,
        None,
        fiscal_number,
        SkipRows::Every,
        clock,
        EndBy::Person,
    )
    .await
}

/// [`drain`] as the supervisor's scheduled loop runs it: the same drain,
/// except that the same `OFFLINE_DRAIN_SKIPPED_*` row is not recorded twice
/// in a row for a register.  The loop ticks every minute on every register;
/// a register that is simply ONLINE would otherwise write one identical row
/// per tick (2590 in a day and a half, live).  Any other row on the
/// register's `node_state` entity in between makes the next skip visible
/// again.
///
/// `signers`: the way to a named cashier's key, with which this drain looks before it sends
/// ([`DrainSigners`]); `None` — it does not look, as the explicit [`drain`].
pub async fn drain_on_schedule<'a>(
    recon_guard: &ReconcileGuard<'a>,
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    signers: Option<DrainSigners<'_>>,
    fiscal_number: &str,
) -> Result<DrainSummary, BootError> {
    drain_recording(
        recon_guard,
        pool,
        deps,
        signers,
        fiscal_number,
        SkipRows::NotRepeated,
        &SystemClock,
        EndBy::Drain,
    )
    .await
}

/// What the drain is handed to look before it sends and, when the undelivered tail must be
/// re-chained, to re-sign it: the register's keys by cashier and the App that owns the register's
/// write lease. Beside [`RuntimeView`] (whose signing context is the primary's only), not in it.
#[derive(Clone, Copy)]
pub struct DrainSigners<'a> {
    pub app: &'a crate::app::App,
    pub keys: &'a crate::runtime::bindings::OperatorBindings,
}

/// What [`look_before_the_first_send`] found.
enum Look {
    /// Nothing to change: the drain sends the stored documents, as it always did.
    SendAsIs,
    /// The tail was re-chained: the drain goes on in this run, with the backlog read again.
    Rechained,
    /// The tail must be re-chained and could not be, or whether it must could not be read: sending
    /// it as it is could have its first document refused (`-12`) and its bytes leave — after which
    /// it may never be re-chained.
    NothingMayBeSent,
}

/// Before the first UNDELIVERED document goes on the wire: is the tax service's chain tip what the
/// document chains from? Looked at only where the answer can change something — a lost code-request
/// answer of the register is outstanding (`offline_code_replenish::outstanding_ambiguity`), i.e. the
/// tax service's tip may be OUR request, or the document chains from one that a person ruled out
/// with the rest kept (`fiscal_documents::last_taken_before`), i.e. the tax service's tip should be
/// what stands BEFORE it, or the register sold offline over an online document the tax service took,
/// i.e. its tip should be that document; every other tip leaves the drain as it is, so an ordinary
/// drain asks nothing more than before.
///
/// The question and a re-chain run under the register's write lease (taken here, under the App
/// reconcile mutex the drain holds — the one lock order, `App::interrupt_drain`); the question is
/// outside any transaction (invariant #1). The tip is `sha256(eContent(lastChk))`, as the boot tip
/// guard computes it:
/// - the first document's `previous_hash` → as it is;
/// - its OWN hash (the tax service holds it already) → as it is: the evidence path, no re-chain;
/// - the outstanding request → the tail is re-chained onto it, the ambiguity settled in the same
///   transaction (`rechain::rechain_tail`), and the drain goes on;
/// - what the tax service last took before the ruled-out documents the first one chains from → the
///   tail is re-chained onto it (`RechainCause::RulingNotAccepted`), and the drain goes on;
/// - no answer, a check whose content cannot be read, or "no document of the register" when it took
///   one before the first document (its answer is late) → NOTHING is sent in this tick: whether the
///   tail must be re-chained is not known, and once the first document's bytes have left it never can
///   be. One Warning `OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ`; the next drain asks again;
/// - the first document chains from what an ONLINE document of ours chains from, one the tax service
///   took while the register sold offline over it (bd `PRRO_GATE-hdgz`,
///   `fiscal_documents::taken_online_under_the_tail`): that document → the tail is re-chained onto it
///   (`RechainCause::HeldOnlineAccepted`), and the drain goes on; an older check of ours — what the
///   first document chains from included — is an answer that is BEHIND: nothing is sent, the
///   answer-behind rows about that document (no count, no escalation);
/// - "no document of the register" when nothing stands before the first one → as it is;
/// - anything else — a tip we cannot explain → as it is, the kind of a check of ours in its own row
///   (`tax_answer_rows`).
async fn look_before_the_first_send(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    signers: DrainSigners<'_>,
    fiscal_number: &str,
    backlog: &[fiscal_documents::DocumentRow],
    skip_rows: SkipRows,
) -> Result<Look, BootError> {
    use crate::services::offline_sync::offline_code_replenish::outstanding_ambiguity;
    use crate::services::offline_sync::rechain::{rechain_tail, RechainCause, RechainError};
    use crate::services::reconciliation::boot_phase::AnswerBehindRows;
    use crate::services::reconciliation::tax_answer::{self, Content, Raw, Reading};
    use crate::services::reconciliation::tax_answer_rows::read_about_document;

    let Some(first) = backlog
        .first()
        .filter(|doc| doc.state == DocState::OfflineLocalAck)
    else {
        return Ok(Look::SendAsIs);
    };
    // Nothing changes it before the lease: a ruling needs a held document (step 3b found none), and
    // a sale is only added behind the first.
    let before_the_first = fiscal_documents::last_taken_before(
        pool,
        fiscal_number,
        first.previous_hash.map(|h| h.to_vec()),
    )
    .await
    .map_err(BootError::Database)?;
    let ruled_out = &before_the_first.passed;
    let taken_online = taken_online_under(pool, fiscal_number, first).await?;
    if ruled_out.is_empty()
        && taken_online.is_none()
        && outstanding_ambiguity(pool, fiscal_number)
            .await
            .map_err(BootError::Database)?
            .is_none()
    {
        return Ok(Look::SendAsIs);
    }
    let _lease = signers.app.acquire_fn_gate(fiscal_number).await;
    // Read again under the lease: it is what the re-chain settles.
    let ambiguity = outstanding_ambiguity(pool, fiscal_number)
        .await
        .map_err(BootError::Database)?;
    if ruled_out.is_empty() && taken_online.is_none() && ambiguity.is_none() {
        return Ok(Look::SendAsIs);
    }
    let asked = tax_answer::ask_whole(deps.dps, deps.fn_sign).await;
    let told = read_about_document(pool, fiscal_number, first.document_id, &asked, "drain_look")
        .await
        .map_err(BootError::Database)?;
    let reading = told.reading;
    let last_chk_id = asked.check_id();
    let read = match (&asked.raw, &asked.reply, reading) {
        (
            _,
            _,
            Reading::Empty {
                nothing_before: true,
            },
        ) => return Ok(Look::SendAsIs),
        (_, _, Reading::Empty { .. }) => Err(
            "the tax service says it holds no document of the register, and it took one before"
                .to_string(),
        ),
        (
            Raw::Check {
                content:
                    Content::Opened {
                        unsigned_xml_sha256,
                    },
                ..
            },
            ..,
        ) => Ok(*unsigned_xml_sha256),
        (_, Some(Err(error)), _) => Err(format!(
            "the tax service's latest check could not be read: {error}"
        )),
        // Under a number of ours too: what the tail must chain from is the check's content.
        _ => Err("the content of the tax service's latest check could not be read".to_string()),
    };
    let tip = match read {
        Ok(read) => read,
        Err(reason) => {
            let mut payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "reason": reason,
            });
            if let Some(ambiguity) = &ambiguity {
                payload["request_sha256"] = serde_json::json!(hex_lower(&ambiguity.request_sha256));
            }
            if !ruled_out.is_empty() {
                payload["ruled_out_lnds"] = ruled_out
                    .iter()
                    .map(|(_, lnd)| *lnd)
                    .collect::<Vec<_>>()
                    .into();
            }
            tracing::info!(
                fiscal_number,
                %reason,
                "drain: the first document may not chain from the tax service's tip (a lost \
                 code-request answer, or a ruled-out document before it) and the tip could not be \
                 read; nothing was sent"
            );
            append_skip_row_as(
                pool,
                fiscal_number,
                "OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ",
                Severity::Warning,
                &payload,
                skip_rows,
            )
            .await?;
            return Ok(Look::NothingMayBeSent);
        }
    };
    // An online document was taken under the tail, and the tax service names what it took BEFORE
    // that one: its answer is behind. Sent as it is, the first document would be refused and could
    // never be re-chained.
    if let Some(taken) = taken_online.as_ref().filter(|taken| {
        taken.own_hash != tip && (Some(tip) == first.previous_hash || reading.is_behind())
    }) {
        kvt2_confirm::commit_answer_behind_envelope(
            pool,
            AnswerBehindRows {
                fiscal_number: fiscal_number.to_string(),
                document_id: taken.document_id,
                held_in: taken.state,
                attempt_no: None,
                actual_id: last_chk_id.to_string(),
                doc_lnd: taken.lnd,
                returned_lnd: told.returned_lnd,
                answer: reading.name(),
                asked_by: "drain_look",
            },
            None,
            true,
        )
        .await?;
        tracing::info!(
            fiscal_number,
            accepted_lnd = taken.lnd,
            "drain: the tax service's answer is behind the online document it took; the offline \
             documents issued while that one waited go after it; nothing was sent"
        );
        return Ok(Look::NothingMayBeSent);
    }
    // The bytes to be sent chain from the check itself — a ruled-out document's included: the tax
    // service holds it after all, and what chains from it is taken.
    if Some(tip) == first.previous_hash || reading == Reading::This {
        return Ok(Look::SendAsIs);
    }
    let cause = match (&ambiguity, &taken_online) {
        (_, Some(taken)) if tip == taken.own_hash => RechainCause::HeldOnlineAccepted {
            document_id: taken.document_id,
            lnd: taken.lnd,
            own_hash: taken.own_hash,
            last_chk_id,
        },
        (Some(ambiguity), _) if tip == ambiguity.request_sha256 => {
            RechainCause::CodesRequestConfirmedLate {
                ambiguity,
                last_chk_id,
            }
        }
        _ if !ruled_out.is_empty() && before_the_first.hash.as_deref() == Some(&tip[..]) => {
            RechainCause::RulingNotAccepted {
                ruled_out,
                last_taken: tip,
                last_chk_id,
            }
        }
        _ => {
            tracing::warn!(
                fiscal_number,
                %last_chk_id,
                kind = reading.name(),
                "drain: the tax service's latest check is neither what the first undelivered \
                 document chains from, nor our lost code request, nor what stands before a \
                 ruled-out document; the drain goes on as it is"
            );
            return Ok(Look::SendAsIs);
        }
    };
    match rechain_tail(pool, signers.keys, fiscal_number, tip, cause).await {
        Ok(rechained) => {
            if matches!(cause, RechainCause::CodesRequestConfirmedLate { .. }) {
                signers.app.unsettled_codes().clear(fiscal_number);
            }
            tracing::info!(
                fiscal_number,
                cause = cause.as_str(),
                documents = rechained.documents.len(),
                "drain: the undelivered offline documents were re-chained onto the tax service's \
                 tip and re-signed"
            );
            Ok(Look::Rechained)
        }
        Err(RechainError::Db(e)) => Err(BootError::Database(e)),
        Err(RechainError::Internal(source)) => Err(BootError::ReconciliationFailed {
            fiscal_number: fiscal_number.to_string(),
            source,
        }),
        Err(error) => {
            append_rechain_refused_row(
                pool,
                fiscal_number,
                cause.as_str(),
                error.code(),
                &error.to_string(),
                Some(last_chk_id),
                skip_rows,
            )
            .await?;
            Ok(Look::NothingMayBeSent)
        }
    }
}

/// `RechainCause::HeldOnlineAccepted::as_str`, for the rows written without a re-chain tried.
const HELD_ONLINE_ACCEPTED: &str = "held_online_accepted";

/// The undelivered offline documents must be re-chained (`cause`) and are not: nothing is sent, one
/// Warning `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED` with the named reason.
async fn append_rechain_refused_row(
    pool: &SqlitePool,
    fiscal_number: &str,
    cause: &str,
    code: &str,
    reason: &str,
    last_chk_id: Option<&str>,
    skip_rows: SkipRows,
) -> Result<(), BootError> {
    tracing::info!(
        fiscal_number,
        cause,
        code,
        reason,
        "drain: the undelivered offline documents must be re-chained and could not be; nothing was \
         sent"
    );
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "cause": cause,
        "code": code,
        "reason": reason,
        "dps_last_chk_id": last_chk_id,
    });
    append_skip_row_as(
        pool,
        fiscal_number,
        "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED",
        Severity::Warning,
        &payload,
        skip_rows,
    )
    .await
}

/// `fiscal_documents::taken_online_under_the_tail` for the first undelivered document.
async fn taken_online_under(
    pool: &SqlitePool,
    fiscal_number: &str,
    first: &fiscal_documents::DocumentRow,
) -> Result<Option<fiscal_documents::TakenUnderTheTail>, BootError> {
    fiscal_documents::taken_online_under_the_tail(
        pool,
        fiscal_number,
        first.lnd,
        first.previous_hash.as_ref().map(|h| &h[..]),
    )
    .await
    .map_err(BootError::Database)
}

/// The one drain body behind [`drain`] and [`drain_on_schedule`];
/// `skip_rows` only decides how the `OFFLINE_DRAIN_SKIPPED_*` rows are
/// written; `clock` gives the END's `business_ts` and the session's `closed_at`; `end_by` — who
/// orders an END after a refused one.
#[allow(clippy::too_many_arguments)]
async fn drain_recording<'a>(
    _recon_guard: &ReconcileGuard<'a>,
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    signers: Option<DrainSigners<'_>>,
    fiscal_number: &str,
    skip_rows: SkipRows,
    clock: &dyn Clock,
    end_by: EndBy,
) -> Result<DrainSummary, BootError> {
    // ─── Step 1: read node_state mode (must be GoingOnline) ──────────
    let ns = node_state::get(pool, fiscal_number)
        .await
        .map_err(BootError::Database)?
        .ok_or_else(|| {
            BootError::Internal(format!(
                "backlog_drain({fiscal_number}): node_state row missing"
            ))
        })?;

    if ns.mode != NodeMode::GoingOnline {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "current_mode": ns.mode.as_str(),
        });
        append_skip_row(
            pool,
            fiscal_number,
            "OFFLINE_DRAIN_SKIPPED_NOT_GOING_ONLINE",
            &payload,
            skip_rows,
        )
        .await?;
        return Ok(DrainSummary::of_not_going_online(fiscal_number.to_string()));
    }

    // ─── Step 1b: manual-reconciliation re-entry guard (AUD-K8-1) ────
    // escalate_drain_to_manual halts the cohort by CAS-ing the shift to
    // RequiresManualReconciliation (+ node_state.shift_state mirror) but
    // leaves mode == GoingOnline and the session DRAINING. Without this
    // guard the next supervisor/boot drain tick re-enters: the REJECTED
    // predecessor has left the candidate cohort, so the orphaned successor
    // becomes the head and is re-sent — defeating the escalation's
    // "durable operator surface, halts FN drain" contract. Exit requires
    // an operator-driven resolution of the manual-recon shift.
    //
    // No per-tick audit row here: the RMR-FN surface persists until an
    // operator resolves it (hours), backoff is reset so drain re-enters
    // every tick — a row per re-entry would flood the durable ledger.
    // The durable record already exists: the CRITICAL
    // OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL emitted at escalation time.
    //
    // The shift_state mirror is authoritative here — escalate writes the
    // shift CAS + mirror atomically (apply_shift_transition, RS-3 C1); the
    // SEAM-D-1 mirror-desync concern is a boot-reconstruction path, not this.
    //
    // A DETACHED shift (design "a new shift during a long outage", slice 3: a shift closed
    // offline, not the register's current one) in manual reconciliation stops the register as
    // a whole too (operator's decision 3: across a shift boundary the register stops until
    // support). One pool read, only when the current shift is not in manual reconciliation.
    //
    // Two things are done here. The shifts' return after a `NotAcceptedOffline` ruling, when the
    // process died between the ruling's transaction and that second one: the start leaves a
    // GOING_ONLINE register to this drain, so nothing else would repeat it. Only for a stop whose
    // own document is ruled out, or a shift that never was; the next pass then completes the
    // session. And, the one case that goes on below: the shift's own document was cancelled by the
    // ruling with the rest of the session, so nothing of the session is left to send but its END —
    // it is finished beside the shift, which stays in manual reconciliation for the senior
    // cashier's Z (`FinalizeEntry::RuledOut`).
    if ns.shift_state == ShiftState::RequiresManualReconciliation
        || detached_in_manual_reconciliation(pool, fiscal_number).await?
    {
        let returned = delivery_resume::resume_ruled_out_stop(pool, fiscal_number, clock)
            .await
            .map_err(|source| BootError::ReconciliationFailed {
                fiscal_number: fiscal_number.to_string(),
                source,
            })?;
        if returned.is_some() || !finished_beside_the_shift(pool, fiscal_number).await? {
            return Ok(DrainSummary::new(fiscal_number.to_string(), 0));
        }
    }

    // ─── Step 2: read active offline session (OPEN|DRAINING) ─────────
    //
    // Reordered to run BEFORE the backlog scan (HIGH-C5-1 fix
    // 2026-05-21): the cohort walker SQL now filters on
    // `offline_session_id = ?` to avoid capturing online docs of the
    // same FN; we need the session id in hand before issuing the
    // SELECT.  Missing session → empty drain (no active session means
    // no offline docs to drain; differs from prior C3 logic which
    // treated missing-session-with-backlog as Internal).
    let active_session = offline_sessions::current_open_or_draining_session(pool, fiscal_number)
        .await
        .map_err(BootError::Database)?;
    let Some((session_id, session_state)) = active_session else {
        // No active session → no offline cohort can exist (W7 always
        // stamps offline_session_id).  Treat as empty-backlog skip
        // with a distinct audit event for forensic clarity.
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "current_mode": ns.mode.as_str(),
            "reason": "no_active_offline_session",
        });
        append_skip_row(
            pool,
            fiscal_number,
            "OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG",
            &payload,
            skip_rows,
        )
        .await?;
        return Ok(DrainSummary::new(fiscal_number.to_string(), 0));
    };

    // ─── Step 3: read backlog scoped to the active session ───────────
    let backlog = fiscal_documents::list_drain_candidates_for_fn_ordered_by_lnd(
        pool,
        fiscal_number,
        session_id,
    )
    .await
    .map_err(BootError::Database)?;

    if backlog.is_empty() {
        // MED-W12C3-01 (2026-05-22) — drain-finalize crash-recovery
        // branch.  Pre-Commit-3, KVT2 → Ack advance was structurally
        // unreachable from drain context, so empty cohort always meant
        // "nothing to drain" (either fresh session or earlier tick
        // already finalized).  Post-Commit-3, drain itself can advance
        // KVT2 → Ack durably via `stage_finalize::run`, opening a
        // crash window between that envelope commit and the
        // `finalize_drain` 5-write closure: if the process dies in
        // between, the next tick sees empty cohort (doc is now Ack,
        // excluded by the IN list filter) but node/session/shift are
        // still in pre-finalize states.  Reviewer-flagged MED finding
        // 2026-05-22 (closed in this Δ commit).
        //
        // Recovery predicate — `fiscal_documents::session_drain_completable`, the ONE answer to
        // "nothing of this session is left to deliver": every document of it is `ACK`, ruled out
        // by a person (`NotAcceptedOffline`) or never owed to the tax service (`CANCELLED` /
        // `ABORTED`). `REJECTED` and a document in manual reconciliation nobody ruled on are
        // deliberately NOT passed over. Two cases:
        //   - no ruled-out document → the crash window above, only with the session `Draining`
        //     (Open + all-Ack is structural drift: the drain's Open→Draining transition commits
        //     before any document reaches Ack);
        //   - a ruled-out document → a stopped drain that was ruled on (`FinalizeEntry::RuledOut`),
        //     the documents that stood behind the held one cancelled by the ruling. The session may
        //     also be `Open` here: an interrupted drain put it back, and the ruling does not move
        //     it — it takes its Open→Draining edge first. Without this the register stayed
        //     GOING_ONLINE for good.
        // Otherwise → the empty-session close or the existing empty-backlog skip path.
        let completable = fiscal_documents::session_drain_completable(pool, session_id)
            .await
            .map_err(BootError::Database)?;
        // A document passed over may be the anchor of a pending-drain shift: its own Z (or
        // SHIFT_OPEN) `CANCELLED` / `ABORTED`. Such a shift is a person's, and whoever killed the
        // anchor escalates it — in a transaction of its own, after the one that did. Were that
        // second step lost (the start leaves a GOING_ONLINE register to the drain, so sweep SW-2
        // does not run for it), the finalize below would close a shift whose Z the tax service
        // does not have. So the step is run again here first; nothing is then finalized.
        if matches!(
            completable,
            Some(DrainCompletable::NeverOwed | DrainCompletable::RuledOut)
        ) && escalate_orphaned_pending_drain_shift(
            pool,
            fiscal_number,
            &ns,
            "orphaned_pending_drain_shift",
            "OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
            "OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_NO_SHIFT",
        )
        .await?
        .is_some()
        {
            return Ok(DrainSummary::new(fiscal_number.to_string(), 0));
        }
        let finalize_entry = match (session_state, completable) {
            (
                OfflineSessionState::Draining,
                Some(DrainCompletable::AllAcknowledged | DrainCompletable::NeverOwed),
            ) => Some(FinalizeEntry::CrashRecovery),
            (_, Some(DrainCompletable::RuledOut)) => Some(FinalizeEntry::RuledOut),
            _ => None,
        };
        if let Some(finalize_entry) = finalize_entry {
            if session_state == OfflineSessionState::Open {
                start_draining(pool, fiscal_number, session_id).await?;
            }
            let mut recovery_summary = DrainSummary::new(fiscal_number.to_string(), 0);
            // bd PRRO_GATE-y84 — the predicate above counts the session's own documents; its
            // END is an ONLINE document (`offline_session_id` NULL), outside both the cohort and
            // that predicate. Closing over an END the tax service does not have would leave its
            // offline session open there. So the normal tick's END step runs first (it decides
            // whether the session gets an END — without a current shift only over a live BEGIN
            // on a `CLOSED` projection —, mints it if absent, adopts it by its request id if
            // not: signs and sends it if PREPARED / SIGNED, any other state the stop), and the
            // session is finalized only if there is then no END or it is ACK — else PARTIAL, as
            // the normal tick's finalize, and the session stays DRAINING. It runs:
            //   * for an END minted and not ISSUED (no server fiscal number: not signed, not
            //     sent, the process died during its call, …);
            //   * for a session with NO END row (case 7: the process died after the last
            //     content ACK, before the END's mint) — only when the session owes an END: the
            //     END tells the tax service that the offline session it learned of through the
            //     BEGIN is over, so a session with no live BEGIN was never announced (as the
            //     empty-session entry says: for the tax service it never existed) and owes none.
            //     A ledger written by the write path always has the BEGIN of a session with
            //     content documents (it is minted before the first of them).
            // An issued END (`SENT`.. — the tax service took it, only its confirmation is
            // missing) is finalized over as before; so is a session that owes no END.
            let end_step_first = match session_end_of(pool, fiscal_number, session_id).await? {
                Some(end) => !end.issued,
                None => session_begin_is_live(pool, fiscal_number, session_id).await?,
            };
            if end_step_first {
                // The END's own hold (or a call the process died in, before boot turned it into
                // one) rests: the skip of step 3b, nothing sent and nothing escalated.
                if skipped_over_a_resting_hold(pool, &ns, session_id, session_state, skip_rows)
                    .await?
                {
                    return Ok(DrainSummary::new(fiscal_number.to_string(), 0));
                }
                let end = ensure_and_drain_session_end(
                    pool,
                    deps,
                    fiscal_number,
                    session_id,
                    &ns,
                    &mut recovery_summary,
                    clock,
                    end_by,
                )
                .await?;
                // Refused or never signed, the next attempt not due: every tick until then ends
                // here, having written nothing.
                if end == EndStep::RefusedNotDue {
                    return Ok(recovery_summary);
                }
                if session_end_of(pool, fiscal_number, session_id)
                    .await?
                    .is_some_and(|end| end.state != DocState::Ack)
                {
                    if let FinalizeEligibility::NotEligible { reason } =
                        recovery_summary.finalize_eligibility()
                    {
                        emit_partial(pool, fiscal_number, session_id, &recovery_summary, &reason)
                            .await?;
                    }
                    return Ok(recovery_summary);
                }
            }
            commit_finalize_envelope_at(
                pool,
                fiscal_number,
                session_id,
                &ns,
                &mut recovery_summary,
                finalize_entry,
                clock.now_utc(),
            )
            .await?;
            return Ok(recovery_summary);
        }
        // An offline session with NO documents at all (OPEN, or DRAINING
        // with none) — or none that was ever owed to the tax service, its
        // BEGIN `ABORTED` at sign —: nothing of it reached anyone, so it is
        // closed locally and the register returns ONLINE (operator ruling
        // 2026-12-12) — before this, it was skipped on every tick and stayed
        // GOING_ONLINE for good, refusing every operation. The crash-recovery
        // finalize above never takes such a session (its predicate needs at
        // least one accepted or ruled-out document). The envelope re-checks
        // "no documents" itself.
        if empty_session_may_close(ns.shift_state)
            && session_owed_document_count(pool, session_id)
                .await
                .map_err(BootError::Database)?
                == 0
        {
            let mut empty_summary = DrainSummary::new(fiscal_number.to_string(), 0);
            commit_finalize_envelope_at(
                pool,
                fiscal_number,
                session_id,
                &ns,
                &mut empty_summary,
                FinalizeEntry::EmptySession,
                clock.now_utc(),
            )
            .await?;
            return Ok(empty_summary);
        }
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "current_mode": ns.mode.as_str(),
            "session_id": hex_lower(session_id.as_bytes()),
        });
        append_skip_row(
            pool,
            fiscal_number,
            "OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG",
            &payload,
            skip_rows,
        )
        .await?;
        return Ok(DrainSummary::new(fiscal_number.to_string(), 0));
    }

    // ─── Step 3b: no unresolved delivery reservation rests (bd `PRRO_GATE-e69` step 3) ──
    // A held document (a drain hold resting under an interrupted drain — the probe and the
    // operator's go-online never take such a register to GOING_ONLINE, only the hold's
    // completion does) must be resolved before the drain sends anything: its send would meet
    // the S7-2 fence inside `stage_send`, fail as a manual-recon class and ESCALATE a shift.
    // Skipped before the OPEN → DRAINING CAS, nothing written but the skip row.
    if skipped_over_a_resting_hold(pool, &ns, session_id, session_state, skip_rows).await? {
        return Ok(DrainSummary::new(fiscal_number.to_string(), 0));
    }

    // ─── Step 3c: the drain looks before it sends (design "the chain heals at delivery", B) ──
    let backlog = match signers {
        None => {
            // No keys, no look — except where sending as is cannot be right: an online document was
            // taken under the tail, which must be put onto it first (bd `PRRO_GATE-hdgz`).
            if let Some(first) = backlog
                .first()
                .filter(|doc| doc.state == DocState::OfflineLocalAck)
            {
                if taken_online_under(pool, fiscal_number, first)
                    .await?
                    .is_some()
                {
                    append_rechain_refused_row(
                        pool,
                        fiscal_number,
                        HELD_ONLINE_ACCEPTED,
                        "NO_KEYS",
                        "this drain was given no keys to sign the offline documents again; the \
                         service's own drain re-chains them",
                        None,
                        skip_rows,
                    )
                    .await?;
                    return Ok(DrainSummary::of_nothing_may_be_sent(
                        fiscal_number.to_string(),
                    ));
                }
            }
            backlog
        }
        Some(signers) => {
            match look_before_the_first_send(
                pool,
                deps,
                signers,
                fiscal_number,
                &backlog,
                skip_rows,
            )
            .await?
            {
                Look::SendAsIs => backlog,
                Look::Rechained => fiscal_documents::list_drain_candidates_for_fn_ordered_by_lnd(
                    pool,
                    fiscal_number,
                    session_id,
                )
                .await
                .map_err(BootError::Database)?,
                Look::NothingMayBeSent => {
                    return Ok(DrainSummary::of_nothing_may_be_sent(
                        fiscal_number.to_string(),
                    ));
                }
            }
        }
    };

    // If session is OPEN, transition to DRAINING + emit W5 audit in
    // one with_immediate envelope (mirrors OfflineSessionService::
    // start_drain shape).  Re-entry (state already DRAINING) is a
    // no-op for the session-state branch.
    if session_state == OfflineSessionState::Open {
        start_draining(pool, fiscal_number, session_id).await?;
    }

    // ─── Step 4: emit OFFLINE_DRAIN_STARTED ──────────────────────────
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "backlog_size": backlog.len(),
        "session_id": hex_lower(session_id.as_bytes()),
        "started_at_iso": chrono::Utc::now().to_rfc3339(),
    });
    audit_log::append(
        pool,
        AUDIT_ENTITY_DRAIN_FN,
        fiscal_number,
        "OFFLINE_DRAIN_STARTED",
        Severity::Info,
        None,
        Some(&payload.to_string()),
    )
    .await
    .map_err(BootError::Database)?;

    // ─── Step 5 (C4): per-doc loop ───────────────────────────────────
    //
    // Strict `lnd ASC` order is preserved by the C1 helper.  Each doc
    // is processed through `stage_send::run`; outcomes are routed via
    // private helpers below into either `record_doc_advanced` (Sent →
    // inline `Sent → Kvt1` stub) or `record_doc_failure` + audit.
    //
    // **Sibling-continue scope (spec amendment 2026-05-21).**  Per-doc
    // failures sibling-continue ONLY on non-pending-drain shifts.  When
    // `shift_state ∈ {OpenedLocalPendingDrain, ClosingLocalPendingDrain}`
    // AND a per-doc failure surfaces, drain ESCALATES: CAS shift →
    // `RequiresManualReconciliation` via edges 6 / 14, emits Critical
    // `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL` audit, and halts FN drain.
    // Subsequent backlog docs are NOT processed in this tick.  Per
    // `LEGAL_INVARIANTS.md` §INV-19 + spec §6.3: drain has crossed the
    // local-commit threshold; rollback semantics don't apply.
    //
    // Only infrastructure failures (audit_log append fails with sqlx
    // error, post-stage_send Sent→Kvt1 CAS produces non-Applied)
    // propagate as `BootError::*` to the caller.
    let mut summary = DrainSummary::new(fiscal_number.to_string(), backlog.len());
    for (position, doc) in backlog.iter().enumerate() {
        let verdict = process_one_doc(pool, deps, fiscal_number, doc, &mut summary).await?;
        // ── M2-N1 / M2-N2a (architect ruling B, 2026-06-13) ── STRICT-
        // SEQUENTIAL offline-origin drain.  The whole drain cohort is
        // `fs_mode='OFFLINE'` (a strict M2-01 predecessor chain: each doc
        // signs `previous_hash = unsigned(prior issued doc)`), so we MUST
        // NOT process/send a doc whose predecessor did not reach ACK
        // (cascade-reject / broken wire-chain).  The chain therefore STOPS
        // at the FIRST non-ACK doc; higher-`lnd` successors are NOT
        // processed this tick.  Online-origin docs are NOT in this cohort —
        // they converge via the separate `online_convergence` tick, behaviour
        // untouched.  Escalation policy (ruling B):
        //   - terminal / non-self-resolving (REJECTED, doc-level manual,
        //     SupersededHeld-without-B1-v2) → halt + escalate the FN to
        //     `RequiresManualReconciliation` REGARDLESS of shift_state (plain
        //     `Opened` via whitelist edge 15; pending-drain via edges 6/14) —
        //     a durable operator surface, never a silent GoingOnline/Draining
        //     wedge (the REJECTED doc leaves the cohort, so without this it
        //     would wedge forever per M2-N2a).
        //   - transient / retryable (HoldFnDrain, ERROR_RETRYABLE,
        //     probe-required `Failed{manual_recon:false}`) → halt the chain
        //     for THIS tick only, NO Manual — preserving the §6.5 retry budget
        //     + REC-1 tier degradation (a transient blip must NOT escalate to
        //     Manual on the first hold).  A HoldFnDrain / ERROR_RETRYABLE doc
        //     stays in the cohort and is re-probed next tick.  A SEND with no
        //     answer is NOT retried next tick: `record_outcome` holds it
        //     `SENDING` (out of the cohort) and stops the register; the held
        //     resolver owns it (bd `PRRO_GATE-e69`, module docs).
        match verdict {
            DocVerdict::Advanced => {
                // ACK predecessor — the strict chain may advance to lnd+1.
            }
            DocVerdict::AdvancedOverLostRequest => {
                // The document is confirmed, and the tax service's chain tip is a code request of
                // ours after it that the ledger has not settled: the next document — the session's
                // END too — does not chain from that tip and would be refused `-12`, its bytes gone.
                // Nothing more in this run; the next one looks before its first send (step 3c) and
                // re-chains the rest onto the request.
                tracing::info!(
                    fiscal_number,
                    document_id = %hex_lower(doc.document_id.as_bytes()),
                    "drain: confirmed over a code request whose answer was lost; the rest waits for \
                     the next run, which re-chains it onto the request"
                );
                return Ok(summary);
            }
            DocVerdict::HoldFnDrain {
                class,
                projection,
                consecutive_holds,
                unanswered,
            } => {
                // Transient hold: halt the chain THIS tick, NO Manual, keep
                // the REC-1 tier budget alive (doc stays in cohort, retries
                // next tick).  Record via the projection-specific method so
                // `finalize_drain` emits `OFFLINE_DRAIN_PARTIAL` with the
                // correct reason.
                let class_str = failure_class_for(class).to_string();
                summary.record_doc_held(doc.document_id, projection, class_str);
                // **REC-1 Phase 2a.1 (2026-05-24)** — Tier 1+2 degradation
                // triggers for a persistently-held predecessor (the strict
                // chain stays blocked behind it across ticks).  ErRedriveQueued
                // (consecutive_holds=0 by 1c-post reset) bypasses both tiers.
                // Tier 2 checked first (more severe; implies Tier 1 last cycle).
                if consecutive_holds >= 50
                    && matches!(
                        projection,
                        HoldFnDrainProjection::HeldAtSent | HoldFnDrainProjection::HeldAtKvt1
                    )
                {
                    trigger_tier_2_stop_mode(
                        pool,
                        fiscal_number,
                        doc.document_id,
                        consecutive_holds,
                    )
                    .await?;
                } else if consecutive_holds >= 10
                    && matches!(
                        projection,
                        HoldFnDrainProjection::HeldAtSent | HoldFnDrainProjection::HeldAtKvt1
                    )
                {
                    trigger_tier_1_prolonged_hold(
                        pool,
                        doc.document_id,
                        projection,
                        consecutive_holds,
                    )
                    .await?;
                }
                // bd `PRRO_GATE-e69` step 3 — the head's `lastChk` SAID NOTHING about what the tax
                // service holds (no answer, an error status, `-3` / `-4`, a body that does not
                // decode, a check that cannot be opened): the drain only REPORTS it in its summary;
                // the decision about the register's mode is the supervisor's scheduled drain tick's
                // (`drain_interrupt`). An answer that can be read is not this.
                if unanswered {
                    summary.record_held_because_lastchk_not_asked();
                }
                break;
            }
            DocVerdict::AnswerBehindHeld { projection } => {
                // bd `PRRO_GATE-acif` — the tax service's answer about this document is behind: it
                // waits where it is and the chain stops for THIS tick, counted like any hold (the
                // scheduled back-off is a hold's). NO tier: the hold counter was not touched. What
                // becomes of the register's mode is the supervisor's, as above.
                summary.record_doc_held(doc.document_id, projection, "answer_behind".to_string());
                summary.record_held_because_answer_behind();
                break;
            }
            DocVerdict::Failed {
                class,
                manual_recon: false,
            } => {
                // Transient/retryable (ERROR_RETRYABLE / probe-required, or a
                // send with no answer): halt the chain THIS tick, NO Manual.
                // An ER / probe-required doc stays in the cohort (ER class-guard
                // / re-probe next tick); a send with no answer is HELD by
                // `record_outcome` (`SENDING`, the register `STOP_MODE`) — not
                // retried by the drain, the held resolver's (module docs).
                // Already recorded as a per-doc failure by `process_one_doc`.
                let _ = class;
                break;
            }
            DocVerdict::Failed {
                class,
                manual_recon: true,
            } => {
                // Terminal / non-self-resolving (REJECTED / doc-level manual):
                // halt + escalate the FN to RequiresManualReconciliation.
                escalate_drain_to_manual(
                    pool,
                    fiscal_number,
                    &ns,
                    doc.document_id,
                    failure_class_for(class),
                    position,
                )
                .await?;
                return Ok(summary);
            }
            DocVerdict::SupersededHeld => {
                // Non-self-resolving while B1-v2 doc-scoped confirmation does
                // not exist: a superseded predecessor is non-ACK from the
                // successor's chain view AND would wedge if merely held
                // (re-superseded every tick).  So halt + escalate Manual.
                // (Reverses SEAM-B-3's sibling-continue per the M2-N1 contract
                // note + ruling B.)  `confirm_drain_doc` already emitted the
                // TIP_SUPERSEDED audit + completed the recovery trace.
                summary.record_doc_held_at_sent(doc.document_id, "superseded".to_string());
                escalate_drain_to_manual(
                    pool,
                    fiscal_number,
                    &ns,
                    doc.document_id,
                    "superseded",
                    position,
                )
                .await?;
                return Ok(summary);
            }
        }
    }

    // ─── Step 6 (C6): finalization branch ────────────────────────────
    //
    // Spec §2.4 + amendment 2026-05-21: evaluate
    // `summary.finalize_eligibility()` and route to one of:
    //
    //   - Eligible → CAS `node_state.mode: GoingOnline → Online`,
    //     CAS `offline_session: Draining → Closed`, mark summary
    //     finalized, emit `OFFLINE_DRAIN_COMPLETED` audit.  All four
    //     writes commit in ONE `with_immediate` envelope so the
    //     drain cannot leave half-finalized state (mode flipped but
    //     session still Draining, etc).
    //   - NotEligible{reason} → emit `OFFLINE_DRAIN_PARTIAL` audit
    //     with the typed reason payload.  Node + session stay in
    //     their pre-drain states; next drain tick re-evaluates.
    //
    // Operator-pinned pre-W12 invariant: the C5 stub
    // `apply_w12_confirmation` ALWAYS returns `DeferredKvt1`, so
    // `advanced_to_kvt1 > 0` blocks finalize via
    // `NotEligibleReason::DocsDeferredAtKvt1`.  The Eligible branch
    // is structurally unreachable pre-W12 (drain cannot synthesize
    // real Ack proof).  W12 PR plugs `lastChk` evidence → Acked
    // outcomes → eligibility flips to Eligible.

    // B10 (W10b) — once all CONTENT docs are Ack (Eligible), mint+send the
    // DocType=10 (OFFLINE_SESSION_END) as the LAST offline doc (dossier §10).
    // It closes the DPS offline window.  Only when it reaches ACK does the
    // finalize close the session; if it holds, `finalize_drain` emits PARTIAL
    // and the session re-enters next tick (the ensure-step adopts the pending
    // END, no re-mint).  Runs ONLY on content-eligible so a half-drained
    // backlog never gets a premature END.
    if matches!(
        summary.finalize_eligibility(),
        FinalizeEligibility::Eligible
    ) {
        let end = ensure_and_drain_session_end(
            pool,
            deps,
            fiscal_number,
            session_id,
            &ns,
            &mut summary,
            clock,
            end_by,
        )
        .await?;
        if end == EndStep::RefusedNotDue {
            return Ok(summary);
        }
    }

    finalize_drain(pool, fiscal_number, session_id, &ns, &mut summary, clock).await?;
    Ok(summary)
}

// ─── C4: per-doc loop helpers ────────────────────────────────────────

/// Outcome bucket for a single doc — used by [`drain`] to detect the
/// pending-drain shift halt condition (spec amendment 2026-05-21).
///
/// `Failed::manual_recon` distinguishes manual-recon-class outcomes
/// (TerminalReject, FnConfigError, WrapperBug, MacRecovery,
/// OperatorEscalation, StateConflict, DocumentMissing, SignerRefused,
/// all `StageSendError`) from transient / hold-class outcomes
/// (TransientRetry, ProbeRequired).  Only manual-recon-class outcomes
/// trigger the pending-drain halt + shift escalation per spec §3.5
/// gravity principle (Manual = last resort; transient/hold retains
/// retry budget).
///
/// `class: FailureClass` is `Copy` — no per-failure allocation in the
/// loop; the stable-string conversion happens once at the audit emit
/// and once at `record_doc_failure` (which forces ownership via the
/// `String` argument shape inherited from C2's
/// [`DrainSummary::record_doc_failure`]).
enum DocVerdict {
    Advanced,
    Failed {
        class: FailureClass,
        manual_recon: bool,
    },
    /// **M3b W12 Commit 2** — drain-stop verdict introduced for the
    /// W12 KVT2 confirmation flow.  Helper-heavy ownership in
    /// `services::offline_sync::kvt2_confirm::confirm_drain_doc`
    /// commits its envelope(s); caller (drain entry-point) maps the
    /// outcome to this verdict.  Drain loop stops at the held doc
    /// (no further docs this tick); pending-drain shifts do NOT
    /// escalate to Manual on HoldFnDrain (W0b state-unchanged
    /// contract); `projection` distinguishes durable doc state for
    /// summary accounting per [`HoldFnDrainProjection`].
    ///
    /// **5b.2 (2026-05-24)**: production-constructed by
    /// `process_via_lastchk_replay` (SentReplay HoldFnDrain
    /// projection mapping per plan §412); previously dead-coded for
    /// 5b.1 foundation phase.  Tests in `w12_control_surface_tests`
    /// also construct the variant directly to lock the projection +
    /// summary + finalize contracts in isolation.
    ///
    /// **Commit 6.1.2 (2026-05-24) — REC-1 Tier wiring**: `consecutive_
    /// holds` field plumbed from kvt2_confirm's
    /// `ConfirmDrainOutcome::HoldFnDrain.consecutive_holds`.  Used by
    /// drain orchestrator для Tier 1 (>= 10 → `KVT2_CONFIRM_PROLONGED_
    /// HOLD` audit Warning) + Tier 2 (>= 50 → STOP_MODE CAS +
    /// `OFFLINE_DRAIN_FN_STOP_MODE` audit Critical) trigger checks.
    /// 0 для `ErRedriveQueued` projection (counter reset by Envelope
    /// 1c-post atomically з Sent→ER advance).
    HoldFnDrain {
        class: FailureClass,
        projection: HoldFnDrainProjection,
        consecutive_holds: i64,
        /// `ConfirmDrainOutcome::HoldFnDrain.unanswered`: the tax service said nothing about what
        /// it holds.
        unanswered: bool,
    },
    /// `ConfirmDrainOutcome::AdvancedOverLostRequest`: this document is confirmed (recorded as
    /// [`Self::Advanced`] is), nothing after it may be sent in this run.
    AdvancedOverLostRequest,
    /// **SEAM-B-3 (architect-locked contract, 2026-06-13)** — the
    /// SentReplay-exclusive superseded outcome
    /// (`ConfirmDrainOutcome::SupersededHeld`).  A SENT doc that is NOT the
    /// FN's newest submitted doc: its `last_chk` Mismatch is non-fatal (a
    /// newer submitted doc became the tip).  The doc's ACK status is UNKNOWN
    /// from `last_chk` (acked-then-superseded OR never acked), so it is
    /// HELD in SENT (no state change; NOT concluded; `confirm_drain_doc`
    /// already emitted the `TIP_SUPERSEDED` audit + completed the recovery
    /// trace).
    ///
    /// **M2-N1 ruling B (2026-06-13) — HALT + escalate Manual (REVERSES
    /// SEAM-B-3's sibling-continue).**  Under strict-sequential drain a
    /// superseded predecessor is non-ACK from the successor's chain view, and
    /// it is non-self-resolving without B1-v2 (re-superseded every tick →
    /// would wedge if merely held).  So the drain loop records it as
    /// held-at-sent and escalates the FN to `RequiresManualReconciliation`
    /// (operator surface), then returns — it does NOT continue past it (the
    /// successor must not be sent off an unconfirmed predecessor).  No tier
    /// (REC-1) accounting: superseded is NOT a transient retry-hold.
    SupersededHeld,
    /// The tax service's answer about the document is behind
    /// (`ConfirmDrainOutcome::AnswerBehindHeld`): the drain stops at it for this tick — no tier, no
    /// escalation — and the summary says why.
    AnswerBehindHeld {
        projection: HoldFnDrainProjection,
    },
}

/// **M3b W12 Commit 2** — projection for [`DocVerdict::HoldFnDrain`]
/// that separates drain-stop CONTROL (shared) from durable-state
/// ACCOUNTING (per-context).
///
/// Caller projects per `Kvt2ConfirmSource` (see plan
/// §"Source-context routing matrix"):
/// - `Kvt2ConfirmSource::SentFresh` Hold → `HeldAtSent` (pre-Envelope-1a
///   commit; doc state still `Sent`).
/// - `Kvt2ConfirmSource::SentReplay` Hold → `HeldAtSent` (doc state
///   stays `Sent` after 1c-hold trace.complete-no-state-change).
/// - `Kvt2ConfirmSource::Kvt1Reentry` Hold → `HeldAtKvt1` (doc state
///   stays `Kvt1`).
/// - `ErRedriveQueued` has no producer: an empty answer about a `SENT`
///   document is one that is behind.
///
/// Routes to projection-specific [`DrainSummary`] recording method
/// (`record_doc_held_at_kvt1` / `record_doc_held_at_sent` /
/// `record_doc_er_redrive_queued`) which feeds the matching
/// [`NotEligibleReason`] when `finalize_eligibility` is computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldFnDrainProjection {
    /// Doc state stays `Kvt1` (Kvt1 re-entry Hold).
    HeldAtKvt1,
    /// Doc state stays `Sent` (SentFresh Hold pre-Envelope-1a OR
    /// SentReplay Hold post-1c-hold).
    HeldAtSent,
    /// Doc state advanced `Sent → ErrorRetryable` via Envelope 1c-post;
    /// next-tick ER cohort dispatch + bounded Pattern B redrive.
    ErRedriveQueued,
}

/// The verdict of a confirmed document: may the chain go on past it in this run?
fn advanced_verdict(confirmed: &kvt2_confirm::ConfirmDrainOutcome) -> DocVerdict {
    match confirmed {
        kvt2_confirm::ConfirmDrainOutcome::AdvancedOverLostRequest => {
            DocVerdict::AdvancedOverLostRequest
        }
        _ => DocVerdict::Advanced,
    }
}

/// Map `RetryClass` → "is this a manual-recon-class outcome for
/// pending-drain halt purposes?" per spec §6.2 + §6.3 + §3.5.
///
/// True for TerminalReject / FnConfigError / WrapperBug / MacRecovery
/// / OperatorEscalation; false for TransientRetry / ProbeRequired
/// (operator-confirmed: transient transport / probe-required cases
/// retain retry budget — escalating to Manual would contradict the
/// "Manual is last resort" gravity rule).
fn is_manual_recon_retry_class(retry: RetryClass) -> bool {
    match retry {
        RetryClass::TerminalReject
        | RetryClass::FnConfigError
        | RetryClass::WrapperBug
        | RetryClass::MacRecovery
        | RetryClass::OperatorEscalation
        | RetryClass::DrainChainSettleRetry => true,
        RetryClass::TransientRetry | RetryClass::ProbeRequired => false,
    }
}

/// Is the answer to a document the drain sent one for a person: its shift goes to manual
/// reconciliation ([`is_manual_recon_retry_class`])? Not `-13`, "this register is not registered"
/// (bd `PRRO_GATE-6ax5`): it says nothing about the document, which rests as after a lost answer
/// (`delivery_reservation::held_as_not_registered`). `-14`, a matter of the key, has the same class
/// and stays a person's. THE one place of the drain that decides it.
fn answer_is_for_a_person(class: RetryClass, code: Option<i32>) -> bool {
    !is_not_registered_code(code) && is_manual_recon_retry_class(class)
}

/// Dispatch one doc by its persisted `state` (spec amendment
/// 2026-05-21 cohort dispatch contract; post MED-C5-4 KVT2 deferral;
/// M3b W9b ER-class-guard 2026-05-22 ER split):
/// - `OFFLINE_LOCAL_ACK` → wire send via [`process_via_stage_send`]
///   (W9a 4-pre source whitelist).  No retry_class history is expected
///   on this branch: the doc has been offline-acked but never sent to
///   DPS, so no transport_trace row exists.
/// - `ERROR_RETRYABLE` → [`process_via_er_class_guard`] reads the
///   durable last-attempt `retry_class` and applies the
///   redrive-vs-escalate policy shared with
///   [`crate::services::reconciliation::boot_phase::dispatch_error_retryable_by_class`]
///   (M3b W9b HIGH-M3B-01 fix).  Non-`TransientRetry` classes do NOT
///   reach [`stage_send::run`] — re-driving would violate the
///   `stage_send.rs:18` caller obligation table.
/// - `SENT` → lastChk pre-flight via `process_via_lastchk_replay`
///   (closes I4 restart safety per spec §6).  No wire fall-through:
///   Mismatch / Decode / Unexpected route to manual-recon failure;
///   NotFound downgrades to `ErrorRetryable` for next-tick Pattern B
///   re-drive (HIGH-C5-3); TransportRetry keeps the doc SENT for
///   the next tick to re-probe.
/// - `KVT1` → `process_via_w12_only` (no wire; reads persisted
///   `doc.server_fiscal_no` + invokes
///   `kvt2_confirm::confirm_drain_doc(Kvt1Reentry, ...)` → Envelope
///   1b (2-CAS Kvt1Raw + Kvt1→Kvt2 + audit) + Envelope 2 on Acked
///   per M3b W12 Commit 5).
/// - `KVT2` → **M3b W12 Commit 3** `process_via_w12_kvt2_advance`
///   (calls `stage_finalize::run` for idempotent Kvt2→Ack advance;
///   reverses MED-C5-4 deferral).  Surfaces mid-tick crash recovery
///   between Envelope 1 (W12 Kvt1→Kvt2 advance) and Envelope 2
///   (`stage_finalize::run` Kvt2→Ack).
/// - Other states → `BootError::Internal` (cohort walker SELECT
///   filter breach).
///
/// Each branch appends to [`DrainSummary`] + emits exactly one audit
/// row (`OFFLINE_DRAIN_DOC_ADVANCED` / `_DOC_FAILED`).  Only
/// infrastructure failures propagate (audit append sqlx error,
/// post-stage_send Sent→Kvt1 CAS non-Applied, node_state shift_state
/// mirror UPDATE drift during pending-drain escalation).
async fn process_one_doc(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    doc: &fiscal_documents::DocumentRow,
    summary: &mut DrainSummary,
) -> Result<DocVerdict, BootError> {
    match doc.state {
        DocState::OfflineLocalAck => {
            process_via_stage_send(pool, deps, fiscal_number, doc, summary).await
        }
        DocState::ErrorRetryable => {
            process_via_er_class_guard(pool, deps, fiscal_number, doc, summary).await
        }
        DocState::Sent => process_via_lastchk_replay(pool, deps, fiscal_number, doc, summary).await,
        DocState::Kvt1 => process_via_w12_only(pool, fiscal_number, doc, summary, deps).await,
        DocState::Kvt2 => process_via_w12_kvt2_advance(pool, fiscal_number, doc, summary).await,
        other => Err(BootError::Internal(format!(
            "backlog_drain({fiscal_number}): cohort walker returned unexpected \
             doc.state {state} for doc {hex} (SELECT must filter to drain \
             candidates: OFFLINE_LOCAL_ACK | SENT | KVT1 | KVT2 | ERROR_RETRYABLE \
             post M3b W12 Commit 3 KVT2 cohort widening)",
            state = other.as_str(),
            hex = hex_lower(doc.document_id.as_bytes()),
        ))),
    }
}

/// Process a doc in `OFFLINE_LOCAL_ACK` or `ERROR_RETRYABLE` state
/// through `stage_send::run` (W9a 4-pre source whitelist accepts
/// both).  On `Sent`, inline-advance Sent → Kvt1 via the C5 W12
/// stub helper.  Per-doc failures surface via
/// [`DocVerdict::Failed`] (no `?` propagation).
async fn process_via_stage_send(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    // M3b W12 Commit 4b.3 (2026-05-22): `fiscal_number` no longer
    // used directly — Sent branch now delegates to
    // `kvt2_confirm::confirm_drain_doc` which sources FN internally
    // from `doc.fiscal_number`.  Param kept on signature for
    // symmetry with sibling dispatch helpers
    // (`process_via_lastchk_replay`, `process_via_w12_only`) and
    // for future Commit 5/5b consumers.
    _fiscal_number: &str,
    doc: &fiscal_documents::DocumentRow,
    summary: &mut DrainSummary,
) -> Result<DocVerdict, BootError> {
    let outcome = stage_send::run(pool, deps.dps, doc.document_id, Some(deps.signing_ctx)).await;
    let id_hex = hex_lower(doc.document_id.as_bytes());

    match outcome {
        Ok(StageSendOutcome::Sent {
            server_fiscal_no,
            attempt_no,
        }) => {
            // **M3b W12 Commit 4b.3 (2026-05-22)** — Sent-source W12
            // wiring per plan §410.  stage_send committed doc to Sent
            // inside its own 4-b envelope; we now ask DPS
            // (`tax_answer::ask_whole`) whether the receipt
            // is recognized, then on Acked converge Sent→Kvt1→Kvt2→Ack
            // via Envelope 1a (atomic) + Envelope 2 (`stage_finalize::
            // run` Kvt2→Ack).
            //
            // **MED-PR70-R11-01 handoff**: `expected_server_fiscal_no`
            // sourced from `StageSendOutcome::Sent { server_fiscal_no
            // }` (just stamped this tick by stage_send 4-b), NOT from
            // the pre-stage_send cohort snapshot `doc.server_fiscal_no`
            // (which is `None` at SELECT time per stage_send 4-b
            // invariant).
            //
            // **SentFresh source-context routing** (helper-internal):
            //   the table of `kvt2_confirm`'s module docs.
            let confirm_outcome = kvt2_confirm::confirm_drain_doc(
                pool,
                deps.dps,
                doc,
                &server_fiscal_no,
                deps.fn_sign,
                kvt2_confirm::Kvt2ConfirmSource::SentFresh,
                Some(attempt_no.into()),
            )
            .await?;
            match confirm_outcome {
                kvt2_confirm::ConfirmDrainOutcome::Advanced
                | kvt2_confirm::ConfirmDrainOutcome::AdvancedOverLostRequest => {
                    summary.record_doc_advanced(
                        &W12ConfirmOutcome::Acked {
                            server_fiscal_no: server_fiscal_no.clone(),
                        },
                        /* via_lastchk_replay */ false,
                    );
                    Ok(advanced_verdict(&confirm_outcome))
                }
                kvt2_confirm::ConfirmDrainOutcome::HoldFnDrain {
                    projection,
                    consecutive_holds,
                    class,
                    unanswered,
                } => Ok(DocVerdict::HoldFnDrain {
                    class,
                    projection,
                    consecutive_holds,
                    unanswered,
                }),
                kvt2_confirm::ConfirmDrainOutcome::SupersededHeld => {
                    // **SEAM-B-3 (2026-06-13)**: structurally unreachable.
                    // This is the SentFresh confirm path (doc just sent
                    // this tick); the superseded exception is SentReplay-
                    // exclusive (superseded=false here), so confirm_drain_doc
                    // cannot return SupersededHeld.  Fail-loud on regression.
                    Err(BootError::Internal(format!(
                        "process_via_stage_send({id_hex}): SupersededHeld is \
                         SentReplay-exclusive; SentFresh cannot produce it \
                         (kvt2_confirm routing regression)"
                    )))
                }
                // Just sent, and the tax service still shows the document before it.
                kvt2_confirm::ConfirmDrainOutcome::AnswerBehindHeld { projection } => {
                    Ok(DocVerdict::AnswerBehindHeld { projection })
                }
                kvt2_confirm::ConfirmDrainOutcome::ChainSeedMismatch { .. } => {
                    // **AUD-L2-1b defense-in-depth**: structurally unreachable in
                    // the offline drain — offline-origin docs skip stage_finalize's
                    // online-origin seed guard (`offline_fiscal_no.is_none()`), so
                    // confirm_drain_doc cannot surface ChainSeedMismatch here.  The
                    // shared ConfirmDrainOutcome forces an arm; route to a manual-
                    // recon Failed so the drain loop escalates (mirrors the M2-04
                    // stage_finalize ChainSeedMismatch downcast).
                    Ok(DocVerdict::Failed {
                        class: FailureClass::ChainSeedMismatch,
                        manual_recon: true,
                    })
                }
            }
        }
        Ok(StageSendOutcome::Routed {
            decision,
            attempt_no,
            wire_status_code,
            wire_error_message,
        }) => {
            let class = failure_class_for_retry(decision.retry_class);
            let not_registered = is_not_registered_code(wire_status_code);
            let manual_recon = answer_is_for_a_person(decision.retry_class, wire_status_code);
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            summary.register_not_registered |= not_registered;
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "retry_class": decision.retry_class.as_str(),
                "target_state": decision.target_state.as_str(),
                "attempt_no": attempt_no,
                "wire_status_code": wire_status_code,
                "wire_error_message": wire_error_message,
                "manual_recon_class": manual_recon,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon,
            })
        }
        Ok(StageSendOutcome::StateConflict { observed }) => {
            let class = FailureClass::StateConflict;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "observed_state": observed.as_str(),
                "manual_recon_class": true,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        Ok(StageSendOutcome::DocumentMissing) => {
            let class = FailureClass::NotFound;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "manual_recon_class": true,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        Ok(StageSendOutcome::SignerRefused(mismatch)) => {
            let class = FailureClass::SignerRefused;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "mismatch_detail": mismatch.to_string(),
                "manual_recon_class": true,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        Err(send_err) => {
            let class = failure_class_for_send_err(&send_err);
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "send_error_detail": send_err.to_string(),
                "manual_recon_class": true,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
    }
}

/// M3b W9b ER-class-guard (HIGH-M3B-01 fix, 2026-05-22).
///
/// Process a doc in `ERROR_RETRYABLE` state through the shared
/// redrive-vs-escalate policy
/// ([`crate::services::reconciliation::er_redrive_policy::evaluate_er_redrive`]).
/// The policy gates wire re-drive on the durable last-attempt
/// `retry_class` + `MAX_BOOT_ATTEMPTS` budget; only `TransientRetry`
/// under budget is allowed to re-enter [`stage_send::run`] (matching
/// the `stage_send.rs:18` caller obligation).  Other classes either:
///   - escalate to `RequiresManualReconciliation` (manual-recon — halts
///     pending-drain shifts via the outer loop's escalation ladder);
///   - hold in `ERROR_RETRYABLE` (ProbeRequired / Indeterminate —
///     sibling-continue, retains retry budget for a future tick where
///     evidence may resolve).
///
/// Each branch:
///   - escalations CAS `ErrorRetryable → RequiresManualReconciliation` and
///     emit `OFFLINE_DRAIN_ER_ESCALATED_TO_MANUAL` audit inside ONE
///     `with_immediate` envelope (atomic), then emit the standard
///     per-doc `OFFLINE_DRAIN_DOC_FAILED` audit afterwards;
///   - holds emit only the `OFFLINE_DRAIN_DOC_FAILED` audit (no CAS).
///
/// Both paths return `DocVerdict::Failed`; the `manual_recon` flag
/// drives the outer pending-drain halt decision.
async fn process_via_er_class_guard(
    pool: &SqlitePool,
    // CS-3 S7-1 (R6): escalation-only now — the transient re-wire arm (`process_via_stage_send`)
    // was deleted, so the DPS view is intentionally unused here. Kept for signature stability with
    // the drain dispatch call-site; full param drop deferred to the R7 sweep.
    _deps: &RuntimeView<'_>,
    fiscal_number: &str,
    doc: &fiscal_documents::DocumentRow,
    summary: &mut DrainSummary,
) -> Result<DocVerdict, BootError> {
    use crate::services::reconciliation::boot_phase::MAX_BOOT_ATTEMPTS;
    use crate::services::reconciliation::er_redrive_policy::{
        evaluate_er_redrive, ErRedriveDecision,
    };

    let id_hex = hex_lower(doc.document_id.as_bytes());
    let decision = evaluate_er_redrive(pool, doc.document_id)
        .await
        .map_err(BootError::Database)?;

    match decision {
        // CS-3 S7-1 (R6): the `Redrive` arm is DELETED. A transient ErrorRetryable no longer
        // re-invokes `process_via_stage_send` (that would be a SECOND wire for an already
        // CALL_STARTED doc — double-issue). `evaluate_er_redrive` now returns
        // `EscalateManual { TransientRetry }`, handled by the EscalateManual arm below → RMR.
        ErRedriveDecision::BudgetExhausted { attempts_used } => {
            cas_er_to_manual_via_drain(
                pool,
                fiscal_number,
                doc.document_id,
                RetryClass::TransientRetry.as_str(),
                Severity::Error,
                "budget_exhausted",
            )
            .await?;
            let class = FailureClass::BudgetExhausted;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "retry_class": RetryClass::TransientRetry.as_str(),
                "attempts_used": attempts_used,
                "max_boot_attempts": MAX_BOOT_ATTEMPTS,
                "manual_recon_class": true,
                "dispatch_via": "er_class_guard",
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        ErRedriveDecision::EscalateManual { class: rc } => {
            cas_er_to_manual_via_drain(
                pool,
                fiscal_number,
                doc.document_id,
                rc.as_str(),
                Severity::Error,
                "non_retryable_class",
            )
            .await?;
            let class = failure_class_for_retry(rc);
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "retry_class": rc.as_str(),
                "manual_recon_class": true,
                "dispatch_via": "er_class_guard",
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        ErRedriveDecision::EscalateInconsistent { class: rc } => {
            // TerminalReject + ER = structural inconsistency: routing
            // module lands TerminalReject directly in `Rejected`, never
            // in `ErrorRetryable`.  CRITICAL severity audit.
            cas_er_to_manual_via_drain(
                pool,
                fiscal_number,
                doc.document_id,
                rc.as_str(),
                Severity::Critical,
                "terminal_reject_inconsistent",
            )
            .await?;
            let class = failure_class_for_retry(rc);
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "retry_class": rc.as_str(),
                "manual_recon_class": true,
                "structural_inconsistency": true,
                "dispatch_via": "er_class_guard",
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        ErRedriveDecision::HoldProbeRequired => {
            // No CAS — doc stays in ER; sibling-continue.
            // `manual_recon: false` preserves the per-spec §3.5 gravity
            // rule (probe-required is not "last resort manual").
            let class = FailureClass::WireRoutingProbeRequired;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "retry_class": RetryClass::ProbeRequired.as_str(),
                "manual_recon_class": false,
                "hold_reason": "probe_required",
                "dispatch_via": "er_class_guard",
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: false,
            })
        }
        ErRedriveDecision::HoldIndeterminate => {
            // No CAS — durable retry_class evidence missing; mirror boot
            // semantics (Severity::Error audit at the boot helper).  Drain
            // surfaces the same forensic state via `OFFLINE_DRAIN_DOC_FAILED`
            // + non-manual-recon flag (operator-pinned 2026-05-22 scope).
            let class = FailureClass::RetryClassIndeterminate;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "retry_class": serde_json::Value::Null,
                "manual_recon_class": false,
                "hold_reason": "retry_class_indeterminate",
                "dispatch_via": "er_class_guard",
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: false,
            })
        }
    }
}

/// M3b W9b ER-class-guard helper — CAS `ErrorRetryable →
/// RequiresManualReconciliation` + audit `OFFLINE_DRAIN_ER_ESCALATED_TO_MANUAL`
/// inside ONE `with_immediate` envelope (atomic per I8: state machine
/// CAS and audit row never split across tx boundaries).
///
/// The whitelisted edge `(ErrorRetryable, RequiresManualReconciliation)`
/// is shared with the boot dispatcher (declared at
/// `fiscal_documents::allowed_transition` line 194).  This helper is
/// drain-flavored — uses `OFFLINE_DRAIN_*` audit event types instead of
/// boot's `BOOT_ER_*`.
///
/// Idempotent under tick replay: the CAS `WHERE state = 'ERROR_RETRYABLE'`
/// guard makes a second invocation produce `TransitionOutcome::Conflict`,
/// which is treated as a structural drift (re-entering an already-escalated
/// doc indicates a missed walker filter — surfaces as `BootError::Internal`).
async fn cas_er_to_manual_via_drain(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    retry_class_label: &str,
    severity: Severity,
    rationale: &'static str,
) -> Result<(), BootError> {
    let retry_class_owned = retry_class_label.to_string();
    let fiscal_number_owned = fiscal_number.to_string();
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let outcome = fiscal_documents::transition_state(
                tx,
                doc_id,
                DocState::ErrorRetryable,
                DocState::RequiresManualReconciliation,
            )
            .await?;
            if matches!(outcome, TransitionOutcome::Applied) {
                let payload = serde_json::json!({
                    "fiscal_number": fiscal_number_owned,
                    "document_id": hex_lower(doc_id.as_bytes()),
                    "retry_class": retry_class_owned,
                    "rationale": rationale,
                    "dispatch_via": "er_class_guard",
                });
                audit_log::append_tx(
                    tx,
                    AUDIT_ENTITY_DOC,
                    &hex_lower(doc_id.as_bytes()),
                    "OFFLINE_DRAIN_ER_ESCALATED_TO_MANUAL",
                    severity,
                    None,
                    Some(&payload.to_string()),
                )
                .await?;
            }
            Ok::<TransitionOutcome, anyhow::Error>(outcome)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })?;

    if !matches!(outcome, TransitionOutcome::Applied) {
        return Err(BootError::Internal(format!(
            "backlog_drain({fiscal_number}): doc {doc_hex} CAS ErrorRetryable→RequiresManualReconciliation \
             produced {outcome} (App reconcile mutex should prevent races; non-Applied here \
             indicates structural drift — walker emitted a doc that is no longer in ER)",
            doc_hex = hex_lower(doc_id.as_bytes()),
            outcome = outcome_as_str(outcome),
        )));
    }
    Ok(())
}

/// Process a doc in `SENT` state via `lastChk` pre-flight (spec
/// §2.3 Step A — replay rediscovery).  Match → advance via the W12
/// stub (Sent→Kvt1) with audit `replay_short_circuit=true`.  Other
/// probe outcomes record per-doc failure (manual or non-manual per
/// outcome class).
///
/// **No wire fall-through**: a `SENT` doc has crossed the wire-send
/// threshold — re-driving via `stage_send::run` would double-fiscalize
/// (4-pre source whitelist would reject Sent → Sending and the
/// outcome would be StateConflict).  This helper records per-doc
/// failure on lastChk non-Match and leaves the doc in `SENT` for
/// the next drain tick.
///
/// **Server_fiscal_no NULL on SENT** is a structural invariant breach
/// (stage_send 4-b stamps both atomically with the CAS Sending→Sent);
/// surfaces as a per-doc Internal-class failure for forensic audit.
/// **M3b W12 Commit 5b.2 (plan §412 production wiring, 2026-05-24)**
/// — replaces the pre-W12 probe →
/// `apply_w12_confirmation`/`downgrade_sent_to_error_retryable_for_retry`
/// dispatch with the canonical `confirm_drain_doc(SentReplay)` W12
/// chain; the table of what every answer means is in its module docs.
///
/// **Behavioral pivot vs pre-W12** (operator runbook entry — significant
/// audit semantics shift; see plan §412 MED-1):
/// - **Match + non-empty data_sign**: pre-W12 stopped at `Kvt1` (stub
///   `DeferredKvt1`); now advances all the way through
///   `Sent → Kvt1 → Kvt2 → Ack` atomically via Envelope 1a-replay
///   (5-write bundled) + Envelope 2 (`stage_finalize::run`).
/// - **Match + empty data_sign**: pre-W12 marked
///   `failure_class=Internal, manual_recon=true` (manual recon required);
///   now classified `Hold(LastChkDataSignEmpty)` → `HoldFnDrain` with
///   transient retry (next tick re-probes).  Operator dashboards
///   transition from "manual recon needed" to "KVT2_CONFIRM_HOLD" audit.
/// - **"No document of the register"**: the document was answered with its
///   number, so the answer is late — it waits `SENT`, as for an answer that
///   names an older document of ours; no transition, no stop, no counter.
/// - **Mismatch**: read by `reconciliation::tax_answer`; a foreign check
///   emits `KVT2_CONFIRM_STRUCTURAL_DRIFT` (Severity::Error) via bundled
///   Envelope 1c-drift, then `BootError::Internal` halts the FN drain.
/// - **TransportRetry / DecodeEscalate / Unexpected**: pre-W12 per-doc
///   failure (drain continued); W12 maps to `Hold(DpsTransport |
///   DpsDecode | DpsServer | DpsAuthorization)` → bundled Envelope
///   1c-hold + `HoldFnDrain { HeldAtSent }` (doc stays in Sent;
///   drain halts; next tick re-probes via SentReplay).
///
/// **Invariants**:
/// - I1: DPS call (`tax_answer::ask_whole`) sits OUTSIDE any `with_immediate`
///   (1c-pre commits + releases tx BEFORE wire; outcome envelopes open
///   NEW tx after wire returns).
/// - I4: Acked path is 5-write atomic; crash between `transport_trace.
///   complete_tx` and `Sent→Kvt1` CAS is single-tx undone; post-tx crash
///   before stage_finalize recovers via `stage_finalize::run AlreadyAcked`.
/// - I8: bundled trace.complete + outcome audit row per plan §412 (every
///   outcome path emits both forensic markers atomically).
async fn process_via_lastchk_replay(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    doc: &fiscal_documents::DocumentRow,
    summary: &mut DrainSummary,
) -> Result<DocVerdict, BootError> {
    let id_hex = hex_lower(doc.document_id.as_bytes());
    // Source canonical expected_server_fiscal_no per MED-PR70-R11-01 —
    // SENT cohort row was stage_send-stamped (4-b invariant); None
    // here is state-machine breach.  Emit drift envelope + halt
    // (mirrors `process_via_w12_only` Kvt1Reentry pattern from
    // Commit 5 Δ MED-W12C5-01 fix).
    let expected_server_fiscal_no = match doc.server_fiscal_no.as_deref() {
        Some(s) => s,
        None => {
            kvt2_confirm::commit_drift_envelope_1c_drift_light(
                pool,
                fiscal_number,
                &id_hex,
                kvt2_confirm::Kvt2ConfirmSource::SentReplay,
                &kvt2_confirm::Kvt2ConfirmStructuralReason::ServerFiscalNoMissing,
            )
            .await?;
            return Err(BootError::Internal(format!(
                "process_via_lastchk_replay({fn_id}): doc {id_hex} at state Sent has \
                 NULL server_fiscal_no — stage_send 4-b stamp invariant breach \
                 (Sent cohort row ALWAYS implies stage_send stamped it).  \
                 KVT2_CONFIRM_STRUCTURAL_DRIFT audit emitted prior to halt.",
                fn_id = fiscal_number,
            )));
        }
    };
    let confirm_outcome = kvt2_confirm::confirm_drain_doc(
        pool,
        deps.dps,
        doc,
        expected_server_fiscal_no,
        deps.fn_sign,
        kvt2_confirm::Kvt2ConfirmSource::SentReplay,
        // attempt_no: None — SentReplay's trace attempt_no lives in
        // `transport_trace` (allocated by Envelope 1c-pre INSIDE
        // confirm_drain_doc), NOT on confirm_drain_doc's audit-
        // payload surface.
        None,
    )
    .await?;
    match confirm_outcome {
        kvt2_confirm::ConfirmDrainOutcome::Advanced
        | kvt2_confirm::ConfirmDrainOutcome::AdvancedOverLostRequest => {
            summary.record_doc_advanced(
                &W12ConfirmOutcome::Acked {
                    server_fiscal_no: expected_server_fiscal_no.to_string(),
                },
                /* via_lastchk_replay */ true,
            );
            Ok(advanced_verdict(&confirm_outcome))
        }
        kvt2_confirm::ConfirmDrainOutcome::HoldFnDrain {
            projection,
            consecutive_holds,
            class,
            unanswered,
        } => {
            // SentReplay HoldFnDrain projection maps directly to
            // DocVerdict::HoldFnDrain — drain orchestrator halts on
            // this doc this tick; next tick re-evaluates via SentReplay
            // (HeldAtSent: doc stays Sent, next tick re-probes).
            // **6.1.2**: consecutive_holds plumbed для Tier 1/2 triggers.
            // **6.2 (REC-6)**: class plumbed from kvt2_confirm — granular
            // per-Hold-reason mapping (Transport/Server/Authorization/
            // Decode/Internal/NotFound) replaces hardcoded Transport.
            Ok(DocVerdict::HoldFnDrain {
                class,
                projection,
                consecutive_holds,
                unanswered,
            })
        }
        kvt2_confirm::ConfirmDrainOutcome::SupersededHeld => {
            // **M2-N1 ruling B (2026-06-13)**: the probed SENT doc is superseded
            // by a newer submitted doc (now the tip); its ACK status is UNKNOWN
            // from lastChk.  `confirm_drain_doc` already completed the recovery
            // trace + emitted the TIP_SUPERSEDED audit and left the doc in SENT.
            // Map to the SupersededHeld verdict — per strict-sequential the
            // drain loop HALTS the chain and escalates the FN to Manual
            // (reverses SEAM-B-3's sibling-continue): a superseded predecessor
            // is non-ACK + non-self-resolving, so continuing would send a
            // successor off an unconfirmed predecessor / wedge.
            Ok(DocVerdict::SupersededHeld)
        }
        kvt2_confirm::ConfirmDrainOutcome::AnswerBehindHeld { projection } => {
            Ok(DocVerdict::AnswerBehindHeld { projection })
        }
        kvt2_confirm::ConfirmDrainOutcome::ChainSeedMismatch { .. } => {
            // **AUD-L2-1b defense-in-depth**: structurally unreachable — SentReplay
            // uses the bundled envelope path (NOT advance_to_ack), so it never
            // produces ChainSeedMismatch; and offline-origin docs skip the online-
            // origin seed guard regardless.  The shared ConfirmDrainOutcome forces
            // an arm; route to a manual-recon Failed so the drain loop escalates.
            Ok(DocVerdict::Failed {
                class: FailureClass::ChainSeedMismatch,
                manual_recon: true,
            })
        }
    }
}

/// Process a doc in `KVT1` state via the W12 Kvt1Reentry chain
/// (`confirm_drain_doc(Kvt1Reentry, ...)`).  The doc was previously
/// advanced to `Kvt1` by a prior tick (boot recovery OR prior-tick
/// W12 Hold) and is now eligible for the `lastChk` evidence path
/// via the persisted `server_fiscal_no`.
///
/// **M3b W12 Commit 5 (plan §411, 2026-05-22)**: replaced pre-W12
/// `apply_w12_confirmation` stub call with full W12 chain:
/// `confirm_drain_doc(Kvt1Reentry, ...)` → Envelope 1b (Kvt1Raw +
/// Kvt1→Kvt2 + audit) → Envelope 2 (`stage_finalize::run` Kvt2→Ack)
/// on Acked; every other answer by the table of `kvt2_confirm`'s module
/// docs.
///
/// **MED-PR70-R11-01 handoff**: `expected_server_fiscal_no` sourced
/// from persisted `doc.server_fiscal_no` (Kvt1 state guarantees
/// stamp present per stage_send 4-b invariant) with explicit
/// `BootError::Internal` fail-loud on None — Kvt1 without
/// `server_fiscal_no` is a state-machine invariant breach (cohort
/// walker should never have surfaced it).
async fn process_via_w12_only(
    pool: &SqlitePool,
    _fiscal_number: &str,
    doc: &fiscal_documents::DocumentRow,
    summary: &mut DrainSummary,
    deps: &RuntimeView<'_>,
) -> Result<DocVerdict, BootError> {
    let id_hex = hex_lower(doc.document_id.as_bytes());
    // Source the canonical expected_server_fiscal_no from persisted
    // doc row — Kvt1 state guarantees stage_send 4-b stamped it.
    // **MED-W12C5-01 fix (5 Δ, 2026-05-22)**: emit durable
    // KVT2_CONFIRM_STRUCTURAL_DRIFT audit (Severity::Error) via
    // Envelope 1c-drift-light BEFORE the BootError::Internal halt
    // so forensic operators see the structural breach in audit_log
    // (not just the returned error string).  Doc state untouched.
    let expected_server_fiscal_no = match doc.server_fiscal_no.as_deref() {
        Some(s) => s,
        None => {
            kvt2_confirm::commit_drift_envelope_1c_drift_light(
                pool,
                &doc.fiscal_number,
                &id_hex,
                kvt2_confirm::Kvt2ConfirmSource::Kvt1Reentry,
                &kvt2_confirm::Kvt2ConfirmStructuralReason::ServerFiscalNoMissing,
            )
            .await?;
            return Err(BootError::Internal(format!(
                "process_via_w12_only({fn_id}): doc {id_hex} at state Kvt1 has \
                 NULL server_fiscal_no — stage_send 4-b stamp invariant breach \
                 (Kvt1 ALWAYS implies server_fiscal_no stamped by prior tick).  \
                 KVT2_CONFIRM_STRUCTURAL_DRIFT audit emitted prior to halt.",
                fn_id = doc.fiscal_number,
            )));
        }
    };
    let confirm_outcome = kvt2_confirm::confirm_drain_doc(
        pool,
        deps.dps,
        doc,
        expected_server_fiscal_no,
        deps.fn_sign,
        kvt2_confirm::Kvt2ConfirmSource::Kvt1Reentry,
        // attempt_no: None — Kvt1Reentry has no fresh wire attempt
        // this tick (no stage_send invocation).
        None,
    )
    .await?;
    match confirm_outcome {
        kvt2_confirm::ConfirmDrainOutcome::Advanced
        | kvt2_confirm::ConfirmDrainOutcome::AdvancedOverLostRequest => {
            summary.record_doc_advanced(
                &W12ConfirmOutcome::Acked {
                    server_fiscal_no: expected_server_fiscal_no.to_string(),
                },
                /* via_lastchk_replay */ false,
            );
            Ok(advanced_verdict(&confirm_outcome))
        }
        kvt2_confirm::ConfirmDrainOutcome::HoldFnDrain {
            projection,
            consecutive_holds,
            class,
            unanswered,
        } => Ok(DocVerdict::HoldFnDrain {
            class,
            projection,
            consecutive_holds,
            unanswered,
        }),
        kvt2_confirm::ConfirmDrainOutcome::SupersededHeld => {
            // **AUD-L5-1 (2026-06-14)**: Kvt1Reentry is now superseded-capable
            // (kvt2_confirm fetch-gate widened) — a resting KVT1 head whose DPS
            // last_chk tip was superseded by a newer submitted doc.
            // confirm_drain_doc already emitted the light TIP_SUPERSEDED
            // (Warning) audit + left the doc at KVT1 (no CAS).  In the OFFLINE
            // drain a superseded head is non-self-resolving (a strict M2-01
            // chain successor chained off it, so a mere hold would re-supersede
            // every tick), so map it to the SupersededHeld verdict and let the
            // strict-sequential loop HALT + escalate the FN to Manual (ruling B,
            // mirroring the SentReplay consumer at the dispatch_sent_via_probe
            // site).  Distinct from the online-convergence tick, which has no
            // chain-head and HOLDS the same outcome (AUD-L5-1 EDIT-D).
            Ok(DocVerdict::SupersededHeld)
        }
        kvt2_confirm::ConfirmDrainOutcome::AnswerBehindHeld { projection } => {
            Ok(DocVerdict::AnswerBehindHeld { projection })
        }
        kvt2_confirm::ConfirmDrainOutcome::ChainSeedMismatch { .. } => {
            // **AUD-L2-1b defense-in-depth**: structurally unreachable in the
            // offline drain — offline-origin docs skip stage_finalize's online-
            // origin seed guard (`offline_fiscal_no.is_none()`), so
            // confirm_drain_doc cannot surface ChainSeedMismatch on the
            // Kvt1Reentry path here.  The shared ConfirmDrainOutcome forces an
            // arm; route to a manual-recon Failed so the drain loop escalates.
            Ok(DocVerdict::Failed {
                class: FailureClass::ChainSeedMismatch,
                manual_recon: true,
            })
        }
    }
}

/// **M3b W12 Commit 3** — KVT2 cohort dispatch helper (reverses
/// MED-C5-4 deferral per plan §"Crash-recovery convergence" §19 +
/// §"Cohort widening" §14-15).
///
/// Invokes `stage_finalize::run(pool, doc_id)` for idempotent
/// `Kvt2 → Ack` advance.  Surfaces mid-tick crash recovery between
/// Envelope 1 (W12 Kvt1→Kvt2 advance, lands in Commits 4/5/5b) and
/// Envelope 2 (`stage_finalize::run` Kvt2→Ack).  M3a `AlreadyAcked`
/// contract means a doc already in `Ack` returns
/// `StageFinalizeOutcome::AlreadyAcked` (no-op success-shape;
/// concurrent finish-doc race or replay arrived after boot recovery
/// already finalized).
///
/// **Outcome routing** per plan §15:
/// - `Acked { fiscal_number, lnd }` → [`DocVerdict::Advanced`] +
///   summary `record_doc_advanced(W12ConfirmOutcome::Acked {
///   server_fiscal_no }, via_lastchk_replay=false)` +
///   `OFFLINE_DRAIN_DOC_ADVANCED` forensic audit
///   (`dispatch_via="w12_kvt2_recovery"`).
/// - `AlreadyAcked` → same Advanced+record as Acked (idempotent
///   replay; doc IS at Ack now).
/// - `StateConflict { observed }` → [`DocVerdict::Failed`] with
///   `FailureClass::StateConflict` + `manual_recon: true` (concurrent
///   writer past App reconcile mutex; system-level signal).
/// - `DocumentMissing` → [`DocVerdict::Failed`] with
///   `FailureClass::NotFound` + `manual_recon: true` (cohort race
///   with delete; should not happen in production but defensive).
/// - `Err(StageFinalizeError)` → propagate as
///   [`BootError::ReconciliationFailed`] (infrastructure failure).
///
/// **I1 preserved**: `stage_finalize::run` is pool-only and owns its
/// own `with_immediate` envelope per M3a W8 contract; this helper
/// adds no envelope around the call.  Forensic audits
/// (`OFFLINE_DRAIN_DOC_ADVANCED` / `_DOC_FAILED`) are pool-bound and
/// emitted AFTER stage_finalize commits.
async fn process_via_w12_kvt2_advance(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc: &fiscal_documents::DocumentRow,
    summary: &mut DrainSummary,
) -> Result<DocVerdict, BootError> {
    use crate::services::write_path::stage_finalize::{
        self, StageFinalizeError, StageFinalizeOutcome,
    };

    let id_hex = hex_lower(doc.document_id.as_bytes());
    let outcome = match stage_finalize::run(pool, doc.document_id).await {
        Ok(o) => o,
        // M2-04 defense (2026-06-12): a ChainSeedMismatch must NOT abort
        // the whole FN drain tick and recur every cycle (the silent
        // fail-loop — doc stays KVT2, re-selected by the KVT2 cohort
        // filter). Route it to a manual-recon-class per-doc Failed so the
        // pending-drain loop escalates the shift to
        // RequiresManualReconciliation (spec §16.7) with an operator
        // surface. After the M2-01 fix this arm is unreachable for
        // offline-origin docs (finalize skips the guard); it is
        // defense-in-depth for any future online-chain drift.
        Err(StageFinalizeError::ChainSeedMismatch {
            expected, actual, ..
        }) => {
            let class = FailureClass::ChainSeedMismatch;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "dispatch_via": "w12_kvt2_recovery",
                "manual_recon_class": true,
                "expected_seed_hex": expected.map(|h| hex_lower(&h)),
                "actual_seed_hex": actual.map(|h| hex_lower(&h)),
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            return Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            });
        }
        Err(source) => {
            return Err(BootError::ReconciliationFailed {
                fiscal_number: fiscal_number.to_string(),
                source: anyhow::Error::new(source),
            });
        }
    };

    // Acked + AlreadyAcked share the "doc reached Ack" forensic
    // shape; pre-compute the success payload once, then dispatch on
    // outcome.  doc.server_fiscal_no is `Some(..)` per stage_send 4-b
    // invariant (doc in KVT2 state implies original Sent advance
    // stamped it); empty-string fallback avoids an extra error path
    // for the structurally-impossible None case.
    match outcome {
        StageFinalizeOutcome::Acked {
            fiscal_number: ack_fn,
            lnd,
        } => {
            let server_fiscal_no = doc.server_fiscal_no.clone().unwrap_or_default();
            let payload = serde_json::json!({
                "document_id": id_hex,
                "from_state": doc.state.as_str(),
                "to_state": DocState::Ack.as_str(),
                "replay_short_circuit": false,
                "w12_status": W12ConfirmOutcome::Acked {
                    server_fiscal_no: server_fiscal_no.clone(),
                }
                .w12_status_str(),
                "dispatch_via": "w12_kvt2_recovery",
                "stage_finalize_outcome": "Acked",
                "stage_finalize_lnd": lnd,
                "stage_finalize_fiscal_number": ack_fn,
            });
            audit_log::append(
                pool,
                AUDIT_ENTITY_DOC,
                &id_hex,
                "OFFLINE_DRAIN_DOC_ADVANCED",
                Severity::Info,
                None,
                Some(&payload.to_string()),
            )
            .await
            .map_err(BootError::Database)?;
            summary.record_doc_advanced(
                &W12ConfirmOutcome::Acked { server_fiscal_no },
                /* via_lastchk_replay */ false,
            );
            Ok(DocVerdict::Advanced)
        }
        StageFinalizeOutcome::AlreadyAcked => {
            let server_fiscal_no = doc.server_fiscal_no.clone().unwrap_or_default();
            let payload = serde_json::json!({
                "document_id": id_hex,
                "from_state": doc.state.as_str(),
                "to_state": DocState::Ack.as_str(),
                "replay_short_circuit": false,
                "w12_status": W12ConfirmOutcome::Acked {
                    server_fiscal_no: server_fiscal_no.clone(),
                }
                .w12_status_str(),
                "dispatch_via": "w12_kvt2_recovery",
                "stage_finalize_outcome": "AlreadyAcked",
            });
            audit_log::append(
                pool,
                AUDIT_ENTITY_DOC,
                &id_hex,
                "OFFLINE_DRAIN_DOC_ADVANCED",
                Severity::Info,
                None,
                Some(&payload.to_string()),
            )
            .await
            .map_err(BootError::Database)?;
            summary.record_doc_advanced(
                &W12ConfirmOutcome::Acked { server_fiscal_no },
                /* via_lastchk_replay */ false,
            );
            Ok(DocVerdict::Advanced)
        }
        StageFinalizeOutcome::StateConflict { observed } => {
            let class = FailureClass::StateConflict;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "observed_state": observed.as_str(),
                "dispatch_via": "w12_kvt2_recovery",
                "manual_recon_class": true,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
        StageFinalizeOutcome::DocumentMissing => {
            let class = FailureClass::NotFound;
            let class_str = failure_class_for(class);
            summary.record_doc_failure(doc.document_id, class_str.to_string());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": class_str,
                "dispatch_via": "w12_kvt2_recovery",
                "manual_recon_class": true,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(DocVerdict::Failed {
                class,
                manual_recon: true,
            })
        }
    }
}

/// Wire-form string for the four `TransitionOutcome` variants.
/// `as_str()` doesn't exist on `TransitionOutcome` (it's distinct
/// from the str_enum-derived `DocState`); local helper used inside
/// the closure to avoid Debug-format leak in audit-relevant errors.
fn outcome_as_str(outcome: TransitionOutcome) -> &'static str {
    match outcome {
        TransitionOutcome::Applied => "Applied",
        TransitionOutcome::Forbidden => "Forbidden",
        TransitionOutcome::Conflict => "Conflict",
        TransitionOutcome::NotFound => "NotFound",
    }
}

/// **REC-1 Phase 2a.1 Commit 6.1.2 (2026-05-24)** — Tier 1 prolonged-
/// hold audit emit (Severity::Warning).  No state mutation; pure
/// forensic signal that an FN doc reached >= 10 consecutive holds.
///
/// Operator dashboards can query rate
/// `KVT2_CONFIRM_PROLONGED_HOLD` events / hour / FN to detect
/// degrading-but-not-yet-stopped FN trends BEFORE Tier 2 fires.
/// Counter accumulated по Hold/Advance lifecycle persisted в
/// `fiscal_documents.consecutive_holds` (DDL 018, atomic increment
/// inside Envelope 1c-hold).
///
/// Pool-only single audit row (no envelope; no state).  Idempotent
/// per-tick — drain orchestrator only invokes on HoldFnDrain break
/// AND counter >= 10; next-tick re-evaluation re-fires if counter
/// still >= 10 (intended — operator sees prolonged-hold signal each
/// tick that doc stays held).
async fn trigger_tier_1_prolonged_hold(
    pool: &SqlitePool,
    doc_id: DocumentId,
    projection: HoldFnDrainProjection,
    consecutive_holds: i64,
) -> Result<(), BootError> {
    let id_hex = hex_lower(doc_id.as_bytes());
    let projection_str = match projection {
        HoldFnDrainProjection::HeldAtSent => "HeldAtSent",
        HoldFnDrainProjection::HeldAtKvt1 => "HeldAtKvt1",
        HoldFnDrainProjection::ErRedriveQueued => "ErRedriveQueued",
    };
    let payload = serde_json::json!({
        "document_id": id_hex,
        "projection": projection_str,
        "consecutive_holds": consecutive_holds,
        "tier": 1,
        "tier_threshold": 10,
    });
    audit_log::append(
        pool,
        AUDIT_ENTITY_DOC,
        &id_hex,
        "KVT2_CONFIRM_PROLONGED_HOLD",
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await
    .map_err(BootError::Database)?;
    Ok(())
}

/// **REC-1 Phase 2a.1 Commit 6.1.2 (2026-05-24)** — Tier 2 STOP_MODE
/// escalation.  When an FN doc accumulates >= 50 consecutive holds,
/// flip `node_state.mode` → `STOP_MODE` + emit Critical audit in ONE
/// `with_immediate` envelope.
///
/// **Effect**: new чек ingress на цю FN rejected at adapter layer
/// (existing STOP_MODE contract).  Existing held docs remain в Sent/Kvt1
/// з накопиченим counter, але вони **НЕ** auto-drained post-recovery:
/// `return_online_probe` explicitly SKIPS a STOP_MODE node
/// (`SkipReason::NodeNotOfflineOrTransition` — the probe only auto-flips
/// an `Offline` node to `GoingOnline`, never STOP_MODE/Blocked/etc.).
/// So nothing re-arms the W9 drain on its own.  Per operator memory
/// `feedback_manual_recon_catastrophe`: STOP_MODE is an intermediate tier
/// (NOT эскалація в Manual) that REQUIRES operator intervention — the
/// operator must drive the node back to return-online within the 36h
/// offline-cap window (до cert.NotAfter-2160min); only then does the W8
/// probe / W9 drain machinery resume and the held docs drain.
///
/// **Atomicity (I4)**: bundled з audit row.  If CAS fails (missing FN
/// row — structural breach), tx rolls back → no half-state.
///
/// Idempotent re-entry safe — repeated invocations re-CAS to STOP_MODE
/// (no-op if already там) + emit additional Critical audit (signals
/// continued degradation; operator dashboards aggregate per-hour).
async fn trigger_tier_2_stop_mode(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    consecutive_holds: i64,
) -> Result<(), BootError> {
    let id_hex = hex_lower(doc_id.as_bytes());
    let payload = serde_json::json!({
        "document_id": id_hex,
        "fiscal_number": fiscal_number,
        "consecutive_holds": consecutive_holds,
        "tier": 2,
        "tier_threshold": 50,
        "node_mode_target": "STOP_MODE",
    });
    let payload_owned = payload.to_string();
    let id_hex_owned = id_hex.clone();
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (a) CAS node_state.mode → STOP_MODE (idempotent UPDATE).
            let updated = node_state::set_mode_stop_mode_tx(tx, &fn_owned).await?;
            if !updated {
                return Err(anyhow::anyhow!(
                    "backlog_drain({fn_owned}): Tier-2 STOP_MODE CAS produced \
                     rows_affected=0 for doc {doc_hex} — missing node_state \
                     row (structural breach)",
                    fn_owned = fn_owned,
                    doc_hex = id_hex_owned,
                ));
            }
            // (b) Critical audit row.
            audit_log::append_tx(
                tx,
                AUDIT_ENTITY_DOC,
                &id_hex_owned,
                "OFFLINE_DRAIN_FN_STOP_MODE",
                Severity::Critical,
                None,
                Some(&payload_owned),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|err| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source: err,
    })?;
    Ok(())
}

/// Outcome of [`escalate_fn_to_manual_recon`] (sweep SW-3).  The escalation must
/// NOT silently no-op: callers MUST distinguish a real shift→RMR escalation from
/// a non-escalatable shift, else a drain that "halts" on an un-CAS'd shift
/// busy-loops (shift never RMR → AUD-K8-1 guard never fires → re-drain).
#[must_use]
pub(crate) enum EscalationOutcome {
    /// The shift was CAS'd to RequiresManualReconciliation (or was already RMR —
    /// the idempotent no-op).  A durable operator surface now exists.
    Escalated,
    /// No RMR-escalatable shift: NULL current_shift_id OR a non-whitelisted
    /// from-state (e.g. a stale pointer dangling on a Closed shift).  NO CAS
    /// happened; only the no-shift audit was emitted.  The caller decides
    /// fatality — the drain treats it as a structural drift (fail-loud); boot /
    /// convergence treat it as a legitimate operator surface (proceed).
    NoEscalatableShift,
}

/// Shared FN → Manual-reconciliation escalation seam (AUD-L2-1b; generalised
/// from the W9b C4 drain seam — spec amendment 2026-05-21 +
/// `LEGAL_INVARIANTS.md` §INV-19 + spec §6.3).
///
/// In ONE `with_immediate` envelope:
///   1. CAS `shifts.state → RequiresManualReconciliation` via
///      `apply_shift_transition` (whitelisted edges 6 / 14 for pending-drain
///      shifts, edge 15 for plain `Opened`).
///   2. mirror `node_state.shift_state` — RS-3 C1: `apply_shift_transition`
///      owns the shift CAS + projection mirror atomically (m3b §5 invariant).
///   3. Emit a Critical `event_name` audit with the forensic payload.
///
/// Callers: the offline drain (`escalate_drain_to_manual` wrapper, event
/// `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL`), the online-convergence tick
/// (`CONVERGE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL`), and boot-KVT2
/// (`BOOT_KVT2_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL`).
///
/// **Idempotent**: if `ns.shift_state` is ALREADY
/// `RequiresManualReconciliation`, returns `Ok(())` with NO re-CAS and NO
/// re-audit — a re-ticking convergence / re-boot MUST NOT flood the durable
/// ledger.  The no-op is NARROW (`from == RMR` only); any OTHER non-`Applied`
/// CAS outcome still surfaces as `BootError::Internal` (the structural-drift
/// detector is preserved).
///
/// `current_shift_id` is read from `ns`; `None` (structural drift — shift_state
/// set without a current_shift_id) → `BootError::Internal`.  The boot-KVT2
/// NULL-shift edge (a stray KVT2 on a Closed shift) is handled by the caller
/// (a distinct no-shift audit) BEFORE calling this helper.
///
/// **Detached shifts** (design "a new shift during a long outage", slice 3 — operator's
/// decision 3: across a shift boundary the register stops as a whole until support): when
/// this returns, no detached shift of the register (a `CLOSING_LOCAL_PENDING_DRAIN` row that
/// is not `ns.current_shift_id`) is left in `CLOSING_LOCAL_PENDING_DRAIN` — whichever shift
/// the failed document belongs to. Each is moved to `REQUIRES_MANUAL_RECONCILIATION` (edge 14,
/// `apply_detached_shift_transition`, the row only) with the same Critical `event_name` row
/// the current shift gets (entity = that shift), oldest first:
///   * in the SAME transaction as the current shift's move, after it;
///   * when the current shift needs no move (already in manual reconciliation) or cannot be
///     moved (the no-shift answer), in one transaction of their own — the outcome for the
///     caller stays what it is without them.
///
/// They are read from the pool before any transaction ([`pending_detached_shifts`]) and
/// re-checked inside it by the CAS of each move (a row no longer
/// `CLOSING_LOCAL_PENDING_DRAIN` is not moved and gets no row). A register with no detached
/// shift: exactly the writes and transactions of before (one read more).
#[allow(clippy::too_many_arguments)] // 8 args — forensic escalation seam (doc/class/position) + the escalate/no-shift event pair
pub(crate) async fn escalate_fn_to_manual_recon(
    pool: &SqlitePool,
    fiscal_number: &str,
    ns: &crate::db::repositories::node_state::NodeStateRow,
    failed_doc_id: DocumentId,
    failure_class: &str,
    halt_position: usize,
    event_name: &'static str,
    no_shift_event: &'static str,
) -> Result<EscalationOutcome, BootError> {
    let from_state = ns.shift_state;
    let detached = pending_detached_shifts(pool, fiscal_number).await?;
    // Idempotent no-op: already escalated (re-ticking convergence / re-boot).
    if from_state == ShiftState::RequiresManualReconciliation {
        if !detached.is_empty() {
            escalate_detached_shifts_alone(
                pool,
                fiscal_number,
                detached,
                failed_doc_id,
                failure_class,
                halt_position,
                event_name,
            )
            .await?;
        }
        return Ok(EscalationOutcome::Escalated);
    }
    // Non-escalatable shift → operator surface WITHOUT a CAS (NEVER a Forbidden
    // CAS that would crash the caller).  Two cases collapse here:
    //   - NULL current_shift_id (freshly-bootstrapped FN / cleared projection); OR
    //   - a from-state with NO whitelisted RMR edge — notably a STALE
    //     current_shift_id left dangling on a Closed/Created/Error shift after a
    //     terminal close (`terminal_close_pins_current_shift_id_behavior`).  A
    //     Closed→RMR CAS is Forbidden, which would otherwise become a
    //     BootError::Internal and ABORT the boot doc-loop (W9.4 violation).
    // Emit a distinct Critical no-shift audit keyed on the doc; doc stays put.
    let escalatable = ns.current_shift_id.is_some()
        && shifts::allowed_transition(from_state, ShiftState::RequiresManualReconciliation);
    if !escalatable {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "document_id": hex_lower(failed_doc_id.as_bytes()),
            "failure_class": failure_class,
            "current_shift_state": from_state.as_str(),
            "current_shift_id": ns.current_shift_id.map(|s| hex_lower(s.as_bytes())),
            "rationale": "no RMR-escalatable shift (NULL or non-whitelisted \
                          from-state, e.g. a stale pointer on a closed shift); \
                          doc left in place, operator must reconcile",
        });
        audit_log::append(
            pool,
            AUDIT_ENTITY_DOC,
            &hex_lower(failed_doc_id.as_bytes()),
            no_shift_event,
            Severity::Critical,
            None,
            Some(&payload.to_string()),
        )
        .await
        .map_err(BootError::Database)?;
        if !detached.is_empty() {
            escalate_detached_shifts_alone(
                pool,
                fiscal_number,
                detached,
                failed_doc_id,
                failure_class,
                halt_position,
                event_name,
            )
            .await?;
        }
        return Ok(EscalationOutcome::NoEscalatableShift);
    }
    let shift_id: ShiftId = ns
        .current_shift_id
        .expect("escalatable implies current_shift_id is Some");
    let to_state = ShiftState::RequiresManualReconciliation;

    let fiscal_number_owned = fiscal_number.to_string();
    let failure_class_owned = failure_class.to_string();
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move {
            // RS-3 C1: shift CAS + node_state projection mirror via the
            // single transition-service.
            let outcome = shift_transition::apply_shift_transition(
                tx,
                &fiscal_number_owned,
                shift_id,
                from_state,
                to_state,
            )
            .await?;
            if let shifts::TransitionOutcome::Applied = outcome {
                let payload = serde_json::json!({
                    "fiscal_number": fiscal_number_owned,
                    "shift_id": hex_lower(shift_id.as_bytes()),
                    "document_id": hex_lower(failed_doc_id.as_bytes()),
                    "failure_class": failure_class_owned,
                    "current_shift_state": from_state.as_str(),
                    "halt_position": halt_position,
                });
                audit_log::append_tx(
                    tx,
                    "shift",
                    &hex_lower(shift_id.as_bytes()),
                    event_name,
                    Severity::Critical,
                    None,
                    Some(&payload.to_string()),
                )
                .await?;
                // The register's detached shifts move with it, in this transaction.
                escalate_detached_shifts_tx(
                    tx,
                    &fiscal_number_owned,
                    &detached,
                    failed_doc_id,
                    &failure_class_owned,
                    halt_position,
                    event_name,
                )
                .await?;
            }
            Ok::<shifts::TransitionOutcome, anyhow::Error>(outcome)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })?;

    if !matches!(outcome, shifts::TransitionOutcome::Applied) {
        return Err(BootError::Internal(format!(
            "escalate_fn_to_manual_recon({fiscal_number}): shift {shift_hex} CAS \
             {from:?}→RequiresManualReconciliation produced {outcome:?} (App \
             reconcile mutex should prevent races)",
            shift_hex = hex_lower(shift_id.as_bytes()),
            from = from_state,
        )));
    }
    Ok(EscalationOutcome::Escalated)
}

/// The register's detached shifts still `CLOSING_LOCAL_PENDING_DRAIN` (oldest first) — the ones a
/// stop must move ([`escalate_fn_to_manual_recon`]). A pool read, before any transaction.
async fn pending_detached_shifts(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<Vec<ShiftId>, BootError> {
    Ok(shifts::detached_for_fn(pool, fiscal_number)
        .await
        .map_err(BootError::Database)?
        .into_iter()
        .filter(|row| row.state == ShiftState::ClosingLocalPendingDrain)
        .map(|row| row.shift_id)
        .collect())
}

/// Whether a detached shift of the register is in `REQUIRES_MANUAL_RECONCILIATION` — the drain
/// then does nothing for the register (the AUD-K8-1 guard, for every not-closed shift). A pool
/// read.
async fn detached_in_manual_reconciliation(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<bool, BootError> {
    Ok(shifts::detached_for_fn(pool, fiscal_number)
        .await
        .map_err(BootError::Database)?
        .iter()
        .any(|row| row.state == ShiftState::RequiresManualReconciliation))
}

/// Whether the register's live session is finished although its current shift is in manual
/// reconciliation (`delivery_resume::session_to_finish_beside_the_shift`, the one definition). A
/// pool read.
async fn finished_beside_the_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<bool, BootError> {
    let mut conn = pool.acquire().await.map_err(BootError::Database)?;
    Ok(
        delivery_resume::session_to_finish_beside_the_shift(&mut conn, fiscal_number)
            .await
            .map_err(BootError::Database)?
            .is_some(),
    )
}

/// Edge 14 for each of `detached` (oldest first) inside the caller's envelope, each applied move
/// with its own Critical `event_name` row (entity = that shift; the current shift's payload, its
/// own state, `detached: true`). A row the CAS finds no longer `CLOSING_LOCAL_PENDING_DRAIN` is
/// left as it is, with no row. Pure SQL (invariant #1).
async fn escalate_detached_shifts_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    detached: &[ShiftId],
    failed_doc_id: DocumentId,
    failure_class: &str,
    halt_position: usize,
    event_name: &'static str,
) -> anyhow::Result<()> {
    for &shift_id in detached {
        let outcome = shift_transition::apply_detached_shift_transition(
            tx,
            fiscal_number,
            shift_id,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::RequiresManualReconciliation,
        )
        .await?;
        if let shifts::TransitionOutcome::Applied = outcome {
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "shift_id": hex_lower(shift_id.as_bytes()),
                "document_id": hex_lower(failed_doc_id.as_bytes()),
                "failure_class": failure_class,
                "current_shift_state": ShiftState::ClosingLocalPendingDrain.as_str(),
                "halt_position": halt_position,
                "detached": true,
            });
            audit_log::append_tx(
                tx,
                "shift",
                &hex_lower(shift_id.as_bytes()),
                event_name,
                Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
        }
    }
    Ok(())
}

/// [`escalate_detached_shifts_tx`] in one transaction of its own — for the escalation's early
/// returns, where the current shift needs no move or cannot be moved.
async fn escalate_detached_shifts_alone(
    pool: &SqlitePool,
    fiscal_number: &str,
    detached: Vec<ShiftId>,
    failed_doc_id: DocumentId,
    failure_class: &str,
    halt_position: usize,
    event_name: &'static str,
) -> Result<(), BootError> {
    let fiscal_number_owned = fiscal_number.to_string();
    let failure_class_owned = failure_class.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            escalate_detached_shifts_tx(
                tx,
                &fiscal_number_owned,
                &detached,
                failed_doc_id,
                &failure_class_owned,
                halt_position,
                event_name,
            )
            .await
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })
}

/// A pending-drain shift whose ANCHOR lifecycle document is dead, escalated to
/// `RequiresManualReconciliation` (STOP-O3-1 fix (b); edges 6 / 14, spec §16.7 family 1).
///
/// A shift resting in `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain` leaves that state
/// only when its anchor drains (offline `SHIFT_OPEN` for OLPD; offline `SHIFT_CLOSE` /
/// `Z_REPORT` for CLPD — edge 5 / 13). If every such document of the shift is `ABORTED` /
/// `REJECTED` / `CANCELLED` or ruled out by a person — none in flight, none locally issued — the
/// exit can never fire. This is the predicate the ledger oracle reports as
/// `OrphanedPendingDrainShift` (`db/invariant_scan.rs`),
/// and the ONE implementation of acting on it:
///
/// * boot sweep SW-2 (`boot_phase.rs`) — the backstop for a crash before the escalation;
/// * operator completion (`admin::resolve_operator_pending`, bd PRRO_GATE-wcq) — a
///   `NotAcceptedOffline` ruling cancels every later offline document of the session, and
///   that cohort can contain the shift's own Z or SHIFT_OPEN.
///
/// Besides the current shift, every DETACHED shift (design "a new shift during a long outage",
/// slice 3: a `CLOSING_LOCAL_PENDING_DRAIN` row that is not the current one) whose closing
/// document (`SHIFT_CLOSE` / `Z_REPORT`) is dead is an orphan the same way: the register is
/// escalated as a whole ([`escalate_fn_to_manual_recon`] then moves every not-closed shift),
/// the first such shift's latest dead closing document being the forensic anchor.
///
/// `Ok(None)` when neither the current shift nor a detached one is orphaned: the current shift
/// is not pending-drain, has a live anchor, or `ns` carries no `current_shift_id` (the
/// `ShiftStateMirrorDrift` class, the scan's to report). Idempotent through
/// [`escalate_fn_to_manual_recon`].
pub(crate) async fn escalate_orphaned_pending_drain_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    ns: &crate::db::repositories::node_state::NodeStateRow,
    failure_class: &str,
    event_name: &'static str,
    no_shift_event: &'static str,
) -> Result<Option<EscalationOutcome>, BootError> {
    let anchor_doc_id = match orphaned_current_shift_anchor(pool, fiscal_number, ns).await? {
        Some(anchor) => anchor,
        None => match orphaned_detached_shift_anchor(pool, fiscal_number).await? {
            Some(anchor) => anchor,
            None => return Ok(None),
        },
    };
    escalate_fn_to_manual_recon(
        pool,
        fiscal_number,
        ns,
        anchor_doc_id,
        failure_class,
        0,
        event_name,
        no_shift_event,
    )
    .await
    .map(Some)
}

/// The first detached `CLOSING_LOCAL_PENDING_DRAIN` shift (oldest first) whose every closing
/// document is dead: `Some(its latest dead closing document, or the zero id)`; `None` when
/// there is no such shift. Pool reads.
async fn orphaned_detached_shift_anchor(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<Option<DocumentId>, BootError> {
    for shift_id in pending_detached_shifts(pool, fiscal_number).await? {
        if let Some(anchor) =
            dead_anchor_of(pool, fiscal_number, shift_id, "('SHIFT_CLOSE','Z_REPORT')").await?
        {
            return Ok(Some(anchor));
        }
    }
    Ok(None)
}

/// The current shift's orphan check (STOP-O3-1 fix (b)): `Some(anchor)` when it is pending-drain
/// and every anchor document of it is dead; `None` otherwise.
async fn orphaned_current_shift_anchor(
    pool: &SqlitePool,
    fiscal_number: &str,
    ns: &crate::db::repositories::node_state::NodeStateRow,
) -> Result<Option<DocumentId>, BootError> {
    let anchor_types: &str = match ns.shift_state {
        ShiftState::OpenedLocalPendingDrain => "('SHIFT_OPEN')",
        ShiftState::ClosingLocalPendingDrain => "('SHIFT_CLOSE','Z_REPORT')",
        _ => return Ok(None),
    };
    let Some(shift_id) = ns.current_shift_id else {
        return Ok(None);
    };
    dead_anchor_of(pool, fiscal_number, shift_id, anchor_types).await
}

/// `None` when `shift_id` has a live document of `anchor_types`
/// ([`fiscal_documents::LIVE_SHIFT_DOCUMENT_SQL`]; bd `PRRO_GATE-4j3w`: an online Z ruled "not
/// accepted" earlier in the shift passed for its live closing document, and the drain closed the
/// shift with no Z at the tax service). Otherwise `Some(the latest dead one, or the zero id when
/// there is none)`.
async fn dead_anchor_of(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: ShiftId,
    anchor_types: &str,
) -> Result<Option<DocumentId>, BootError> {
    let live_anchor_count: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? \
           AND doc_type IN {anchor_types} AND {}",
        fiscal_documents::LIVE_SHIFT_DOCUMENT_SQL
    ))
    .bind(fiscal_number)
    .bind(crate::db::types::DbShiftId(shift_id))
    .fetch_one(pool)
    .await
    .map_err(BootError::Database)?;
    if live_anchor_count != 0 {
        return Ok(None);
    }
    // Forensic anchor: the latest dead lifecycle doc, if any.
    let dead_anchor: Option<Vec<u8>> = sqlx::query_scalar(&format!(
        // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and this query is
        // scoped to a single shift of one `fiscal_number`, so `lnd` is unique here.
        "SELECT document_id FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? \
           AND doc_type IN {anchor_types} \
         ORDER BY lnd DESC LIMIT 1"
    ))
    .bind(fiscal_number)
    .bind(crate::db::types::DbShiftId(shift_id))
    .fetch_optional(pool)
    .await
    .map_err(BootError::Database)?;
    Ok(Some(
        dead_anchor
            .and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
            .map(DocumentId::from_bytes)
            .unwrap_or(DocumentId::from_bytes([0u8; 16])),
    ))
}

/// The Critical row the drain's stop writes per shift it moves to manual reconciliation
/// (entity `shift`; payload `current_shift_state` — the shift's state BEFORE the stop). Read
/// back by `reconciliation::delivery_resume` as the stop's evidence.
pub(crate) const DRAIN_STOP_EVENT: &str = "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL";

/// W9b C4 drain manual-escalation wrapper — preserves the
/// `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL` event.  Caller (drain loop) returns
/// the current summary IMMEDIATELY after (subsequent backlog docs are NOT
/// processed this tick).  See [`escalate_fn_to_manual_recon`].
async fn escalate_drain_to_manual(
    pool: &SqlitePool,
    fiscal_number: &str,
    ns: &crate::db::repositories::node_state::NodeStateRow,
    failed_doc_id: DocumentId,
    failure_class: &str,
    halt_position: usize,
) -> Result<(), BootError> {
    match escalate_fn_to_manual_recon(
        pool,
        fiscal_number,
        ns,
        failed_doc_id,
        failure_class,
        halt_position,
        DRAIN_STOP_EVENT,
        "OFFLINE_DRAIN_HALTED_NO_ESCALATABLE_SHIFT",
    )
    .await?
    {
        EscalationOutcome::Escalated => Ok(()),
        // **sweep SW-3**: the drain only escalates ACTIVE (Opened / pending-drain)
        // shifts, so a non-escalatable shift in the escalate path is a structural
        // drift (e.g. a SEAM-D-1 mirror desync) — FAIL LOUD, never silent-halt.
        // Silent-Ok would busy-loop: the drain "halts" but the shift never reached
        // RMR → the AUD-K8-1 entry guard never fires next tick → re-drain →
        // re-SupersededHeld forever.
        EscalationOutcome::NoEscalatableShift => Err(BootError::Internal(format!(
            "escalate_drain_to_manual({fiscal_number}): drain escalation found NO \
             RMR-escalatable shift (shift_state={state}) — structural drift; the \
             drain only runs on active Opened/pending-drain shifts",
            state = ns.shift_state.as_str(),
        ))),
    }
}

// RS-3 C1: the `node_state.shift_state` mirror (m3b §5 load-bearing
// invariant) moved into `services::shift::transition::apply_shift_transition`
// — the single transition-service now owns the shift CAS + projection
// mirror pairing for both this drain path and boot reconciliation.

/// B10 (W10b) — ensure the offline-session DocType=10 (OFFLINE_SESSION_END) is
/// minted, sent LAST, and ACK'd before the session closes (dossier §10).
///
/// Called from `drain` ONLY when all CONTENT docs reached Ack (Eligible).  The
/// END is a finalize PRECONDITION, not a cohort member — it is NOT counted in
/// `DrainSummary` (which stays content-only so `advanced_to_ack ==
/// backlog_size_before` holds).  On END-ACK the summary is untouched → the
/// downstream `finalize_drain` stays Eligible → closes.  On END-hold this
/// records a per-doc failure → eligibility flips to `PerDocFailuresPresent` →
/// `finalize_drain` emits PARTIAL, session stays Draining, next tick re-enters
/// (the existence-adopt below skips re-mint).
///
/// Three envelope-bounded steps + an idempotent adopt:
///   - **ADOPT** — `session_end::of_session`; ACK → done; a standing END →
///     route by state (skip mint; sign/OLA/send as needed); absent → mint
///     (STEP A); refused or never signed → a new one is minted when it is due
///     ([`the_drain_may_make_the_next_end`]) or a person orders it (`end_by`),
///     else nothing is done ([`EndStep::RefusedNotDue`]).
///   - **STEP A** — direct `insert_prepared_tx` (NOT `stage_acquire`, which
///     rejects under `GoingOnline`): `fs_mode='OFFLINE'`, `doc_type=END`,
///     bound to the register's current shift (to none, when the session's BEGIN
///     was issued on a register that has none), `lnd=next` (highest
///     ⇒ drains last).  D2: no `server_fiscal_no`, no online seed.
///   - **STEP B** — `stage_sign::run` (the boundary-END forced offline-code
///     path stamps the pool code + `<MAC ID>` even under GoingOnline/Draining).
///   - **OLA + seed advance** — direct `SIGNED → OFFLINE_LOCAL_ACK` CAS + M2-01
///     seed advance (bypasses `stage_offline_ack`'s node-mode gate, which
///     refuses under GoingOnline).  Closes the offline chain.
///   - **STEP C** — `stage_send::run` + `confirm_drain_doc(SentFresh)` → Ack,
///     sent AFTER the last content doc (highest lnd ⇒ wire-last).
#[allow(clippy::too_many_arguments)]
async fn ensure_and_drain_session_end(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    // The draining offline session this END closes; which document is its END is
    // `session_end`'s answer.
    session_id: OfflineSessionId,
    ns: &node_state::NodeStateRow,
    summary: &mut DrainSummary,
    clock: &dyn Clock,
    end_by: EndBy,
) -> Result<EndStep, BootError> {
    // The END is bound to the register's CURRENT shift — the newest one — never to a detached
    // shift of the same session (design "a new shift during a long outage", slice 3; pinned by
    // `tests/shift_detached_drain.rs`); to no shift, when the register has none (below).
    let shift_id = match ns.current_shift_id {
        Some(s) => Some(s),
        // No shift at all, and the session's BEGIN is live: it was issued between shifts, for a
        // shift opening that was then refused (or the process died between the two) — on a new
        // register, or after an online opening the tax service refused. The tax service knows
        // the session by that BEGIN, so it is owed the END: bound to no shift, as the BEGIN is.
        // It takes both with no shift open and nothing between them (E51,
        // `docs/dps_protocol/LIVE_SERVER_BEHAVIOUR.md`).
        None if ns.shift_state == ShiftState::Closed
            && session_begin_is_live(pool, fiscal_number, session_id).await? =>
        {
            None
        }
        // Any other session without a shift gets no END: with no live BEGIN the tax service
        // never learned of it, and a projection that names an active shift but not which one is
        // no state the write path leaves.
        None => return Ok(EndStep::Driven),
    };

    // ── ADOPT: is there already an END for this offline session? ──
    let existing = session_end_of(pool, fiscal_number, session_id).await?;
    let (request_id_typed, attempt) = match existing {
        // Already fully issued (ACK) → nothing to do; finalize proceeds.
        Some(end) if end.state == DocState::Ack => return Ok(EndStep::Driven),
        // A standing END (crash mid-flow) is re-driven from its current row via the shared
        // send/confirm tail below.
        Some(end) if !end.dead => (end.request_id, end.attempt),
        // Refused or never signed, and the next one is not the drain's to make now: nothing is
        // minted, sent or written.
        Some(end)
            if end_by == EndBy::Drain
                && !the_drain_may_make_the_next_end(
                    pool,
                    deps,
                    fiscal_number,
                    session_id,
                    &end,
                )
                .await? =>
        {
            return Ok(EndStep::RefusedNotDue);
        }
        // None yet, or a new one after a refused one (STEP A).
        dead => (
            mint_session_end_prepared_at(
                pool,
                fiscal_number,
                session_id,
                shift_id,
                clock.now_utc(),
            )
            .await?,
            dead.map_or(1, |end| end.attempt + 1),
        ),
    };

    // STEP B: drive PREPARED → SIGNED (online-shaped, bare `<MAC>`), unless
    // already SIGNED-or-past.  No OLA / no seed advance here — the END is an
    // ONLINE issuance whose seed advances at STEP C's `Sending → Sent` CAS.
    // Not signed: this END is over (ABORTED), there is nothing to send; the
    // session stays Draining and the next END is `session_end`'s to allow.
    if let Some(unsigned) = drive_session_end_to_sign(
        pool,
        deps,
        fiscal_number,
        session_id,
        &request_id_typed,
        attempt,
    )
    .await?
    {
        summary.record_doc_failure(unsigned, "offline_session_end_not_signed".to_string());
        return Ok(EndStep::Driven);
    }

    // STEP C: send LAST + confirm → Ack.  On non-Ack → record a per-doc
    // failure so finalize emits PARTIAL (session stays Draining; retry).
    let acked = drain_session_end_doc(
        pool,
        deps,
        fiscal_number,
        session_id,
        &request_id_typed,
        attempt,
    )
    .await?;
    if !acked {
        // LOW-3 (review): attribute the failure to the REAL END document_id (not
        // a throwaway) for forensic traceability.  Fall back to a fresh id only
        // if the row is somehow absent (should not happen — STEP A minted it).
        let end_doc_id: Option<DocumentId> = sqlx::query_scalar::<_, DbDocumentId>(
            "SELECT document_id FROM fiscal_documents WHERE request_id = ?",
        )
        .bind(request_id_typed.as_bytes().as_slice())
        .fetch_optional(pool)
        .await
        .map_err(BootError::Database)?
        .map(|w| w.0);
        // `DocumentId::default()` == `DocumentId::new()` (a fresh random UUIDv7 —
        // see `id_newtype!`), so the default fallback is a distinct throwaway id,
        // only reached if the END row is somehow absent (STEP A rules it out).
        summary.record_doc_failure(
            end_doc_id.unwrap_or_default(),
            "offline_session_end_hold".to_string(),
        );
    }
    Ok(EndStep::Driven)
}

/// May the drain make the END after the dead `end` by itself now: [`session_end::due`]'s answer, and
/// where that is "if the key signs", the key's own, with the key the END would be signed with. While
/// the key does not sign, no number is spent and no row is written.
async fn the_drain_may_make_the_next_end(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    end: &SessionEnd,
) -> Result<bool, BootError> {
    use crate::services::write_path::stage_sign;

    let due = session_end::due(pool, fiscal_number, session_id, end)
        .await
        .map_err(|source| BootError::ReconciliationFailed {
            fiscal_number: fiscal_number.to_string(),
            source,
        })?;
    Ok(match due {
        session_end::Due::Now => true,
        session_end::Due::IfTheKeySigns => stage_sign::key_signs(deps.signing_ctx).await,
        session_end::Due::NotYet => false,
    })
}

/// Who orders this drain, for the END made after a dead one (`session_end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndBy {
    /// The drain itself: when it is due.
    Drain,
    /// A person: now, however many were made.
    Person,
}

/// What [`ensure_and_drain_session_end`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndStep {
    /// The END was driven as far as it went (a failure is in the summary), or none is owed.
    Driven,
    /// The last END was refused, or never signed, and the next one is not due (the key still does not
    /// sign): nothing was done.
    RefusedNotDue,
}

/// [`session_end::of_session`] on a pool connection.
async fn session_end_of(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
) -> Result<Option<SessionEnd>, BootError> {
    let mut conn = pool.acquire().await.map_err(BootError::Database)?;
    session_end::of_session(&mut conn, fiscal_number, session_id)
        .await
        .map_err(BootError::Database)
}

/// Whether offline session `session_id` has a live BEGIN — found the way the write path finds a
/// session's BEGIN ([`crate::services::write_path::inline::session_begin_state_tx`]); live = not
/// `ABORTED` / `REJECTED` / `CANCELLED` / `REQUIRES_MANUAL_RECONCILIATION` — the last is here
/// only a BEGIN a person RULED OUT (the caller's `session_drain_completable` passes no other):
/// the tax service never learned of the session. Only a session with a live one owes an END
/// (bd PRRO_GATE-y84).
async fn session_begin_is_live(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
) -> Result<bool, BootError> {
    // INV-1 static-scan: INLINE closure, capture hoisted before the call.
    let fiscal_number_owned = fiscal_number.to_string();
    let state = with_immediate(pool, move |tx| {
        Box::pin(async move {
            crate::services::write_path::inline::session_begin_state_tx(
                tx,
                &fiscal_number_owned,
                session_id,
            )
            .await
            .map_err(anyhow::Error::from)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })?;
    Ok(state.is_some_and(|s| {
        !matches!(
            s,
            DocState::Aborted
                | DocState::Rejected
                | DocState::Cancelled
                | DocState::RequiresManualReconciliation
        )
    }))
}

/// STEP A — mint the END `PREPARED` row directly (bypassing `stage_acquire`,
/// which rejects under GoingOnline).  Returns the attempt's `RequestId` (`session_end::claim_tx`).
/// The END's `business_ts` is the wall clock here (the unit tests' entry); the drain mints
/// through [`mint_session_end_prepared_at`] with its clock's now.
#[cfg(test)]
async fn mint_session_end_prepared(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    shift_id: ShiftId,
) -> Result<crate::db::models::ids::RequestId, BootError> {
    mint_session_end_prepared_at(
        pool,
        fiscal_number,
        session_id,
        Some(shift_id),
        chrono::Utc::now(),
    )
    .await
}

/// STEP A with the END's `business_ts` = `now` (RFC 3339) — the drain's clock's now, the clock
/// its session's `closed_at` is stamped from too.
async fn mint_session_end_prepared_at(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    shift_id: Option<ShiftId>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<crate::db::models::ids::RequestId, BootError> {
    use crate::db::models::enums::DocType;
    use crate::db::repositories::fiscal_documents::NewDocument;

    let payload_json = "{}".to_string();
    let payload_sha256: [u8; 32] =
        <sha2::Sha256 as sha2::Digest>::digest(payload_json.as_bytes()).into();
    let business_ts = now.to_rfc3339();
    let fiscal_number_owned = fiscal_number.to_string();

    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // Idempotent: a standing END (crash re-drive) is the one to go on with.
            let (request_id, idempotency_key) =
                match session_end::claim_tx(tx, &fiscal_number_owned, session_id).await? {
                    session_end::Attempt::Stands(request_id) => return Ok(request_id),
                    session_end::Attempt::New {
                        request_id,
                        idempotency_key,
                    } => (request_id, idempotency_key),
                };
            // Synthetic inbox row (status=PROCESSING) so stage_finalize's
            // `mark_done_tx` (WHERE status='PROCESSING') finds it — the END
            // bypasses the normal NEW→PROCESSING lease (stage_acquire rejects
            // under GoingOnline).
            sqlx::query(
                "INSERT INTO ingress_inbox \
                 (request_id, fiscal_number, protocol, operation_type, idempotency_key, \
                  status, payload_json, payload_sha256_canonical) \
                 VALUES (?, ?, 'INTERNAL', ?, ?, 'PROCESSING', ?, ?)",
            )
            .bind(request_id.as_bytes().as_slice())
            .bind(&fiscal_number_owned)
            .bind(DocType::OfflineSessionEnd.as_str())
            .bind(&idempotency_key)
            .bind(&payload_json)
            .bind(&payload_sha256[..])
            .execute(&mut **tx)
            .await?;
            // CS-3 S7-2 — fail-closed FN fence: refuse minting the END (lnd advance +
            // PREPARED insert = doc N+1) while a delivery reservation is in-flight
            // (INACTIVE today). This direct mint bypasses stage_acquire, so it must
            // carry the fence itself.
            if delivery_reservation::fn_fence_active_tx(tx, &fiscal_number_owned).await? {
                return Err(anyhow::anyhow!(
                    "END-mint refused: FN {fiscal_number_owned} has an active delivery reservation (S7-2 fence)"
                ));
            }
            // The register's own backend / transport, read in this envelope from `node_state`
            // as `stage_acquire` reads them for every other document, the session's BEGIN
            // included (step 8). Until the rehearsal of 2026-12-15 the END carried the test
            // labels `b` / `t` here. A register with no binding in `node_state` is not reachable
            // in production (`stage_acquire` refused the session's BEGIN without one, and boot
            // binds every configured register, `profile_bindings::ensure`); should one get here,
            // the END takes the binding its newest document carries, and with no document at
            // all it is refused before the lnd is allocated (nothing minted).
            let bound = match node_state::get_tx(tx, &fiscal_number_owned).await? {
                Some(node_state::NodeStateRow {
                    backend_profile_id: Some(backend),
                    transport_profile_id: Some(transport),
                    ..
                }) => Some((backend, transport)),
                _ => {
                    sqlx::query_as::<_, (String, String)>(
                        // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and
                        // this query is scoped to one `fiscal_number`, so `lnd` breaks every tie
                        // — a total order (the newest document is the one with the highest lnd).
                        "SELECT backend_profile_id, transport_profile_id FROM fiscal_documents \
                         WHERE fiscal_number = ? ORDER BY lnd DESC LIMIT 1",
                    )
                    .bind(&fiscal_number_owned)
                    .fetch_optional(&mut **tx)
                    .await?
                }
            };
            let Some((backend_profile_id, transport_profile_id)) = bound else {
                return Err(anyhow::anyhow!(
                    "END-mint refused: FN {fiscal_number_owned} has no backend / transport \
                     profile binding (node_state) and no document to take one from"
                ));
            };
            let lnd = node_state::allocate_next_lnd(tx, &fiscal_number_owned).await?;
            let new_doc = NewDocument {
                document_id: DocumentId::new(),
                request_id,
                fiscal_number: fiscal_number_owned.clone(),
                shift_id,
                offline_session_id: None,
                lnd,
                doc_type: DocType::OfflineSessionEnd,
                backend_profile_id,
                transport_profile_id,
                // B10 END-online fix — the END is minted at DRAIN finalize (node
                // GoingOnline), where "going online" makes it a real ONLINE
                // issuance, NOT an offline doc.  `fs_mode='ONLINE'` cascades the
                // whole shape: `is_online_origin_tx` ⇒ `stage_sign` signs a BARE
                // `<MAC>` (no forced offline code), and `stage_send` sends with an
                // EMPTY `id_offline` + advances the online seed / stamps
                // `server_fiscal_no` at the `Sending → Sent` CAS (advance-at-SEND).
                // Mirrors WebCheck's `CloseOfflineDoc` (online-shaped END), proven
                // live (a bare-`<MAC>` online END was ACCEPTED by DPS and closed
                // the session).  The BEGIN stays `fs_mode='OFFLINE'` (opens the
                // session while OFFLINE) — the asymmetry is intentional.
                fs_mode: "ONLINE",
                business_ts: business_ts.clone(),
                total_sum_kop: None,
                payload_json: payload_json.clone(),
                payload_sha256_canonical: payload_sha256,
                source_sha256: payload_sha256,
                unsigned_xml_sha256: None,
                previous_hash: None,
                signed_by_cashier_id: None,
                signing_config_snapshot_id: None,
            };
            // The header the END is issued under (migration 056), pinned in this envelope
            // exactly as `stage_acquire` pins every other document's — without tax letters:
            // the drain has no secure database, and an END carries no tax rows.
            let header_snapshot_id =
                crate::db::repositories::document_header_snapshots::pin_for_new_document_tx(
                    tx,
                    &fiscal_number_owned,
                    None,
                )
                .await?;
            fiscal_documents::insert_prepared_with_header_tx(tx, &new_doc, header_snapshot_id)
                .await?;
            Ok::<_, anyhow::Error>(request_id)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })
}

/// STEP B — drive the END `PREPARED → SIGNED` (online-shaped, bare `<MAC>`).
///
/// SIGN via `stage_sign::run`.  The END is minted `fs_mode='ONLINE'`, so the
/// sign path signs ONLINE-shaped (a BARE `<MAC>`, NO offline code — the
/// DPS-accepted drain-to-online close shape, WebCheck `CloseOfflineDoc`).  It
/// does NOT go to `OFFLINE_LOCAL_ACK` and does NOT advance the seed here: the
/// END is an ONLINE issuance whose seed advance + `server_fiscal_no` stamp
/// happen at the `Sending → Sent` CAS in `stage_send` (advance-at-SEND, STEP C).
/// Idempotent: a doc already SIGNED-or-past skips the sign.
///
/// `Some(document)` — the cashier's key did not sign it: the END is over
/// ([`abort_unsigned_session_end`]), nothing of it may be sent. Any other error
/// (the database, a state that is not the stage's) is an error and says nothing
/// about the END: it stands, and the next tick goes on with it, as after the
/// death of the process.
async fn drive_session_end_to_sign(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    request_id: &crate::db::models::ids::RequestId,
    attempt: u32,
) -> Result<Option<DocumentId>, BootError> {
    use crate::db::models::enums::{DocType, Protocol};
    use crate::db::repositories::ingress_inbox::InboxRow;
    use crate::services::write_path::stage_sign::{self, SignError};
    use crate::services::write_path::types::{CanonicalFiscalCommand, WorkerContext};

    // Fetch the PREPARED/SIGNED END row (pending states only).
    // INV-1 static-scan: INLINE closure, capture hoisted before the call.
    let request_id_owned = *request_id;
    let doc = with_immediate(pool, move |tx| {
        Box::pin(async move {
            fiscal_documents::get_pending_by_request_id_tx(tx, &request_id_owned)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })?;

    // If not pending here, it is already OLA-or-past (sign+OLA done) → nothing
    // to drive; the send step re-reads it.
    let Some(doc) = doc else {
        return Ok(None);
    };

    // ── STEP B: sign (only if still PREPARED) ──
    if doc.state == DocState::Prepared {
        let ns = node_state::get(pool, fiscal_number)
            .await
            .map_err(BootError::Database)?
            .ok_or_else(|| {
                BootError::Internal(format!(
                    "ensure_end: node_state missing for {fiscal_number}"
                ))
            })?;
        // `business_ts` is not on `DocumentRow`; read it from the row (stamped
        // at STEP-A mint = drain-close time).
        let business_ts: String =
            sqlx::query_scalar("SELECT business_ts FROM fiscal_documents WHERE document_id = ?")
                .bind(DbDocumentId(doc.document_id))
                .fetch_one(pool)
                .await
                .map_err(BootError::Database)?;
        // stage_sign::run reads ONLY `command` + `document` + `tax_*` from the
        // WorkerContext (the `..` destructure ignores inbox/node_state/
        // active_shift); we supply a throwaway inbox + the real node_state.
        let throwaway_inbox = InboxRow {
            request_id: *request_id.as_bytes(),
            fiscal_number: fiscal_number.to_string(),
            protocol: Protocol::Internal,
            operation_type: DocType::OfflineSessionEnd.as_str().to_string(),
            idempotency_key: hex_lower(request_id.as_bytes()),
            status: "PROCESSING".to_string(),
            payload_json: "{}".to_string(),
            payload_sha256_canonical: [0u8; 32],
            correlation_id: None,
            received_at: business_ts.clone(),
            signed_by_cashier_id: None,
            driver_id: None,
            business_ts: Some(business_ts.clone()),
            total_sum_kop: None,
        };
        let command = CanonicalFiscalCommand {
            doc_type: DocType::OfflineSessionEnd,
            business_ts: business_ts.clone(),
            total_sum_kop: None,
            payload_json: "{}".to_string(),
            payload_sha256_canonical: [0u8; 32],
            source_sha256: [0u8; 32],
            signed_by_cashier_id: None,
            driver_id: None,
        };
        let ctx = WorkerContext {
            inbox: throwaway_inbox,
            command,
            node_state: ns,
            active_shift: None,
            document: doc.clone(),
            tax_resolution_snapshot: None,
            tax_resolution_snapshot_id: None,
        };
        match stage_sign::run(pool, deps.signing_ctx, ctx).await {
            Ok(_) => {}
            Err(SignError::Crypto(error)) => {
                abort_unsigned_session_end(
                    pool,
                    fiscal_number,
                    session_id,
                    request_id,
                    &doc,
                    attempt,
                    &error,
                )
                .await?;
                return Ok(Some(doc.document_id));
            }
            Err(e) => {
                return Err(BootError::Internal(format!(
                    "ensure_end: stage_sign failed: {e}"
                )))
            }
        }

        // B10 END-online fix — the END signed ONLINE-shaped (bare `<MAC>`, NO
        // offline code, `offline_fiscal_no IS NULL`).  There is NO offline code to
        // check and NO `SIGNED → OFFLINE_LOCAL_ACK` transition: the END rests at
        // SIGNED and is issued at STEP C via `stage_send` (advance-at-SEND — the
        // online seed advances + `server_fiscal_no` is stamped atomically at the
        // `Sending → Sent` CAS).  A SIGNED END resting between drain ticks is #192-
        // clean *within* a drain pass (STEP C sends it in the same tick); a crash
        // between sign and send leaves it SIGNED, which the ADR-M3-A9 boot rule
        // resolves like any online SIGNED doc (re-driven forward, never re-signed).
    }
    Ok(None)
}

/// The END the cashier's key did not sign was never issued: in ONE transaction the write path's own
/// end of such a document ([`close_never_issued_tx`]: the request closed, the document `ABORTED`) and
/// one Warning row [`session_end::NOT_SIGNED_EVENT`] on the session. By the attempts rule it is never
/// owed, so the next END is a new one. Nothing else moves: the session, the shift, the node, the
/// chain's seed; the END's `lnd` stays spent.
///
/// [`close_never_issued_tx`]: crate::services::write_path::inline::close_never_issued_tx
async fn abort_unsigned_session_end(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    request_id: &crate::db::models::ids::RequestId,
    end: &fiscal_documents::DocumentRow,
    attempt: u32,
    error: &crate::crypto::errors::CryptoError,
) -> Result<(), BootError> {
    let request_id = *request_id.as_bytes();
    let document_id = end.document_id;
    let session_hex = hex_lower(session_id.as_bytes());
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "offline_session_id": session_hex,
        "document_id": hex_lower(document_id.as_bytes()),
        "lnd": end.lnd,
        "attempt": attempt,
        "error": error.to_string(),
    })
    .to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let aborted = crate::services::write_path::inline::close_never_issued_tx(
                tx,
                &request_id,
                &payload,
            )
            .await?;
            anyhow::ensure!(
                aborted == Some(document_id),
                "the unsigned END did not rest PREPARED when it was to be aborted"
            );
            audit_log::append_tx(
                tx,
                "offline_session",
                &session_hex,
                session_end::NOT_SIGNED_EVENT,
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })
}

/// STEP C — send the END LAST + confirm to Ack.  Mirrors
/// [`process_via_stage_send`]'s Sent→confirm chain (SentFresh).  Returns `true`
/// iff the END reached `Ack`; `false` (hold / non-Ack) leaves it for the next
/// drain tick.  Idempotent: an already-Ack END short-circuits `true`.
async fn drain_session_end_doc(
    pool: &SqlitePool,
    deps: &RuntimeView<'_>,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    request_id: &crate::db::models::ids::RequestId,
    attempt: u32,
) -> Result<bool, BootError> {
    // Idempotent short-circuit: the END already reached ACK on a prior tick.
    let is_ack: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM fiscal_documents WHERE request_id = ? AND state = 'ACK' LIMIT 1",
    )
    .bind(request_id.as_bytes().as_slice())
    .fetch_optional(pool)
    .await
    .map_err(BootError::Database)?;
    if is_ack.is_some() {
        return Ok(true);
    }

    // B10 END-online fix — the END is now an ONLINE issuance (`fs_mode='ONLINE'`,
    // NOT session-scoped), resting at SIGNED (or Sent/Kvt/ER on a re-drive) — so
    // it is NOT in the offline-drain cohort (`list_drain_candidates` filters
    // `fs_mode='OFFLINE'`).  Fetch it by its deterministic `request_id` via the
    // PENDING getter (returns SIGNED..KVT2/ERROR_RETRYABLE).
    let request_id_owned = *request_id;
    let doc = with_immediate(pool, move |tx| {
        Box::pin(async move {
            fiscal_documents::get_pending_by_request_id_tx(tx, &request_id_owned)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })?;
    let Some(doc) = doc else {
        // Not pending (and not ACK, checked above) → hold (structural anomaly /
        // not yet signed).
        return Ok(false);
    };

    // Send ONLINE-shaped: the row has `offline_fiscal_no IS NULL`, so `stage_send`
    // builds an EMPTY `id_offline` AND takes the advance-at-SEND branch — it
    // advances the online chain seed + stamps `server_fiscal_no` atomically at the
    // `Sending → Sent` CAS (D2: pre-SENT reject → Rejected, seed NOT advanced;
    // post-SENT/ambiguous → RMR, seed NOT rolled back).  Then confirm via the
    // drain's own kvt2_confirm (SentFresh) → Kvt2 → Ack (`stage_finalize` advances
    // NOTHING — the online seed already moved at SEND).
    let outcome = stage_send::run(pool, deps.dps, doc.document_id, Some(deps.signing_ctx)).await;
    match outcome {
        Ok(StageSendOutcome::Sent {
            server_fiscal_no,
            attempt_no,
        }) => {
            // `stage_send` just CAS'd the END `Sending → Sent`; reflect that in the
            // snapshot handed to `confirm_drain_doc` so `advance_to_ack` selects the
            // Sent-entry envelope (SentFresh; the fetched snapshot was SIGNED, the
            // pre-send state).
            let mut doc = doc;
            doc.state = DocState::Sent;
            let confirm = kvt2_confirm::confirm_drain_doc(
                pool,
                deps.dps,
                &doc,
                &server_fiscal_no,
                deps.fn_sign,
                kvt2_confirm::Kvt2ConfirmSource::SentFresh,
                Some(attempt_no.into()),
            )
            .await?;
            // Every hold ends alike, an answer that is behind (`AnswerBehindHeld`) included: the
            // END rests `SENT`, issued, and the next tick finalizes over it.
            Ok(matches!(
                confirm,
                kvt2_confirm::ConfirmDrainOutcome::Advanced
                    | kvt2_confirm::ConfirmDrainOutcome::AdvancedOverLostRequest
            ))
        }
        // The END's send ended as a HOLD (`TransientRetry`: a lost answer, `-3`, a send that never
        // left; or `-13`, which says nothing about the END): `record_outcome` left it `SENDING`
        // under a `PENDING_APPLY` reservation and stopped the register. The tick ends as for a held
        // backlog document ([`process_via_stage_send`]): its WARNING row, no shift escalated, nobody
        // called — the held resolver asks the tax service (`held_resolution::is_held_session_end`),
        // and once the END is accepted the next tick finalizes over it. An answer routed otherwise is not this,
        // even one the reservation stores under that class (`WrapperBug`): the stop below.
        Ok(StageSendOutcome::Routed {
            decision,
            attempt_no,
            wire_status_code,
            wire_error_message,
        }) if decision.retry_class == RetryClass::TransientRetry
            || is_not_registered_code(wire_status_code) =>
        {
            let id_hex = hex_lower(doc.document_id.as_bytes());
            let payload = serde_json::json!({
                "document_id": id_hex,
                "failure_class": failure_class_for(failure_class_for_retry(decision.retry_class)),
                "retry_class": decision.retry_class.as_str(),
                "target_state": decision.target_state.as_str(),
                "attempt_no": attempt_no,
                "wire_status_code": wire_status_code,
                "wire_error_message": wire_error_message,
                "manual_recon_class": false,
            });
            emit_doc_failed(pool, &id_hex, &payload).await?;
            Ok(false)
        }
        // Definitely refused before it had a number: this END is over, and another one is made in
        // its place — by a person at once, by the drain after a while (`session_end`). It says
        // nothing about the shift (its own documents are all delivered), so the shift keeps its
        // state; the register waits `GOING_ONLINE`, the status and the page show it.
        Ok(StageSendOutcome::Routed {
            wire_status_code,
            wire_error_message,
            ..
        }) if session_end_of(pool, fiscal_number, session_id)
            .await?
            .is_some_and(|end| end.dead) =>
        {
            let session_hex = hex_lower(session_id.as_bytes());
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "offline_session_id": session_hex,
                "document_id": hex_lower(doc.document_id.as_bytes()),
                "lnd": doc.lnd,
                "attempt": attempt,
                "wire_status_code": wire_status_code,
                "wire_error_message": wire_error_message,
            });
            audit_log::append(
                pool,
                "offline_session",
                &session_hex,
                session_end::REFUSED_EVENT,
                Severity::Error,
                None,
                Some(&payload.to_string()),
            )
            .await
            .map_err(BootError::Database)?;
            Ok(false)
        }
        // B2 re-audit (internal CRITICAL): any OTHER non-Sent outcome means the session-END is
        // STUCK (a verdict that cannot be read, a state it cannot be sent
        // from). A session-END MUST reach Sent to close the offline session, and such an outcome
        // does NOT auto-progress, so the old `_ => Ok(false)` spun the drain forever (session
        // Draining, node GoingOnline, no RMR, no STOP, no CRITICAL audit) — the END is minted
        // `fs_mode='ONLINE'` so it never enters the offline cohort R6 rewired to RMR. Escalate the
        // FN to RequiresManualReconciliation (shift RMR + node mirror + Critical audit) so an
        // operator resolves the ambiguous session-END; next tick the AUD-K8-1 entry guard refuses
        // to re-drain the RMR shift.
        other => {
            let ns = node_state::get(pool, fiscal_number)
                .await
                .map_err(BootError::Database)?
                .ok_or_else(|| {
                    BootError::Internal(format!(
                        "drain_session_end_doc({fiscal_number}): node_state row missing while \
                         escalating a stuck session-END"
                    ))
                })?;
            escalate_drain_to_manual(
                pool,
                fiscal_number,
                &ns,
                doc.document_id,
                "session_end_not_sent",
                // The session-END has no positional backlog index; use MAX as the terminal-END
                // sentinel for the halt-position audit field.
                usize::MAX,
            )
            .await?;
            if ns.shift_state == ShiftState::RequiresManualReconciliation {
                record_session_end_stop_beside_the_shift(pool, fiscal_number, &ns, doc.document_id)
                    .await?;
            }
            tracing::warn!(
                fiscal_number,
                outcome = ?other,
                "B2: drain session-END did not reach Sent — escalated FN to RequiresManualReconciliation"
            );
            Ok(false)
        }
    }
}

/// The drain stopped over the END of a session finished beside a shift ALREADY in manual
/// reconciliation ([`finished_beside_the_shift`]): the escalation moves nothing and so writes
/// nothing, and the stuck END would be recorded nowhere a person looks. The stop's own Critical
/// row, its state the one the shift is in, with `already_in_manual_reconciliation`. Once per END:
/// after it the session is no longer finished beside the shift
/// (`delivery_resume::session_to_finish_beside_the_shift` reads the row).
async fn record_session_end_stop_beside_the_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    ns: &node_state::NodeStateRow,
    end: DocumentId,
) -> Result<(), BootError> {
    let Some(shift_id) = ns.current_shift_id else {
        return Ok(());
    };
    let shift_hex = hex_lower(shift_id.as_bytes());
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "shift_id": shift_hex,
        "document_id": hex_lower(end.as_bytes()),
        "failure_class": "session_end_not_sent",
        "current_shift_state": ns.shift_state.as_str(),
        "halt_position": usize::MAX,
        "already_in_manual_reconciliation": true,
    });
    audit_log::append(
        pool,
        "shift",
        &shift_hex,
        DRAIN_STOP_EVENT,
        Severity::Critical,
        None,
        Some(&payload.to_string()),
    )
    .await
    .map_err(BootError::Database)?;
    Ok(())
}

/// W9b C6 finalization branch (spec §2.4 + amendment 2026-05-21).
///
/// Evaluates [`DrainSummary::finalize_eligibility`] and routes:
///
/// - `Eligible` → CAS `node_state.mode: GoingOnline → Online` +
///   CAS `offline_session: Draining → Closed` +
///   `OFFLINE_SESSION_CLOSED` audit + `OFFLINE_DRAIN_COMPLETED`
///   audit, all in ONE `with_immediate` envelope.  Both CAS guards
///   use the from-state value so a concurrent writer cannot smuggle
///   a different mode/state past finalize.  Non-`Applied` outcome
///   on either CAS rolls back the entire envelope and propagates
///   as `BootError::ReconciliationFailed` (single-writer invariant
///   breach per ADR-M3-A10).  `summary.mark_finalized()` runs
///   **after** the envelope commits (defensive double-check; the
///   in-memory mutation cannot rollback with the DB, so the
///   COMPLETED audit payload encodes `finalized=true` directly).
/// - `NotEligible{reason}` → emit `OFFLINE_DRAIN_PARTIAL` audit
///   (Warning) with the typed `reason` payload + summary
///   read-only accessors.  Node + session stay in their pre-drain
///   states (`GoingOnline` + `Draining`); next drain tick
///   re-evaluates.
///
/// Pre-W12 operator-pinned invariant: drain can finalize ONLY when
/// every doc returned `Acked { server_fiscal_no }` — pre-W12 stub
/// always returns `DeferredKvt1` so `advanced_to_kvt1 > 0` blocks
/// eligibility via `NotEligibleReason::DocsDeferredAtKvt1`.  The
/// Eligible arm is structurally unreachable until W12 PR plugs in
/// real lastChk evidence.
async fn finalize_drain(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    ns: &crate::db::repositories::node_state::NodeStateRow,
    summary: &mut DrainSummary,
    clock: &dyn Clock,
) -> Result<(), BootError> {
    match summary.finalize_eligibility() {
        FinalizeEligibility::Eligible => {
            commit_finalize_envelope_at(
                pool,
                fiscal_number,
                session_id,
                ns,
                summary,
                FinalizeEntry::NormalEligible,
                clock.now_utc(),
            )
            .await
        }
        FinalizeEligibility::NotEligible { reason } => {
            emit_partial(pool, fiscal_number, session_id, summary, &reason).await
        }
    }
}

/// **M3b W12 Commit 3 Δ** (MED-W12C3-01 fix, 2026-05-22) — entry-point
/// taxonomy for [`commit_finalize_envelope_at`].  Distinguishes the
/// per-tick "drain processed docs to Ack" path from the post-crash
/// "drain found session already completable" recovery path so audit
/// monitoring can tell them apart cleanly.
///
/// **Why distinct entries**: the recovery path runs with a fresh
/// [`DrainSummary`] (0 in-flight docs this tick) but commits the same
/// 5-write finalize envelope.  Operators reading the
/// `OFFLINE_DRAIN_COMPLETED` audit row stream would otherwise see
/// `backlog_size_before=0, advanced_to_ack=0` and have no signal that
/// THIS finalize was driven by post-crash recovery rather than a
/// genuinely empty drain pass.  The distinct event name
/// (`OFFLINE_DRAIN_RECOVERED_FINALIZE`) + `entry_reason` payload
/// field make the recovery case grep-able for forensic dashboards.
#[derive(Debug, Clone, Copy)]
enum FinalizeEntry {
    /// Per-tick drain processed docs to Ack and is finalizing as
    /// usual via `FinalizeEligibility::Eligible`.
    NormalEligible,
    /// MED-W12C3-01 crash-recovery entry: empty cohort + session in
    /// `Draining` + `session_drain_completable` proved all session
    /// docs already in `Ack` (but for ones never owed to the tax
    /// service).  Prior drain tick committed
    /// `stage_finalize::run` Kvt2 → Ack durably but crashed before
    /// reaching `finalize_drain`.  This tick closes the session via
    /// the same 5-write envelope with distinct audit shape — and, when
    /// the session's END was minted but not issued, or was never minted
    /// while the session has a live BEGIN (it owes an END), only once the
    /// END step run first in that tick brought it to `Ack` (bd PRRO_GATE-y84).
    CrashRecovery,
    /// Empty cohort, and every document of the session is `Ack` but for the
    /// one(s) a person ruled out (`NotAcceptedOffline`; `session_drain_completable`)
    /// and the ones never owed to the tax service (what stood behind the
    /// ruled-out document, `CANCELLED` by the ruling; an `ABORTED` one): the
    /// stopped drain was ruled on. The same steps as [`Self::CrashRecovery`]
    /// (the END first — none if the session has no live BEGIN —, then
    /// the envelope) under the same event name, its own `entry_reason`. The
    /// ruling has already moved the shift when the ruled-out document was the
    /// shift's own: a Z → back to `OpenedLocalPendingDrain` (finalized to
    /// `Opened`: a shift without a Z), a `SHIFT_OPEN` → `Closed` (nothing left
    /// to move). When the shift's own document was CANCELLED behind the
    /// ruled-out one, the shift is in manual reconciliation and stays there:
    /// the session is finished beside it ([`finished_beside_the_shift`]).
    RuledOut,
    /// An offline session with NO documents at all (operator ruling
    /// 2026-12-12). Nothing of it was minted — not even its BEGIN, which
    /// is minted before the first offline document — so nothing of it was
    /// signed, numbered, given an offline code or sent: for the tax service
    /// it never existed. Nor did a session whose every document was
    /// `ABORTED` before it was issued (its BEGIN, when the key failed at
    /// the first offline document: a session with an `ABORTED` BEGIN issues
    /// nothing more). It is closed locally (`OPEN → DRAINING → CLOSED`,
    /// `closed_at` stamped) and the node returns `GOING_ONLINE → ONLINE`,
    /// in one envelope that re-checks "no documents" itself. The shift is
    /// NOT touched and its state is not consulted by the envelope (the
    /// caller decides which shift states allow this —
    /// [`empty_session_may_close`]). No END, no `lnd`, no code, no seed
    /// move.
    EmptySession,
}

impl FinalizeEntry {
    fn audit_event_name(self) -> &'static str {
        match self {
            Self::NormalEligible => "OFFLINE_DRAIN_COMPLETED",
            Self::CrashRecovery | Self::RuledOut => "OFFLINE_DRAIN_RECOVERED_FINALIZE",
            Self::EmptySession => "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED",
        }
    }

    fn entry_reason_str(self) -> &'static str {
        match self {
            Self::NormalEligible => "normal_eligible",
            Self::CrashRecovery => "crash_recovery",
            Self::RuledOut => "ruled_out_document",
            Self::EmptySession => "empty_session",
        }
    }
}

/// The shift states under which an offline session with no documents is
/// closed by [`FinalizeEntry::EmptySession`]. The close does not touch the
/// shift, so the node simply returns to the mode it had before the session
/// (`ONLINE`) with the shift exactly as it was:
///
/// - `Created`, `Closed` (no open shift — e.g. the operator went offline
///   before the morning shift), `Opened`: nothing of the shift is pending.
/// - `Opening` / `Closing`: an ONLINE `SHIFT_OPEN` / `Z_REPORT` that was not
///   finished before the session opened; it is the online path's to finish,
///   exactly as it was before going offline (an empty session added nothing).
///
/// Kept on today's skip (the register stays `GOING_ONLINE`):
/// - `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain`: these states
///   are entered only by an OFFLINE `SHIFT_OPEN` / `Z_REPORT`, i.e. a
///   document of an offline session, which the drain must confirm; with an
///   empty active session they are drift, not something to close over.
/// - `RequiresManualReconciliation`: never reaches here (the AUD-K8-1 guard
///   returns earlier) and is the operator's.
/// - `Error`: unknown cause — not closed over automatically (ruling).
fn empty_session_may_close(shift_state: ShiftState) -> bool {
    match shift_state {
        ShiftState::Created
        | ShiftState::Opening
        | ShiftState::Opened
        | ShiftState::Closing
        | ShiftState::Closed => true,
        ShiftState::OpenedLocalPendingDrain
        | ShiftState::ClosingLocalPendingDrain
        | ShiftState::RequiresManualReconciliation
        | ShiftState::Error => false,
    }
}

/// The session's `OPEN → DRAINING` edge and its `OFFLINE_SESSION_DRAIN_STARTED` row, one
/// envelope. Anything but `Applied` is an error (the App's reconcile mutex prevents races).
async fn start_draining(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
) -> Result<(), BootError> {
    let session_id_for_tx = session_id;
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let outcome = offline_sessions::transition_state(
                tx,
                session_id_for_tx,
                OfflineSessionState::Open,
                OfflineSessionState::Draining,
                None,
            )
            .await?;
            if outcome == TransitionOutcome::Applied {
                let id_hex = hex_lower(session_id_for_tx.as_bytes());
                let payload = serde_json::json!({
                    "offline_session_id": id_hex,
                    "from": OfflineSessionState::Open.as_str(),
                    "to": OfflineSessionState::Draining.as_str(),
                    "reason_abort": serde_json::Value::Null,
                });
                audit_log::append_tx(
                    tx,
                    "offline_session",
                    &id_hex,
                    "OFFLINE_SESSION_DRAIN_STARTED",
                    Severity::Info,
                    None,
                    Some(&payload.to_string()),
                )
                .await?;
            }
            Ok::<TransitionOutcome, anyhow::Error>(outcome)
        })
    })
    .await
    .map_err(|source| BootError::ReconciliationFailed {
        fiscal_number: fiscal_number.to_string(),
        source,
    })?;

    if outcome != TransitionOutcome::Applied {
        return Err(BootError::Internal(format!(
            "backlog_drain({fiscal_number}): session {sid} CAS Open→Draining produced {outcome:?} (App reconcile mutex should prevent races; investigate concurrent writers)",
            sid = hex_lower(session_id.as_bytes()),
        )));
    }
    Ok(())
}

/// How many `fiscal_documents` rows of offline session `session_id` (any
/// `fs_mode`) are not of the never-owed kind (`CANCELLED` / `ABORTED`, see
/// [`fiscal_documents::session_drain_completable`]) — `0` is the "empty
/// session" fact [`FinalizeEntry::EmptySession`] stands on.
async fn session_owed_document_count<'e, E>(
    exec: E,
    session_id: OfflineSessionId,
) -> sqlx::Result<i64>
where
    E: sqlx::SqliteExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE offline_session_id = ? AND state NOT IN ('CANCELLED', 'ABORTED')",
    )
    .bind(crate::db::types::DbOfflineSessionId(session_id))
    .fetch_one(exec)
    .await
}

/// Eligible-arm helper: atomic node-mode CAS + session CAS +
/// shift CAS (pending-drain ladder closure) + node_state.shift_state
/// mirror UPDATE + `OFFLINE_SESSION_CLOSED` audit +
/// `OFFLINE_DRAIN_COMPLETED` audit in ONE `with_immediate` envelope.
///
/// **Shift transition (MED-W9B-1 fix, 2026-05-21)**: when the drain
/// finalizes successfully, the shift state must close the
/// pending-drain ladder per `m3b-shift-state-expansion.md` §§4.1 / 6.x:
///   - `OpenedLocalPendingDrain` → `Opened` (edge 5) when the
///     SHIFT_OPEN backlog Ack'd → shift is now operationally Opened.
///   - `ClosingLocalPendingDrain` → `Closed` (edge 13) when the
///     close-drain predicate is satisfied (drain Ack'd the Z_REPORT
///     AND all earlier shift docs).  Pre-W12 the predicate is
///     enforced via the C2 `finalize_eligibility` gate (Eligible
///     only when every drain doc returned Acked); W12 PR adds
///     explicit predicate verification post-lastChk.
///   - `Opened` (online finalize case) → no shift transition.
///   - `Closed` → no shift transition, "nothing to confirm on the shift" is not
///     an error: for [`FinalizeEntry::RuledOut`] the ruling closed the shift;
///     for another entry the session holds its BEGIN and no document of a shift
///     (issued between two shifts), and it completes only over an END the tax
///     service took ([`SessionEnd::issued`]) — the completion row then
///     carries `shift_to_confirm: "none"`. Without such an END →
///     `BootError::Internal`, nothing written.
///   - `RequiresManualReconciliation` → no shift transition, for
///     [`FinalizeEntry::RuledOut`] over a shift whose own document the ruling
///     cancelled ([`finished_beside_the_shift`]): the shift stays a person's.
///   - Other states → BootError::Internal (structural drift; finalize
///     should not run on them).
///   - [`FinalizeEntry::EmptySession`]: no shift transition, whatever
///     the shift state (the caller gates it); the envelope additionally
///     re-checks that the session has no documents and takes its
///     `OPEN → DRAINING` edge first, all in the same transaction.
///
/// **Detached shifts** (design "a new shift during a long outage", slice 3), for every entry:
/// after the session is closed and before the current shift's own edge, every detached shift
/// of the register is checked and closed by edge 13 ([`close_detached_shifts_tx`]); their ids
/// (oldest first) go into the completion row's payload as `detached_shifts_closed` — the key
/// is absent when there are none, so that row is byte-for-byte what it was. A detached shift
/// that cannot be closed rolls the whole envelope back (`BootError::Internal`) and is recorded
/// once per session and reason ([`record_finalize_refused`]).
///
/// `summary.mark_finalized()` runs **after** the envelope commits
/// (defensive double-check); the COMPLETED audit payload encodes
/// `finalized=true` directly to avoid the in-memory/audit-row drift
/// that would otherwise result from the post-envelope mutation
/// ordering.
///
/// The session's `closed_at` is the wall clock here (the unit tests' entry); the drain
/// finalizes through [`commit_finalize_envelope_at`] with its clock's now.
#[cfg(test)]
async fn commit_finalize_envelope(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    ns: &crate::db::repositories::node_state::NodeStateRow,
    summary: &mut DrainSummary,
    entry: FinalizeEntry,
) -> Result<(), BootError> {
    commit_finalize_envelope_at(
        pool,
        fiscal_number,
        session_id,
        ns,
        summary,
        entry,
        chrono::Utc::now(),
    )
    .await
}

/// The finalize envelope (see `commit_finalize_envelope`'s contract) with the session's
/// `closed_at` = `now` — the drain's clock's now, the time the 168 h month counts the session
/// up to.
async fn commit_finalize_envelope_at(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    ns: &crate::db::repositories::node_state::NodeStateRow,
    summary: &mut DrainSummary,
    entry: FinalizeEntry,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), BootError> {
    let fiscal_number_owned = fiscal_number.to_string();
    let node_mode_from = ns.mode;
    let shift_state_from = ns.shift_state;
    let shift_id_opt = ns.current_shift_id;
    // MED-W9B-1 fix (2026-05-21): pre-compute pending-drain shift
    // transition.  Drain finalize closes the pending-drain ladder
    // per `m3b-shift-state-expansion.md` §4.1 + §16.4:
    //   - OpenedLocalPendingDrain → Opened (edge 5)
    //   - ClosingLocalPendingDrain → Closed (edge 13)
    //   - Opened → no-op (online finalize)
    //   - Closed → no-op: ruled out, or no shift to confirm (its END taken)
    //   - Other → Internal (structural drift; finalize shouldn't
    //     run on other shift states pre-W12).
    //
    // The EMPTY-session close never touches the shift (no document of the
    // session can have moved it) and does not consult its state here.
    let empty_session = matches!(entry, FinalizeEntry::EmptySession);
    let mut no_shift_to_confirm = false;
    let shift_finalize_target: Option<ShiftState> = match shift_state_from {
        _ if empty_session => None,
        // The ruling on the shift's own `SHIFT_OPEN` closed the shift itself.
        ShiftState::Closed if matches!(entry, FinalizeEntry::RuledOut) => None,
        // A ruling cancelled the shift's own document: the session is finished beside the shift,
        // which is not moved — it stays a person's.
        ShiftState::RequiresManualReconciliation
            if matches!(entry, FinalizeEntry::RuledOut)
                && finished_beside_the_shift(pool, fiscal_number).await? =>
        {
            None
        }
        // The session's BEGIN was issued between two shifts and the document it was issued for
        // never was (a `SHIFT_OPEN` refused after it, or the process died there): no shift of
        // this session to confirm. Only over an END the tax service took: it takes one right
        // after the BEGIN, with no shift open, and then an online shift opening (E51) — without
        // one its offline session is still open there, and a register put ONLINE would be
        // refused every document (E12; `docs/dps_protocol/LIVE_SERVER_BEHAVIOUR.md`).
        ShiftState::Closed
            if session_end_of(pool, fiscal_number, session_id)
                .await?
                .is_some_and(|end| end.issued) =>
        {
            no_shift_to_confirm = true;
            None
        }
        ShiftState::OpenedLocalPendingDrain => Some(ShiftState::Opened),
        ShiftState::ClosingLocalPendingDrain => Some(ShiftState::Closed),
        ShiftState::Opened => None,
        other => {
            return Err(BootError::Internal(format!(
                "backlog_drain({fiscal_number}): finalize Eligible on unexpected \
                 shift_state {state} — drain orchestrator expected \
                 {{Opened, OpenedLocalPendingDrain, ClosingLocalPendingDrain}}, or \
                 Closed with the session's END taken by the tax service",
                state = other.as_str(),
            )));
        }
    };
    if shift_finalize_target.is_some() && shift_id_opt.is_none() {
        return Err(BootError::Internal(format!(
            "backlog_drain({fiscal_number}): pending-drain shift_state {state} but \
             node_state.current_shift_id is NULL — structural drift",
            state = shift_state_from.as_str(),
        )));
    }
    // MED-C6-1 fix (2026-05-21): override `finalized=true` in the
    // COMPLETED payload.  `summary.mark_finalized()` runs AFTER the
    // envelope commits, so without this override the audit row would
    // carry `finalized=false` (the summary's in-memory state at
    // build time).  Eligible arm intent is "we are finalizing"; if
    // the envelope rolls back, the audit row never lands either, so
    // the optimistic `true` is structurally honest.
    let mut payload = build_finalize_payload(summary, session_id, "COMPLETED", None);
    payload["finalized"] = serde_json::Value::Bool(true);
    // MED-W12C3-01 (2026-05-22): tag entry path so operators can grep
    // the post-crash recovery finalizes apart from per-tick finalizes
    // (both share the 5-write envelope; only audit shape differs).
    payload["entry_reason"] = serde_json::Value::String(entry.entry_reason_str().to_string());
    // Present only when the session had no shift to confirm; otherwise the row is what it was.
    if no_shift_to_confirm {
        payload["shift_to_confirm"] = serde_json::Value::String("none".to_string());
    }
    // Serialized inside the envelope: the detached shifts it closes are added to it there
    // (only when there are some — without them the row is exactly what it always was).
    let mut payload_owned = payload;
    let audit_event_name = entry.audit_event_name();
    // MED-C6-2 fix (2026-05-21): W5 session-lifecycle audit shape for
    // the Draining → Closed transition (matches `OfflineSessionService::
    // close_session` convention).
    let session_id_hex = hex_lower(session_id.as_bytes());
    let session_closed_payload = serde_json::json!({
        "offline_session_id": session_id_hex,
        "from": OfflineSessionState::Draining.as_str(),
        "to": OfflineSessionState::Closed.as_str(),
        "reason_abort": serde_json::Value::Null,
    });
    let session_closed_payload_owned = session_closed_payload.to_string();
    let session_id_hex_owned = session_id_hex.clone();
    let committed = with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (0) EMPTY session only: the "no documents" fact is re-read
            // under this transaction's write lock (the caller's read was
            // outside it), then the session takes its OPEN → DRAINING edge
            // here, so the whole close is one commit. `Conflict` = already
            // DRAINING (a session that was DRAINING with no documents); any
            // other state fails the DRAINING → CLOSED CAS below and the
            // envelope rolls back.
            if empty_session {
                let docs = session_owed_document_count(&mut **tx, session_id).await?;
                if docs != 0 {
                    return Err(anyhow::anyhow!(
                        "backlog_drain({fn_id}): empty-session close refused — session \
                         {sid} now has {docs} document(s); nothing was changed",
                        fn_id = fiscal_number_owned,
                        sid = session_id_hex_owned,
                    ));
                }
                let to_draining = offline_sessions::transition_state(
                    tx,
                    session_id,
                    OfflineSessionState::Open,
                    OfflineSessionState::Draining,
                    None,
                )
                .await?;
                if to_draining == TransitionOutcome::Applied {
                    let payload = serde_json::json!({
                        "offline_session_id": session_id_hex_owned,
                        "from": OfflineSessionState::Open.as_str(),
                        "to": OfflineSessionState::Draining.as_str(),
                        "reason_abort": serde_json::Value::Null,
                    });
                    audit_log::append_tx(
                        tx,
                        "offline_session",
                        &session_id_hex_owned,
                        "OFFLINE_SESSION_DRAIN_STARTED",
                        Severity::Info,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                }
            }
            // (1) CAS node_state.mode GoingOnline → Online (W8 inverse).
            // Symmetric bind for both to-state and from-state (LOW-C6-2
            // 2026-05-21): str_enum drift would otherwise silently
            // skip the CAS if NodeMode::Online wire form ever changed.
            let mode_rows = sqlx::query(
                "UPDATE node_state SET mode = ? \
                 WHERE fiscal_number = ? AND mode = ?",
            )
            .bind(NodeMode::Online.as_str())
            .bind(&fiscal_number_owned)
            .bind(node_mode_from.as_str())
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if mode_rows != 1 {
                return Err(anyhow::anyhow!(
                    "backlog_drain({fn_id}): finalize CAS node_state.mode \
                     {from} → ONLINE produced rows_affected={rows} (App reconcile \
                     mutex should prevent races)",
                    fn_id = fiscal_number_owned,
                    from = node_mode_from.as_str(),
                    rows = mode_rows,
                ));
            }
            // (2) CAS offline_session Draining → Closed via W5 helper; `closed_at` = the
            // drain's clock's now.
            let session_outcome = offline_sessions::transition_state_at(
                tx,
                session_id,
                OfflineSessionState::Draining,
                OfflineSessionState::Closed,
                None,
                now,
            )
            .await?;
            if session_outcome != TransitionOutcome::Applied {
                return Err(anyhow::anyhow!(
                    "backlog_drain({fn_id}): finalize CAS session \
                     Draining → Closed produced {outcome} for session {sid}",
                    fn_id = fiscal_number_owned,
                    outcome = outcome_as_str(session_outcome),
                    sid = session_id_hex_owned,
                ));
            }
            // (2b) Design "a new shift during a long outage", slice 3: every DETACHED shift of
            // the register is closed here (edge 13), named in the completion row.
            close_detached_shifts_tx(tx, &fiscal_number_owned, &mut payload_owned).await?;
            // (3) MED-W9B-1 (2026-05-21): close the pending-drain
            // shift ladder atomically with the mode + session
            // transition.  Only fires if the prereq pass observed
            // a pending-drain shift; Opened (online finalize) has
            // no shift transition.
            if let Some(target) = shift_finalize_target {
                let shift_id = shift_id_opt.expect("checked before envelope");
                // RS-3 C1: shift CAS + node_state projection mirror (m3b §5
                // load-bearing invariant) via the single transition-service
                // (was: transition_state + the local mirror pair).
                let shift_outcome = shift_transition::apply_shift_transition(
                    tx,
                    &fiscal_number_owned,
                    shift_id,
                    shift_state_from,
                    target,
                )
                .await?;
                if !matches!(shift_outcome, shifts::TransitionOutcome::Applied) {
                    return Err(anyhow::anyhow!(
                        "backlog_drain({fn_id}): finalize CAS shift {from} → \
                         {to} produced {outcome:?} for shift {sid} (App reconcile \
                         mutex should prevent races)",
                        fn_id = fiscal_number_owned,
                        from = shift_state_from.as_str(),
                        to = target.as_str(),
                        outcome = shift_outcome,
                        sid = hex_lower(shift_id.as_bytes()),
                    ));
                }
            }
            // (4) Audit OFFLINE_SESSION_CLOSED (W5 session-lifecycle
            // contract — MED-C6-2 2026-05-21).
            audit_log::append_tx(
                tx,
                "offline_session",
                &session_id_hex_owned,
                "OFFLINE_SESSION_CLOSED",
                Severity::Info,
                None,
                Some(&session_closed_payload_owned),
            )
            .await?;
            // (4) Audit OFFLINE_DRAIN_COMPLETED — or
            // OFFLINE_DRAIN_RECOVERED_FINALIZE per [`FinalizeEntry`]
            // (MED-W12C3-01 2026-05-22).
            audit_log::append_tx(
                tx,
                AUDIT_ENTITY_DRAIN_FN,
                &fiscal_number_owned,
                audit_event_name,
                Severity::Info,
                None,
                Some(&payload_owned.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await;
    if let Err(source) = committed {
        return Err(match source.downcast::<DetachedShiftNotClosable>() {
            // A detached shift the finalize cannot close: structural drift, the same class of
            // answer as an unexpected state of the current shift; nothing was changed, and the
            // refusal is on record.
            Ok(refused) => {
                record_finalize_refused(pool, fiscal_number, session_id, &refused).await;
                BootError::Internal(refused.why)
            }
            Err(source) => BootError::ReconciliationFailed {
                fiscal_number: fiscal_number.to_string(),
                source,
            },
        });
    }
    // (4) Mark summary finalized AFTER envelope commits.  The typed
    // `mark_finalized()` guard re-runs `finalize_eligibility()` and
    // would Err if anything changed mid-envelope — but we already
    // checked eligibility before opening the tx, so this is a
    // defensive double-check.
    summary.mark_finalized().map_err(|err| {
        BootError::Internal(format!(
            "backlog_drain({fiscal_number}): mark_finalized failed after envelope \
             commit: {err}"
        ))
    })?;
    Ok(())
}

/// A detached shift the finalize cannot close (`why` says why): the finalize envelope rolls back
/// and the drain answers `BootError::Internal` — nothing was changed but the one row
/// [`record_finalize_refused`] writes after the rollback.
#[derive(Debug, thiserror::Error)]
#[error("{why}")]
struct DetachedShiftNotClosable {
    why: String,
    /// The detached shift, lower-case hex.
    shift_id: String,
    /// The states of its live closing documents, by `lnd`.
    closing: Vec<String>,
}

/// The finalize of `session_id` was refused: one Error row per offline session and reason. The
/// drain comes back to the register every minute and is refused every time, so a reason already on
/// record is not written again; another one is. Its own short transaction, after the refused
/// envelope has rolled back. A row that cannot be written does not hide the refusal: the caller
/// returns that whatever happens here.
///
/// Written here, where the refusal is made, not in the supervisor: the drain a person orders is
/// refused by the same envelope.
async fn record_finalize_refused(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    refused: &DetachedShiftNotClosable,
) {
    let fn_id = fiscal_number.to_string();
    let session = hex_lower(session_id.as_bytes());
    let why = refused.why.clone();
    let payload = serde_json::json!({
        "session_id": session,
        "detached_shift_id": refused.shift_id,
        "closing_documents": refused.closing,
        "why": why,
    })
    .to_string();
    let written = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let on_record: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM audit_log \
                   WHERE entity_type = ? AND entity_id = ? AND event_type = ? \
                     AND json_extract(event_payload_json, '$.session_id') = ? \
                     AND json_extract(event_payload_json, '$.why') = ?)",
            )
            .bind(AUDIT_ENTITY_DRAIN_FN)
            .bind(&fn_id)
            .bind(FINALIZE_REFUSED_EVENT)
            .bind(&session)
            .bind(&why)
            .fetch_one(&mut **tx)
            .await?;
            if !on_record {
                audit_log::append_tx(
                    tx,
                    AUDIT_ENTITY_DRAIN_FN,
                    &fn_id,
                    FINALIZE_REFUSED_EVENT,
                    Severity::Error,
                    None,
                    Some(&payload),
                )
                .await?;
            }
            Ok::<(), anyhow::Error>(())
        })
    })
    .await;
    if let Err(e) = written {
        tracing::error!(
            fiscal_number,
            error = ?e,
            "{FINALIZE_REFUSED_EVENT}: the refused finalize could not be recorded"
        );
    }
}

/// The row of [`record_finalize_refused`]; a person is shown it by
/// `register_health::offline_session_finalize_refused`.
pub(crate) const FINALIZE_REFUSED_EVENT: &str = "OFFLINE_DRAIN_FINALIZE_REFUSED";

/// The finalize's close of the register's DETACHED shifts (design "a new shift during a long
/// outage", slice 3), inside the finalize envelope: every detached row
/// ([`shifts::detached_for_fn_tx`], oldest first) is checked first, then each is closed by edge
/// 13 (`apply_detached_shift_transition`, which stores that shift's closing drawer), before the
/// current shift's own edge. The closed shifts' ids (oldest first) are added to
/// `completion_payload` — the envelope's completion row — as `detached_shifts_closed`; with no
/// detached shift the key is not added (one read, no write: the row is what it always was).
///
/// Each row must be `CLOSING_LOCAL_PENDING_DRAIN` (a detached shift in manual reconciliation
/// at a finalize is a contradiction — the drain does nothing for such a register), and it must
/// have exactly one LIVE closing document (`Z_REPORT` / `SHIFT_CLOSE` bound to it,
/// [`fiscal_documents::LIVE_SHIFT_DOCUMENT_SQL`] — the orphan check's own question,
/// [`dead_anchor_of`]), and that one `ACK`: "closed" means the tax service has the Z. A Z ruled
/// "not accepted" before the shift's next one is dead and does not count. A row that fails →
/// [`DetachedShiftNotClosable`]: the whole finalize rolls back, the session stays as it was,
/// nothing is half-closed. Pure SQL (invariant #1).
async fn close_detached_shifts_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    completion_payload: &mut serde_json::Value,
) -> anyhow::Result<()> {
    let detached = shifts::detached_for_fn_tx(tx, fiscal_number).await?;
    for row in &detached {
        let shift_hex = hex_lower(row.shift_id.as_bytes());
        // ordering-justified: `lnd` is unique per register — a total order, so the refusal reads
        // the same on every tick.
        let closing: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT state FROM fiscal_documents \
             WHERE fiscal_number = ? AND shift_id = ? \
               AND doc_type IN ('Z_REPORT','SHIFT_CLOSE') AND {} \
             ORDER BY lnd",
            fiscal_documents::LIVE_SHIFT_DOCUMENT_SQL
        ))
        .bind(fiscal_number)
        .bind(crate::db::types::DbShiftId(row.shift_id))
        .fetch_all(&mut **tx)
        .await?;
        let why = if row.state != ShiftState::ClosingLocalPendingDrain {
            format!(
                "backlog_drain({fiscal_number}): finalize refused — detached shift {shift_hex} \
                 is {state}, not CLOSING_LOCAL_PENDING_DRAIN: a detached shift in manual \
                 reconciliation is not closed by the drain; nothing was changed",
                state = row.state.as_str(),
            )
        } else if closing != [DocState::Ack.as_str()] {
            format!(
                "backlog_drain({fiscal_number}): finalize refused — detached shift {shift_hex} \
                 has live closing document(s) {closing:?}, not exactly one ACK: the tax service \
                 does not have its Z; nothing was changed"
            )
        } else {
            continue;
        };
        return Err(DetachedShiftNotClosable {
            why,
            shift_id: shift_hex,
            closing,
        }
        .into());
    }
    let mut closed = Vec::with_capacity(detached.len());
    for row in detached {
        let outcome = shift_transition::apply_detached_shift_transition(
            tx,
            fiscal_number,
            row.shift_id,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::Closed,
        )
        .await?;
        if !matches!(outcome, shifts::TransitionOutcome::Applied) {
            let shift_hex = hex_lower(row.shift_id.as_bytes());
            return Err(DetachedShiftNotClosable {
                why: format!(
                    "backlog_drain({fiscal_number}): finalize refused — detached shift {shift_hex} \
                     CLOSING_LOCAL_PENDING_DRAIN → CLOSED produced {outcome:?}; nothing was changed"
                ),
                shift_id: shift_hex,
                // Checked above: exactly this one.
                closing: vec![DocState::Ack.as_str().to_string()],
            }
            .into());
        }
        let id_hex = hex_lower(row.shift_id.as_bytes());
        closed.push(serde_json::Value::String(id_hex));
    }
    if !closed.is_empty() {
        completion_payload["detached_shifts_closed"] = serde_json::Value::Array(closed);
    }
    Ok(())
}

/// NotEligible-arm helper: emit `OFFLINE_DRAIN_PARTIAL` audit with the
/// typed reason payload.
async fn emit_partial(
    pool: &SqlitePool,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    summary: &DrainSummary,
    reason: &NotEligibleReason,
) -> Result<(), BootError> {
    let payload = build_finalize_payload(summary, session_id, "PARTIAL", Some(reason));
    audit_log::append(
        pool,
        AUDIT_ENTITY_DRAIN_FN,
        fiscal_number,
        "OFFLINE_DRAIN_PARTIAL",
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await
    .map_err(BootError::Database)?;
    Ok(())
}

/// Build `OFFLINE_DRAIN_COMPLETED` / `OFFLINE_DRAIN_PARTIAL` audit
/// payload from the summary state.  Shared shape so operator
/// dashboards parsing on `outcome` field can switch on the literal
/// value without dual schemas.
fn build_finalize_payload(
    summary: &DrainSummary,
    session_id: OfflineSessionId,
    outcome: &'static str,
    reason: Option<&NotEligibleReason>,
) -> serde_json::Value {
    let per_doc_failures: Vec<serde_json::Value> = summary
        .per_doc_failures()
        .iter()
        .map(|(doc_id, class)| {
            serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "failure_class": class,
            })
        })
        .collect();
    let mut payload = serde_json::json!({
        "fiscal_number": summary.fiscal_number(),
        "session_id": hex_lower(session_id.as_bytes()),
        "outcome": outcome,
        "backlog_size_before": summary.backlog_size_before(),
        "advanced_to_ack": summary.advanced_to_ack(),
        "advanced_to_kvt1": summary.advanced_to_kvt1(),
        "advanced_via_lastchk_replay": summary.advanced_via_lastchk_replay(),
        // M3b W12 Commit 2 — per-counter breakdown for multi-reason
        // forensic payload.  Operator dashboards filter on these even
        // when `not_eligible_reason.kind` selects the
        // highest-precedence single blocker.
        "held_at_kvt1": summary.held_at_kvt1(),
        "held_at_sent": summary.held_at_sent(),
        "er_redrive_queued": summary.er_redrive_queued(),
        "per_doc_failures": per_doc_failures,
        "finalized": summary.finalized(),
    });
    if let Some(reason) = reason {
        payload["not_eligible_reason"] = not_eligible_reason_as_json(reason);
    }
    payload
}

/// Stable JSON encoding of [`NotEligibleReason`] for audit consumers.
fn not_eligible_reason_as_json(reason: &NotEligibleReason) -> serde_json::Value {
    match reason {
        NotEligibleReason::PerDocFailuresPresent { count } => serde_json::json!({
            "kind": "PerDocFailuresPresent",
            "count": count,
        }),
        NotEligibleReason::DocsHeldAtKvt1 { count } => serde_json::json!({
            "kind": "DocsHeldAtKvt1",
            "count": count,
        }),
        NotEligibleReason::DocsHeldAtSent { count } => serde_json::json!({
            "kind": "DocsHeldAtSent",
            "count": count,
        }),
        NotEligibleReason::DocsErRedriveQueued { count } => serde_json::json!({
            "kind": "DocsErRedriveQueued",
            "count": count,
        }),
        NotEligibleReason::DocsDeferredAtKvt1 { count } => serde_json::json!({
            "kind": "DocsDeferredAtKvt1",
            "count": count,
        }),
        NotEligibleReason::AckCountMismatch { expected, actual } => serde_json::json!({
            "kind": "AckCountMismatch",
            "expected": expected,
            "actual": actual,
        }),
    }
}

/// Emit `OFFLINE_DRAIN_DOC_FAILED` audit row.  Severity is always
/// `Warning` per spec §4 (operator dashboards filter by severity).
async fn emit_doc_failed(
    pool: &SqlitePool,
    id_hex: &str,
    payload: &serde_json::Value,
) -> Result<(), BootError> {
    audit_log::append(
        pool,
        AUDIT_ENTITY_DOC,
        id_hex,
        "OFFLINE_DRAIN_DOC_FAILED",
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await
    .map_err(BootError::Database)?;
    Ok(())
}

/// Map `RetryClass` (error_routing taxonomy) → `FailureClass` (C2
/// taxonomy).  The three wire-routing branches map 1:1; the remaining
/// four `RetryClass` variants (FnConfigError / WrapperBug / MacRecovery
/// / OperatorEscalation) project onto the closest C2 class.
fn failure_class_for_retry(retry: RetryClass) -> FailureClass {
    match retry {
        RetryClass::TerminalReject => FailureClass::WireRoutingTerminalReject,
        RetryClass::TransientRetry => FailureClass::WireRoutingTransientRetry,
        RetryClass::ProbeRequired => FailureClass::WireRoutingProbeRequired,
        // `-13` / `-14` ERROR_NOT_REGISTERED_RRO|SIGNER — semantic
        // authorization class.
        RetryClass::FnConfigError => FailureClass::Authorization,
        // Wrapper bug / Internal / NotFound on live / etc. — collapsed
        // into Internal for the drain audit taxonomy (operator can
        // grep the underlying `send_error_detail` for precision).
        RetryClass::WrapperBug => FailureClass::Internal,
        // MAC recovery surfacing during drain is rare (would require
        // a -12 on a drain doc); treat as Internal — operator triage
        // via the audit detail.
        RetryClass::MacRecovery => FailureClass::Internal,
        // -6 operator-recoverable.
        RetryClass::OperatorEscalation => FailureClass::Server,
        // Legacy-only B10 `-8` retry tag: reconciliation escalates it without
        // a re-drive, so report it as a server-side manual failure.
        RetryClass::DrainChainSettleRetry => FailureClass::Server,
    }
}

/// Map `StageSendError` (per-doc Err result) → `FailureClass`.  All
/// `StageSendError` variants are treated as per-doc failures —
/// sibling continues per spec §2.5 try-and-audit shim.
fn failure_class_for_send_err(err: &StageSendError) -> FailureClass {
    match err {
        // Both producer-side offline_fiscal_no defects (NULL vs <= 0) are the
        // same DRAIN disposition; the forensic split lives at the
        // StageSendError + audit layer (m3b W9a Round-2 LOW #1).
        StageSendError::OfflineFiscalNoMissing { .. }
        | StageSendError::OfflineFiscalNoNonPositive { .. }
        // B8-3: missing opaque DPS code is the same drain disposition as a
        // missing offline_fiscal_no — doc stays in OfflineLocalAck for
        // operator inspection; no wire, no orphan.
        | StageSendError::OfflineDpsCodeMissing { .. } => FailureClass::OfflineFiscalNoMissing,
        StageSendError::DocumentMissingForRecovery { .. } => FailureClass::NotFound,
        StageSendError::UnsupportedDocType { .. }
        | StageSendError::LndOutOfRangeI32 { .. }
        | StageSendError::TimestampConversion { .. }
        | StageSendError::SignedArtifactMissing { .. }
        | StageSendError::EmptyServerFiscalNo { .. }
        | StageSendError::PostWireCasFailed { .. }
        | StageSendError::MarkSubmissionAttemptedMissing { .. }
        | StageSendError::NodeStateMissingForBlock { .. }
        | StageSendError::MacRecoveryContextMissing { .. }
        | StageSendError::MacRecoveryArtifactMissing { .. }
        | StageSendError::FnConfigMissingForRecovery { .. }
        | StageSendError::MacRecoverySignFailed(_)
        | StageSendError::MacRecoverySnapshotReloadFailed(_)
        | StageSendError::SetServerFiscalNoMissing { .. }
        | StageSendError::TraceMissingAtComplete { .. }
        | StageSendError::Db(_)
        // STOP-O3-1 fix (v7): unreachable on the drain path — the drain sends
        // `OfflineLocalAck` docs (offline_fiscal_no=Some), while (v7) is scoped
        // to {Signed, ErrorRetryable} with offline_fiscal_no NULL.  Classified
        // Internal for exhaustiveness (a drain producing it would be a
        // structural anomaly).
        | StageSendError::OfflineDocRoutedOnline { .. }
        | StageSendError::Internal(_) => FailureClass::Internal,
    }
}

// ─── C6 amend2 (MED-C6-3): Eligible-arm integration tests ────────────
//
// Pre-W12 the C5 `apply_w12_confirmation` stub always returns
// `DeferredKvt1`, so the public `drain()` entry cannot naturally
// reach the Eligible arm.  These inline `#[cfg(test)]` tests
// construct a `DrainSummary` with `Acked` outcomes manually + call
// `commit_finalize_envelope` directly (crate-internal access) to
// prove the Eligible-arm CAS chain + audit emission contract pre-W12.
// W12 PR replaces these with full-flow integration tests once
// real Ack proof is constructible from drain.

#[cfg(test)]
mod eligible_arm_tests {
    use super::*;
    use crate::db::models::ids::OfflineSessionId;
    use crate::db::repositories::node_state::NodeStateRow;
    use crate::db::types::DbOfflineSessionId;

    const FN: &str = "1234567890";

    async fn fresh_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = crate::db::open_pool(&dir.path().join("c6_eligible.db"))
            .await
            .expect("open_pool runs migrations");
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
        (dir, pool)
    }

    /// A register on its way back online, bound like a real one (`profile_bindings::ensure`).
    async fn seed_node_state_going_online(pool: &sqlx::SqlitePool) -> NodeStateRow {
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd, \
                backend_profile_id, transport_profile_id) \
             VALUES (?, 'GOING_ONLINE', 'OPENED', 100, 'dps-prro', 'grpc-cabinet-test')",
        )
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        node_state::get(pool, FN).await.unwrap().unwrap()
    }

    async fn seed_draining_session(pool: &sqlx::SqlitePool) -> OfflineSessionId {
        let session_id = OfflineSessionId::new();
        sqlx::query(
            "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at, drained_at) \
             VALUES (?, ?, 'DRAINING', '2026-05-21T00:00:00Z', '2026-05-21T00:00:01Z')",
        )
        .bind(DbOfflineSessionId(session_id))
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        session_id
    }

    async fn audit_count(pool: &sqlx::SqlitePool, event_type: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
            .bind(event_type)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn audit_latest_payload(pool: &sqlx::SqlitePool, event_type: &str) -> serde_json::Value {
        let raw: String = sqlx::query_scalar(
            // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` —
            // globally unique and monotonic, so it is a total order on its own.
            "SELECT event_payload_json FROM audit_log \
             WHERE event_type = ? ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    async fn read_node_mode(pool: &sqlx::SqlitePool) -> String {
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn read_session_state(pool: &sqlx::SqlitePool, session_id: OfflineSessionId) -> String {
        sqlx::query_scalar("SELECT state FROM offline_sessions WHERE offline_session_id = ?")
            .bind(DbOfflineSessionId(session_id))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// MED-C6-3 (2026-05-21): Eligible-arm full contract.  Construct
    /// a DrainSummary with 2 Acked outcomes manually, call
    /// `commit_finalize_envelope` directly, assert:
    ///   - `node_state.mode` GoingOnline → Online
    ///   - `offline_session.state` Draining → Closed
    ///   - `OFFLINE_SESSION_CLOSED` audit emitted with W5 payload shape
    ///   - `OFFLINE_DRAIN_COMPLETED` audit emitted with `finalized=true`
    ///   - `summary.finalized() == true` post-helper
    #[tokio::test]
    async fn c6_eligible_arm_commits_mode_session_audits_and_finalizes_summary() {
        let (_d, pool) = fresh_pool().await;
        let ns = seed_node_state_going_online(&pool).await;
        let session_id = seed_draining_session(&pool).await;

        // Build a DrainSummary with 2 Acked outcomes → finalize_eligibility
        // returns Eligible.
        let mut summary = DrainSummary::new(FN.to_string(), 2);
        summary.record_doc_advanced(
            &W12ConfirmOutcome::Acked {
                server_fiscal_no: "DPS-A".into(),
            },
            false,
        );
        summary.record_doc_advanced(
            &W12ConfirmOutcome::Acked {
                server_fiscal_no: "DPS-B".into(),
            },
            false,
        );
        assert!(matches!(
            summary.finalize_eligibility(),
            FinalizeEligibility::Eligible
        ));

        commit_finalize_envelope(
            &pool,
            FN,
            session_id,
            &ns,
            &mut summary,
            FinalizeEntry::NormalEligible,
        )
        .await
        .expect("Eligible commit must succeed on properly-seeded fixture");

        // DB state.
        assert_eq!(read_node_mode(&pool).await, "ONLINE");
        assert_eq!(read_session_state(&pool, session_id).await, "CLOSED");

        // Audit emission.
        assert_eq!(audit_count(&pool, "OFFLINE_DRAIN_COMPLETED").await, 1);
        assert_eq!(audit_count(&pool, "OFFLINE_SESSION_CLOSED").await, 1);

        // OFFLINE_DRAIN_COMPLETED payload contract (MED-C6-1 fix).
        let completed = audit_latest_payload(&pool, "OFFLINE_DRAIN_COMPLETED").await;
        assert_eq!(completed["outcome"], "COMPLETED");
        assert_eq!(
            completed["finalized"], true,
            "MED-C6-1: COMPLETED audit MUST carry finalized=true"
        );
        assert_eq!(completed["advanced_to_ack"], 2);
        assert_eq!(completed["advanced_to_kvt1"], 0);
        assert_eq!(completed["backlog_size_before"], 2);
        assert_eq!(completed["per_doc_failures"].as_array().unwrap().len(), 0);

        // OFFLINE_SESSION_CLOSED payload contract (MED-C6-2 fix; W5 shape).
        let closed = audit_latest_payload(&pool, "OFFLINE_SESSION_CLOSED").await;
        assert_eq!(closed["from"], "DRAINING");
        assert_eq!(closed["to"], "CLOSED");
        assert!(
            closed["reason_abort"].is_null(),
            "W5 close payload: reason_abort=null on normal close"
        );
        let session_hex: String = session_id
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(closed["offline_session_id"], session_hex);

        // Summary state.
        assert!(
            summary.finalized(),
            "summary.mark_finalized() MUST set finalized=true after Eligible envelope commits"
        );
    }

    // ─── MED-W9B-1 (2026-05-21) — pending-drain shift closure ────────

    use crate::db::models::ids::ShiftId;
    use crate::db::types::DbShiftId;

    async fn seed_node_state_with_shift(
        pool: &sqlx::SqlitePool,
        mode: &str,
        shift_state: &str,
        shift_id: ShiftId,
    ) -> NodeStateRow {
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, current_shift_id, next_lnd) \
             VALUES (?, ?, ?, ?, 100)",
        )
        .bind(FN)
        .bind(mode)
        .bind(shift_state)
        .bind(DbShiftId(shift_id))
        .execute(pool)
        .await
        .unwrap();
        node_state::get(pool, FN).await.unwrap().unwrap()
    }

    async fn seed_shift_in_state(pool: &sqlx::SqlitePool, state: &str) -> ShiftId {
        let shift_id = ShiftId::new();
        sqlx::query(
            "INSERT INTO shifts(shift_id, fiscal_number, serial, state, \
                open_mode, cash_balance_kop, opened_by_cashier_id) \
             VALUES (?, ?, 1, ?, 'OFFLINE', 0, 'test-cashier')",
        )
        .bind(DbShiftId(shift_id))
        .bind(FN)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
        shift_id
    }

    /// Seed a CALL_STARTED delivery reservation (a `SENDING` doc + an active
    /// reservation) for FN so the S7-2 fence must fire.
    async fn seed_active_reservation(pool: &sqlx::SqlitePool) {
        use crate::db::models::ids::DocumentId;
        use crate::db::repositories::delivery_reservation::NewReservation;
        let doc = [0x33u8; 16];
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical) \
             VALUES (?, ?, ?, 5, 'SELL', 'SENDING', 'b1', 't1', 'ONLINE', \
                '2026-07-17T12:34:56Z', '{}', ?)",
        )
        .bind(&doc[..])
        .bind(&[0xCCu8; 16][..])
        .bind(FN)
        .bind(&[0u8; 32][..])
        .execute(pool)
        .await
        .unwrap();
        with_immediate(pool, move |tx| {
            Box::pin(async move {
                delivery_reservation::insert(
                    tx,
                    NewReservation {
                        reservation_id: [0x44; 16],
                        document_id: DocumentId::from_bytes(doc),
                        fiscal_number: FN.to_string(),
                        dps_protocol_id: "FSCO_ZZD".to_string(),
                        protocol_contract_version: 1,
                        capability_profile_version: None,
                        endpoint_config_revision: None,
                        envelope_hash: [0xAB; 32],
                    },
                )
                .await
                .map_err(Into::into)
            })
        })
        .await
        .unwrap();
        sqlx::query(
            "UPDATE delivery_reservation SET state='CALL_STARTED', \
             call_started_at='2026-07-17T00:00:00Z', authorized_generation=1 \
             WHERE reservation_id=?",
        )
        .bind(&[0x44u8; 16][..])
        .execute(pool)
        .await
        .unwrap();
    }

    /// S7-2 fence BITE — the direct END mint. With an active delivery reservation,
    /// `mint_session_end_prepared` MUST refuse: NO END doc, LND unchanged. Proves the
    /// fence fires BEFORE `allocate_next_lnd` + `insert_prepared_tx` (revert the guard
    /// → the END is minted, LND advances, and both assertions RED).
    #[tokio::test]
    async fn end_mint_refused_while_reservation_active_no_doc_no_lnd() {
        let (_dir, pool) = fresh_pool().await;
        seed_node_state_going_online(&pool).await; // next_lnd = 100
        let shift_id = seed_shift_in_state(&pool, "CLOSING_LOCAL_PENDING_DRAIN").await;
        seed_active_reservation(&pool).await;

        let res = mint_session_end_prepared(&pool, FN, OfflineSessionId::new(), shift_id).await;
        assert!(
            res.is_err(),
            "END mint MUST be refused while a delivery reservation is active (S7-2 fence)"
        );

        let end_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
        )
        .bind(FN)
        .bind(crate::db::models::enums::DocType::OfflineSessionEnd.as_str())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(end_count, 0, "no END doc minted when the fence refuses");

        let lnd: i64 =
            sqlx::query_scalar("SELECT next_lnd FROM node_state WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(lnd, 100, "LND must not advance when the fence refuses");
    }

    /// Rehearsal 2026-12-15 — the END is stamped with the register's own backend / transport
    /// (from `node_state`, as the BEGIN and every other document are), never the test labels
    /// `b` / `t` it used to carry.
    #[tokio::test]
    async fn end_mint_carries_the_register_s_own_profile_ids() {
        let (_dir, pool) = fresh_pool().await;
        seed_node_state_going_online(&pool).await;
        let shift_id = seed_shift_in_state(&pool, "CLOSING_LOCAL_PENDING_DRAIN").await;

        mint_session_end_prepared(&pool, FN, OfflineSessionId::new(), shift_id)
            .await
            .expect("the END is minted");

        let ids: (String, String) = sqlx::query_as(
            "SELECT backend_profile_id, transport_profile_id FROM fiscal_documents \
             WHERE fiscal_number = ? AND doc_type = ?",
        )
        .bind(FN)
        .bind(crate::db::models::enums::DocType::OfflineSessionEnd.as_str())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            ids,
            ("dps-prro".to_string(), "grpc-cabinet-test".to_string())
        );
    }

    /// A register with no binding in `node_state` (not reachable in production: its BEGIN would
    /// have been refused) takes the binding its newest document carries — never a label.
    #[tokio::test]
    async fn end_mint_of_an_unbound_register_takes_its_newest_document_s_profile_ids() {
        let (_dir, pool) = fresh_pool().await;
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd) \
             VALUES (?, 'GOING_ONLINE', 'OPENED', 100)",
        )
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
        for (lnd, backend, transport) in [
            (5, "old-backend", "old-transport"),
            (6, "dps-prro", "grpc-cabinet-test"),
        ] {
            sqlx::query(
                "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, \
                    doc_type, state, backend_profile_id, transport_profile_id, fs_mode, \
                    business_ts, payload_json, payload_sha256_canonical) \
                 VALUES (?, ?, ?, ?, 'SELL', 'CANCELLED', ?, ?, 'ONLINE', \
                    '2026-12-15T12:00:00Z', '{}', ?)",
            )
            .bind(&[lnd as u8; 16][..])
            .bind(&[lnd as u8 + 0x40; 16][..])
            .bind(FN)
            .bind(lnd)
            .bind(backend)
            .bind(transport)
            .bind(&[0u8; 32][..])
            .execute(&pool)
            .await
            .unwrap();
        }
        let shift_id = seed_shift_in_state(&pool, "CLOSING_LOCAL_PENDING_DRAIN").await;

        mint_session_end_prepared(&pool, FN, OfflineSessionId::new(), shift_id)
            .await
            .expect("the END is minted");

        let ids: (String, String) = sqlx::query_as(
            "SELECT backend_profile_id, transport_profile_id FROM fiscal_documents \
             WHERE fiscal_number = ? AND doc_type = ?",
        )
        .bind(FN)
        .bind(crate::db::models::enums::DocType::OfflineSessionEnd.as_str())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            ids,
            ("dps-prro".to_string(), "grpc-cabinet-test".to_string())
        );
    }

    /// A register with no binding in `node_state` and no document at all gets no END: refused
    /// before the lnd is allocated — no doc, LND unchanged.
    #[tokio::test]
    async fn end_mint_refused_for_an_unbound_register_no_doc_no_lnd() {
        let (_dir, pool) = fresh_pool().await;
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd) \
             VALUES (?, 'GOING_ONLINE', 'OPENED', 100)",
        )
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
        let shift_id = seed_shift_in_state(&pool, "CLOSING_LOCAL_PENDING_DRAIN").await;

        let res = mint_session_end_prepared(&pool, FN, OfflineSessionId::new(), shift_id).await;
        assert!(res.is_err(), "an unbound register gets no END");

        let end_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
        )
        .bind(FN)
        .bind(crate::db::models::enums::DocType::OfflineSessionEnd.as_str())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(end_count, 0, "no END doc minted");
        let lnd: i64 =
            sqlx::query_scalar("SELECT next_lnd FROM node_state WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(lnd, 100, "LND must not advance");
    }

    async fn read_shift_state(pool: &sqlx::SqlitePool, shift_id: ShiftId) -> String {
        sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
            .bind(DbShiftId(shift_id))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn read_node_shift_state(pool: &sqlx::SqlitePool) -> String {
        sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn ack_summary_2() -> DrainSummary {
        let mut summary = DrainSummary::new(FN.to_string(), 2);
        summary.record_doc_advanced(
            &W12ConfirmOutcome::Acked {
                server_fiscal_no: "DPS-A".into(),
            },
            false,
        );
        summary.record_doc_advanced(
            &W12ConfirmOutcome::Acked {
                server_fiscal_no: "DPS-B".into(),
            },
            false,
        );
        summary
    }

    /// MED-W9B-1: shift in `OpenedLocalPendingDrain` at finalize time
    /// → drain transitions `OpenedLocalPendingDrain → Opened` (edge 5)
    /// + mirrors `node_state.shift_state` in the same envelope.
    #[tokio::test]
    async fn c6_finalize_closes_opened_local_pending_drain_ladder_to_opened() {
        let (_d, pool) = fresh_pool().await;
        let shift_id = seed_shift_in_state(&pool, "OPENED_LOCAL_PENDING_DRAIN").await;
        let ns = seed_node_state_with_shift(
            &pool,
            "GOING_ONLINE",
            "OPENED_LOCAL_PENDING_DRAIN",
            shift_id,
        )
        .await;
        let session_id = seed_draining_session(&pool).await;
        let mut summary = ack_summary_2();

        commit_finalize_envelope(
            &pool,
            FN,
            session_id,
            &ns,
            &mut summary,
            FinalizeEntry::NormalEligible,
        )
        .await
        .expect("Eligible commit on pending-drain shift must succeed");

        // Mode + session + shift + node_state mirror all finalized.
        assert_eq!(read_node_mode(&pool).await, "ONLINE");
        assert_eq!(read_session_state(&pool, session_id).await, "CLOSED");
        assert_eq!(read_shift_state(&pool, shift_id).await, "OPENED");
        assert_eq!(
            read_node_shift_state(&pool).await,
            "OPENED",
            "node_state.shift_state MUST mirror shifts.state per §5 invariant"
        );

        // Audit chain.
        assert_eq!(audit_count(&pool, "OFFLINE_DRAIN_COMPLETED").await, 1);
        assert_eq!(audit_count(&pool, "OFFLINE_SESSION_CLOSED").await, 1);

        assert!(summary.finalized());
    }

    /// MED-W9B-1: shift in `ClosingLocalPendingDrain` at finalize time
    /// → drain transitions `ClosingLocalPendingDrain → Closed`
    /// (edge 13) + mirrors `node_state.shift_state`.  Pre-W12 the
    /// close-drain predicate is enforced via the C2
    /// `finalize_eligibility` gate (Eligible only when every drain
    /// doc returned Acked — Z_REPORT included).
    #[tokio::test]
    async fn c6_finalize_closes_closing_local_pending_drain_ladder_to_closed() {
        let (_d, pool) = fresh_pool().await;
        let shift_id = seed_shift_in_state(&pool, "CLOSING_LOCAL_PENDING_DRAIN").await;
        let ns = seed_node_state_with_shift(
            &pool,
            "GOING_ONLINE",
            "CLOSING_LOCAL_PENDING_DRAIN",
            shift_id,
        )
        .await;
        let session_id = seed_draining_session(&pool).await;
        let mut summary = ack_summary_2();

        commit_finalize_envelope(
            &pool,
            FN,
            session_id,
            &ns,
            &mut summary,
            FinalizeEntry::NormalEligible,
        )
        .await
        .expect("Eligible commit on closing-pending-drain shift must succeed");

        assert_eq!(read_node_mode(&pool).await, "ONLINE");
        assert_eq!(read_session_state(&pool, session_id).await, "CLOSED");
        assert_eq!(read_shift_state(&pool, shift_id).await, "CLOSED");
        assert_eq!(
            read_node_shift_state(&pool).await,
            "CLOSED",
            "node_state.shift_state MUST mirror shifts.state"
        );

        assert_eq!(audit_count(&pool, "OFFLINE_DRAIN_COMPLETED").await, 1);
        assert_eq!(audit_count(&pool, "OFFLINE_SESSION_CLOSED").await, 1);

        assert!(summary.finalized());
    }
}

// ─── M3b W12 Commit 2: HoldFnDrain control surface tests ─────────────
//
// Synthetic tests for the projection-aware DrainSummary +
// FinalizeEligibility surface added in Commit 2.  No drain-loop
// integration here — full helper wiring + drain dispatcher rewires
// land in Commits 4 / 5 / 5b with their own integration tests.

#[cfg(test)]
mod w12_control_surface_tests {
    use super::*;
    use crate::db::models::ids::{DocumentId, OfflineSessionId};

    const FN: &str = "1234567890";

    fn doc() -> DocumentId {
        DocumentId::new()
    }

    fn summary_with_size(backlog_size: usize) -> DrainSummary {
        DrainSummary::new(FN.to_string(), backlog_size)
    }

    // ─── Counter increment per recording method ──────────────────────

    #[test]
    fn record_doc_held_at_kvt1_increments_counter() {
        let mut s = summary_with_size(3);
        assert_eq!(s.held_at_kvt1(), 0);
        s.record_doc_held_at_kvt1(doc(), "wire_routing_probe_required".into());
        assert_eq!(s.held_at_kvt1(), 1);
        assert_eq!(s.held_at_sent(), 0);
        assert_eq!(s.er_redrive_queued(), 0);
    }

    #[test]
    fn record_doc_held_at_sent_increments_counter() {
        let mut s = summary_with_size(3);
        s.record_doc_held_at_sent(doc(), "transport".into());
        assert_eq!(s.held_at_sent(), 1);
        assert_eq!(s.held_at_kvt1(), 0);
        assert_eq!(s.er_redrive_queued(), 0);
    }

    #[test]
    fn record_doc_er_redrive_queued_increments_counter() {
        let mut s = summary_with_size(3);
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());
        assert_eq!(s.er_redrive_queued(), 1);
        assert_eq!(s.held_at_kvt1(), 0);
        assert_eq!(s.held_at_sent(), 0);
    }

    // ─── finalize_eligibility per single W12 counter ─────────────────

    #[test]
    fn held_at_kvt1_blocks_finalize_with_docs_held_at_kvt1() {
        let mut s = summary_with_size(1);
        s.record_doc_held_at_kvt1(doc(), "transport".into());
        match s.finalize_eligibility() {
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsHeldAtKvt1 { count },
            } => assert_eq!(count, 1),
            other => panic!("expected DocsHeldAtKvt1, got {other:?}"),
        }
    }

    #[test]
    fn held_at_sent_blocks_finalize_with_docs_held_at_sent() {
        let mut s = summary_with_size(1);
        s.record_doc_held_at_sent(doc(), "transport".into());
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsHeldAtSent { count: 1 },
            }
        ));
    }

    #[test]
    fn er_redrive_queued_blocks_finalize_with_docs_er_redrive_queued() {
        let mut s = summary_with_size(1);
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsErRedriveQueued { count: 1 },
            }
        ));
    }

    // ─── Precedence ──────────────────────────────────────────────────

    #[test]
    fn per_doc_failure_takes_precedence_over_w12_counters() {
        let mut s = summary_with_size(3);
        s.record_doc_failure(doc(), "transport".into());
        s.record_doc_held_at_kvt1(doc(), "transport".into());
        s.record_doc_held_at_sent(doc(), "transport".into());
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::PerDocFailuresPresent { count: 1 },
            }
        ));
    }

    #[test]
    fn held_at_kvt1_takes_precedence_over_held_at_sent_and_er_redrive() {
        let mut s = summary_with_size(3);
        s.record_doc_held_at_kvt1(doc(), "transport".into());
        s.record_doc_held_at_sent(doc(), "transport".into());
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsHeldAtKvt1 { count: 1 },
            }
        ));
    }

    #[test]
    fn held_at_sent_takes_precedence_over_er_redrive_queued() {
        let mut s = summary_with_size(2);
        s.record_doc_held_at_sent(doc(), "transport".into());
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsHeldAtSent { count: 1 },
            }
        ));
    }

    #[test]
    fn w12_counters_take_precedence_over_legacy_deferred_at_kvt1() {
        // Synthetic: simulate one legacy DeferredKvt1 (via
        // record_doc_advanced) plus one W12 ErRedriveQueued.  Precedence
        // says W12 counters block before the legacy stub counter.
        let mut s = summary_with_size(2);
        s.record_doc_advanced(
            &W12ConfirmOutcome::DeferredKvt1,
            /* via_lastchk_replay */ false,
        );
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::NotEligible {
                reason: NotEligibleReason::DocsErRedriveQueued { count: 1 },
            }
        ));
    }

    // ─── Eligible only with ALL counters zero + Acked == backlog ─────

    #[test]
    fn eligible_only_when_all_w12_counters_zero_and_acked_complete() {
        let mut s = summary_with_size(1);
        s.record_doc_advanced(
            &W12ConfirmOutcome::Acked {
                server_fiscal_no: "FN-001".into(),
            },
            false,
        );
        assert_eq!(s.held_at_kvt1(), 0);
        assert_eq!(s.held_at_sent(), 0);
        assert_eq!(s.er_redrive_queued(), 0);
        assert_eq!(s.advanced_to_ack(), 1);
        assert_eq!(s.advanced_to_kvt1(), 0);
        assert!(matches!(
            s.finalize_eligibility(),
            FinalizeEligibility::Eligible
        ));
    }

    // ─── Multi-reason payload in OFFLINE_DRAIN_PARTIAL ───────────────

    #[test]
    fn build_finalize_payload_includes_all_three_w12_counters() {
        let mut s = summary_with_size(3);
        s.record_doc_held_at_kvt1(doc(), "transport".into());
        s.record_doc_held_at_sent(doc(), "transport".into());
        s.record_doc_er_redrive_queued(doc(), "sent_not_found_downgrade".into());

        let reason = NotEligibleReason::DocsHeldAtKvt1 { count: 1 };
        let session_id = OfflineSessionId::new();
        let payload = build_finalize_payload(&s, session_id, "PARTIAL", Some(&reason));

        // Multi-reason breakdown: all three W12 counters are present
        // as separate JSON keys regardless of which one was selected
        // for `not_eligible_reason.kind` (precedence picks one;
        // payload carries all for forensic dashboards).
        assert_eq!(payload["held_at_kvt1"], 1);
        assert_eq!(payload["held_at_sent"], 1);
        assert_eq!(payload["er_redrive_queued"], 1);
        // not_eligible_reason carries the highest-precedence single
        // blocker.
        assert_eq!(payload["not_eligible_reason"]["kind"], "DocsHeldAtKvt1");
        assert_eq!(payload["not_eligible_reason"]["count"], 1);
    }

    // ─── not_eligible_reason_as_json: all three new variants ─────────

    #[test]
    fn not_eligible_reason_as_json_docs_held_at_kvt1() {
        let j = not_eligible_reason_as_json(&NotEligibleReason::DocsHeldAtKvt1 { count: 7 });
        assert_eq!(j["kind"], "DocsHeldAtKvt1");
        assert_eq!(j["count"], 7);
    }

    #[test]
    fn not_eligible_reason_as_json_docs_held_at_sent() {
        let j = not_eligible_reason_as_json(&NotEligibleReason::DocsHeldAtSent { count: 3 });
        assert_eq!(j["kind"], "DocsHeldAtSent");
        assert_eq!(j["count"], 3);
    }

    #[test]
    fn not_eligible_reason_as_json_docs_er_redrive_queued() {
        let j = not_eligible_reason_as_json(&NotEligibleReason::DocsErRedriveQueued { count: 2 });
        assert_eq!(j["kind"], "DocsErRedriveQueued");
        assert_eq!(j["count"], 2);
    }

    // ─── HoldFnDrain variant + HoldFnDrainProjection compile-time ────

    #[test]
    fn hold_fn_drain_variant_constructible_per_projection() {
        let v_kvt1 = DocVerdict::HoldFnDrain {
            class: FailureClass::WireRoutingProbeRequired,
            projection: HoldFnDrainProjection::HeldAtKvt1,
            consecutive_holds: 0,
            unanswered: false,
        };
        let v_sent = DocVerdict::HoldFnDrain {
            class: FailureClass::Transport,
            projection: HoldFnDrainProjection::HeldAtSent,
            consecutive_holds: 0,
            unanswered: true,
        };
        let v_er = DocVerdict::HoldFnDrain {
            class: FailureClass::BudgetExhausted,
            projection: HoldFnDrainProjection::ErRedriveQueued,
            consecutive_holds: 0,
            unanswered: false,
        };
        // Construction does not panic; pattern-match arms are
        // structurally distinguishable.
        for v in [v_kvt1, v_sent, v_er] {
            match v {
                DocVerdict::HoldFnDrain { projection, .. } => {
                    let _ = projection; // exhaustive arm reachable
                }
                DocVerdict::Advanced
                | DocVerdict::AdvancedOverLostRequest
                | DocVerdict::Failed { .. }
                | DocVerdict::SupersededHeld
                | DocVerdict::AnswerBehindHeld { .. } => {
                    panic!("unexpected non-HoldFnDrain variant")
                }
            }
        }
    }
}

// ─── Design "a new shift during a long outage", slice 3: detached shifts ─────
//
// CRAFTED ledgers (rows inserted by hand, the private seams called directly) for what the write
// path cannot reach once the drain's guard and the escalation hold: a finalize over a detached
// shift it may not close, the escalation's early returns and its atomicity across the shift
// boundary. The flows through the real write path: `tests/shift_detached_drain.rs`.

#[cfg(test)]
mod detached_shift_tests {
    use super::*;
    use crate::db::models::ids::OfflineSessionId;
    use crate::db::repositories::node_state::NodeStateRow;
    use crate::db::types::{DbOfflineSessionId, DbShiftId};

    const FN: &str = "1234567891";
    const EV: &str = "TEST_ESCALATE_MANUAL";
    const EV_NO: &str = "TEST_ESCALATE_NO_SHIFT";

    async fn fresh_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = crate::db::open_pool(&dir.path().join("detached.db"))
            .await
            .expect("open_pool runs migrations");
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
        (dir, pool)
    }

    /// A shift row of FN in `state`, its stored cash `cash_kop` (the opening while not closed).
    async fn seed_shift(pool: &sqlx::SqlitePool, state: &str, cash_kop: i64) -> ShiftId {
        let shift_id = ShiftId::new();
        sqlx::query(
            "INSERT INTO shifts(shift_id, fiscal_number, serial, state, \
                open_mode, cash_balance_kop, opened_by_cashier_id) \
             VALUES (?, ?, 1, ?, 'OFFLINE', ?, 'test-cashier')",
        )
        .bind(DbShiftId(shift_id))
        .bind(FN)
        .bind(state)
        .bind(cash_kop)
        .execute(pool)
        .await
        .unwrap();
        shift_id
    }

    async fn seed_node(
        pool: &sqlx::SqlitePool,
        mode: &str,
        shift_state: &str,
        current: Option<ShiftId>,
    ) -> NodeStateRow {
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, current_shift_id, next_lnd) \
             VALUES (?, ?, ?, ?, 100)",
        )
        .bind(FN)
        .bind(mode)
        .bind(shift_state)
        .bind(current.map(DbShiftId))
        .execute(pool)
        .await
        .unwrap();
        node(pool).await
    }

    async fn node(pool: &sqlx::SqlitePool) -> NodeStateRow {
        node_state::get(pool, FN).await.unwrap().unwrap()
    }

    async fn seed_session(pool: &sqlx::SqlitePool) -> OfflineSessionId {
        let session_id = OfflineSessionId::new();
        sqlx::query(
            "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at, \
                drained_at) \
             VALUES (?, ?, 'DRAINING', '2026-12-21T00:00:00Z', '2026-12-21T00:00:01Z')",
        )
        .bind(DbOfflineSessionId(session_id))
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        session_id
    }

    /// A closing document (`doc_type`) of `shift` in `state` ([`RULED_OUT`] — in manual
    /// reconciliation with the ruling's mark), outside any offline session.
    async fn seed_closing_doc(
        pool: &sqlx::SqlitePool,
        lnd: i64,
        shift: ShiftId,
        doc_type: &str,
        state: &str,
    ) {
        let (state, mark) = if state == RULED_OUT {
            (
                "REQUIRES_MANUAL_RECONCILIATION",
                Some("2026-12-21T00:00:02Z"),
            )
        } else {
            (state, None)
        };
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical, shift_id, chain_superseded_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'b1', 't1', 'OFFLINE', '2026-12-21T00:00:00Z', '{}', ?, ?, ?)",
        )
        .bind(DocumentId::new().as_bytes().to_vec())
        .bind(DocumentId::new().as_bytes().to_vec())
        .bind(FN)
        .bind(lnd)
        .bind(doc_type)
        .bind(state)
        .bind(vec![0u8; 32])
        .bind(DbShiftId(shift))
        .bind(mark)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn shift_state(pool: &sqlx::SqlitePool, id: ShiftId) -> String {
        sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
            .bind(DbShiftId(id))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn session_state(pool: &sqlx::SqlitePool, id: OfflineSessionId) -> String {
        sqlx::query_scalar("SELECT state FROM offline_sessions WHERE offline_session_id = ?")
            .bind(DbOfflineSessionId(id))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Every audit row: `(event_type, entity_id)`, oldest first.
    async fn audit(pool: &sqlx::SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT event_type, entity_id FROM audit_log ORDER BY audit_id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn payload_of(pool: &sqlx::SqlitePool, event: &str) -> serde_json::Value {
        let raw: String = sqlx::query_scalar(
            // ordering-justified: `audit_id` is the AUTOINCREMENT primary key — a total order.
            "SELECT event_payload_json FROM audit_log WHERE event_type = ? \
             ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(event)
        .fetch_one(pool)
        .await
        .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn hex(id: ShiftId) -> String {
        hex_lower(id.as_bytes())
    }

    fn acked(n: usize) -> DrainSummary {
        let mut summary = DrainSummary::new(FN.to_string(), n);
        for i in 0..n {
            summary.record_doc_advanced(
                &W12ConfirmOutcome::Acked {
                    server_fiscal_no: format!("DPS-{i}"),
                },
                false,
            );
        }
        summary
    }

    async fn escalate(pool: &sqlx::SqlitePool) -> Result<EscalationOutcome, BootError> {
        let ns = node(pool).await;
        escalate_fn_to_manual_recon(
            pool,
            FN,
            &ns,
            DocumentId::from_bytes([0x42; 16]),
            "test_class",
            3,
            EV,
            EV_NO,
        )
        .await
    }

    // ── the finalize ──

    /// A register GOING_ONLINE with a draining session; the current shift 2
    /// `OPENED_LOCAL_PENDING_DRAIN`; a detached shift 1 in `detached_state` whose closing
    /// documents are `closing` (`(doc_type, state)`).
    async fn finalize_fixture(
        pool: &sqlx::SqlitePool,
        detached_state: &str,
        closing: &[(&str, &str)],
    ) -> (NodeStateRow, OfflineSessionId, ShiftId, ShiftId) {
        let first = seed_shift(pool, detached_state, 700).await;
        for (i, (doc_type, state)) in closing.iter().enumerate() {
            seed_closing_doc(pool, 10 + i as i64, first, doc_type, state).await;
        }
        let second = seed_shift(pool, "OPENED_LOCAL_PENDING_DRAIN", 700).await;
        let ns = seed_node(
            pool,
            "GOING_ONLINE",
            "OPENED_LOCAL_PENDING_DRAIN",
            Some(second),
        )
        .await;
        let session = seed_session(pool).await;
        (ns, session, first, second)
    }

    /// A closing document a person ruled "not accepted": the state and the ruling's mark.
    const RULED_OUT: &str = "ruled out";

    /// A finalize that must fail: nothing is changed — the session DRAINING, the node
    /// GOING_ONLINE, no shift moved — and the answer is `Internal` naming why; the refusal's own
    /// row is the only one written.
    async fn assert_finalize_refused(
        detached_state: &str,
        closing: &[(&str, &str)],
        expected: &str,
    ) {
        let (_dir, pool) = fresh_pool().await;
        let (ns, session, first, second) = finalize_fixture(&pool, detached_state, closing).await;
        let mut summary = acked(1);
        let err = commit_finalize_envelope(
            &pool,
            FN,
            session,
            &ns,
            &mut summary,
            FinalizeEntry::NormalEligible,
        )
        .await
        .expect_err("the finalize must refuse");
        match &err {
            BootError::Internal(msg) => assert!(msg.contains(expected), "{msg}"),
            other => panic!("expected Internal, got {other:?}"),
        }
        assert_eq!(session_state(&pool, session).await, "DRAINING");
        assert_eq!(node(&pool).await.mode, NodeMode::GoingOnline);
        assert_eq!(
            node(&pool).await.shift_state,
            ShiftState::OpenedLocalPendingDrain
        );
        assert_eq!(shift_state(&pool, first).await, detached_state);
        assert_eq!(
            shift_state(&pool, second).await,
            "OPENED_LOCAL_PENDING_DRAIN"
        );
        assert_eq!(
            audit(&pool).await,
            [(FINALIZE_REFUSED_EVENT.to_string(), FN.to_string())]
        );
        let row = payload_of(&pool, FINALIZE_REFUSED_EVENT).await;
        assert_eq!(row["session_id"], hex_lower(session.as_bytes()), "{row}");
        assert_eq!(row["detached_shift_id"], hex(first), "{row}");
        let live: Vec<&str> = (closing.iter())
            .map(|(_, state)| *state)
            .filter(|state| !matches!(*state, "CANCELLED" | "ABORTED" | "REJECTED" | RULED_OUT))
            .collect();
        assert_eq!(row["closing_documents"], serde_json::json!(live), "{row}");
        assert!(row["why"].as_str().unwrap().contains(expected), "{row}");
        assert!(!summary.finalized());
    }

    /// A detached shift in manual reconciliation beside a current shift that is not, at a
    /// finalize: a contradiction — refused (the state check, before the CAS of the move).
    #[tokio::test]
    async fn a_finalize_over_a_detached_shift_in_manual_reconciliation_fails_and_changes_nothing() {
        assert_finalize_refused(
            "REQUIRES_MANUAL_RECONCILIATION",
            &[("Z_REPORT", "ACK")],
            "is REQUIRES_MANUAL_RECONCILIATION, not CLOSING_LOCAL_PENDING_DRAIN",
        )
        .await;
    }

    /// "Closed" means the tax service has the Z: a detached shift whose Z is not `ACK`, has no
    /// live Z, or has two live closing documents is not closed — the whole finalize refused. A Z in
    /// manual reconciliation nobody ruled on is live: the tax service may have it.
    #[tokio::test]
    async fn a_finalize_over_a_detached_shift_whose_z_is_not_one_ack_fails_and_changes_nothing() {
        let not_exactly_one_ack = "not exactly one ACK";
        for closing in [
            &[("Z_REPORT", "OFFLINE_LOCAL_ACK")][..],
            &[("Z_REPORT", "SENT")][..],
            &[][..],
            &[("Z_REPORT", "CANCELLED")][..],
            &[("Z_REPORT", "ACK"), ("SHIFT_CLOSE", "ACK")][..],
            &[("Z_REPORT", RULED_OUT)][..],
            &[("Z_REPORT", "REQUIRES_MANUAL_RECONCILIATION")][..],
            &[
                ("Z_REPORT", "REQUIRES_MANUAL_RECONCILIATION"),
                ("Z_REPORT", "ACK"),
            ][..],
        ] {
            assert_finalize_refused("CLOSING_LOCAL_PENDING_DRAIN", closing, not_exactly_one_ack)
                .await;
        }
    }

    /// The refusal is recorded once per session and reason: ten ticks over a detached shift whose
    /// only closing document waits for a person write one row; the reason changed, one more; the
    /// first reason again, none.
    #[tokio::test]
    async fn a_refused_finalize_is_recorded_once_per_reason() {
        let (_dir, pool) = fresh_pool().await;
        let (ns, session, first, _) = finalize_fixture(
            &pool,
            "CLOSING_LOCAL_PENDING_DRAIN",
            &[("Z_REPORT", "REQUIRES_MANUAL_RECONCILIATION")],
        )
        .await;
        for (state, rows) in [
            ("REQUIRES_MANUAL_RECONCILIATION", 1),
            ("SENT", 2),
            ("REQUIRES_MANUAL_RECONCILIATION", 2),
        ] {
            sqlx::query("UPDATE fiscal_documents SET state = ? WHERE shift_id = ?")
                .bind(state)
                .bind(DbShiftId(first))
                .execute(&pool)
                .await
                .unwrap();
            for tick in 1..=10 {
                let ran = commit_finalize_envelope(
                    &pool,
                    FN,
                    session,
                    &ns,
                    &mut acked(1),
                    FinalizeEntry::NormalEligible,
                )
                .await;
                assert!(ran.is_err(), "{state}, tick {tick}");
                assert_eq!(audit(&pool).await.len(), rows, "{state}, tick {tick}");
            }
        }
        let severities: Vec<String> = sqlx::query_scalar("SELECT severity FROM audit_log")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(severities, ["ERROR", "ERROR"]);
        let newest = payload_of(&pool, FINALIZE_REFUSED_EVENT).await;
        assert_eq!(newest["closing_documents"], serde_json::json!(["SENT"]));
    }

    /// Every entry of the finalize closes a detached shift whose one live Z is `ACK` (a dead Z
    /// beside it — cancelled, or ruled "not accepted" — does not count): edge 13 with its closing
    /// drawer stored, the id named in the entry's completion row, the current shift's own edge as
    /// before.
    #[tokio::test]
    async fn every_finalize_entry_closes_a_detached_shift_whose_z_is_ack() {
        for (entry, dead) in [
            (FinalizeEntry::NormalEligible, "CANCELLED"),
            (FinalizeEntry::CrashRecovery, "CANCELLED"),
            (FinalizeEntry::EmptySession, "CANCELLED"),
            (FinalizeEntry::NormalEligible, RULED_OUT),
            (FinalizeEntry::CrashRecovery, RULED_OUT),
        ] {
            let (_dir, pool) = fresh_pool().await;
            let (ns, session, first, second) = finalize_fixture(
                &pool,
                "CLOSING_LOCAL_PENDING_DRAIN",
                &[("Z_REPORT", dead), ("Z_REPORT", "ACK")],
            )
            .await;
            let mut summary = acked(if matches!(entry, FinalizeEntry::NormalEligible) {
                1
            } else {
                0
            });
            commit_finalize_envelope(&pool, FN, session, &ns, &mut summary, entry)
                .await
                .unwrap_or_else(|e| panic!("{entry:?}: {e:?}"));
            assert_eq!(shift_state(&pool, first).await, "CLOSED", "{entry:?}");
            let drawer: i64 =
                sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
                    .bind(DbShiftId(first))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(drawer, 700, "{entry:?}: its opening, no cash document");
            let current_after = if matches!(entry, FinalizeEntry::EmptySession) {
                "OPENED_LOCAL_PENDING_DRAIN"
            } else {
                "OPENED"
            };
            assert_eq!(shift_state(&pool, second).await, current_after, "{entry:?}");
            assert_eq!(session_state(&pool, session).await, "CLOSED", "{entry:?}");
            let row = payload_of(&pool, entry.audit_event_name()).await;
            assert_eq!(
                row["detached_shifts_closed"],
                serde_json::json!([hex(first)]),
                "{entry:?}: {row}"
            );
        }
    }

    /// No detached shift: the completion row is exactly what it always was — no
    /// `detached_shifts_closed` key at all — and the finalize writes its two rows only.
    #[tokio::test]
    async fn a_finalize_without_a_detached_shift_writes_the_completion_row_as_before() {
        let (_dir, pool) = fresh_pool().await;
        let current = seed_shift(&pool, "OPENED_LOCAL_PENDING_DRAIN", 0).await;
        let ns = seed_node(
            &pool,
            "GOING_ONLINE",
            "OPENED_LOCAL_PENDING_DRAIN",
            Some(current),
        )
        .await;
        let session = seed_session(&pool).await;
        let mut summary = acked(2);
        commit_finalize_envelope(
            &pool,
            FN,
            session,
            &ns,
            &mut summary,
            FinalizeEntry::NormalEligible,
        )
        .await
        .unwrap();
        let row = payload_of(&pool, "OFFLINE_DRAIN_COMPLETED").await;
        let mut keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut expected = vec![
            "advanced_to_ack",
            "advanced_to_kvt1",
            "advanced_via_lastchk_replay",
            "backlog_size_before",
            "entry_reason",
            "er_redrive_queued",
            "finalized",
            "fiscal_number",
            "held_at_kvt1",
            "held_at_sent",
            "outcome",
            "per_doc_failures",
            "session_id",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected, "{row}");
        let events: Vec<String> = audit(&pool).await.into_iter().map(|(e, _)| e).collect();
        assert_eq!(
            events,
            vec!["OFFLINE_SESSION_CLOSED", "OFFLINE_DRAIN_COMPLETED"]
        );
        assert_eq!(shift_state(&pool, current).await, "OPENED");
    }

    /// The current shift `CLOSED`, nothing ruled out (a session of a BEGIN alone): completed over
    /// an END the tax service took — its confirmation may be missing —, refused with nothing
    /// written when the END was never made, or was made and not taken.
    #[tokio::test]
    async fn a_finalize_over_a_closed_shift_needs_an_end_the_tax_service_took() {
        for (end, taken) in [
            (None, false),
            (Some(("PREPARED", None)), false),
            (Some(("SENDING", None)), false),
            (Some(("SENT", Some("DPS-1"))), true),
            (Some(("ACK", Some("DPS-1"))), true),
        ] {
            for entry in [FinalizeEntry::NormalEligible, FinalizeEntry::CrashRecovery] {
                let (_dir, pool) = fresh_pool().await;
                let current = seed_shift(&pool, "CLOSED", 0).await;
                let ns = seed_node(&pool, "GOING_ONLINE", "CLOSED", Some(current)).await;
                let session = seed_session(&pool).await;
                if let Some((state, number)) = end {
                    sqlx::query(
                        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, \
                            lnd, doc_type, state, backend_profile_id, transport_profile_id, \
                            fs_mode, business_ts, payload_json, payload_sha256_canonical, \
                            shift_id, server_fiscal_no) \
                         VALUES (?, ?, ?, 20, 'OFFLINE_SESSION_END', ?, 'b1', 't1', 'ONLINE', \
                            '2026-12-21T00:00:00Z', '{}', ?, ?, ?)",
                    )
                    .bind(DocumentId::new().as_bytes().to_vec())
                    .bind(
                        session_end::first_request_id(FN, session)
                            .as_bytes()
                            .to_vec(),
                    )
                    .bind(FN)
                    .bind(state)
                    .bind(vec![0u8; 32])
                    .bind(DbShiftId(current))
                    .bind(number)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                let mut summary = acked(if matches!(entry, FinalizeEntry::NormalEligible) {
                    1
                } else {
                    0
                });
                let ran =
                    commit_finalize_envelope(&pool, FN, session, &ns, &mut summary, entry).await;
                assert_eq!(shift_state(&pool, current).await, "CLOSED");
                if taken {
                    ran.unwrap_or_else(|e| panic!("{end:?} {entry:?}: {e:?}"));
                    assert_eq!(session_state(&pool, session).await, "CLOSED");
                    assert_eq!(node(&pool).await.mode, NodeMode::Online);
                    let row = payload_of(&pool, entry.audit_event_name()).await;
                    assert_eq!(row["shift_to_confirm"], "none", "{row}");
                } else {
                    let err = ran.expect_err("the finalize must refuse");
                    assert!(
                        matches!(&err, BootError::Internal(m) if m.contains("shift_state CLOSED")),
                        "{end:?} {entry:?}: {err:?}"
                    );
                    assert_eq!(session_state(&pool, session).await, "DRAINING");
                    assert_eq!(node(&pool).await.mode, NodeMode::GoingOnline);
                    assert!(audit(&pool).await.is_empty());
                }
            }
        }
    }

    // ── the escalation ──

    /// The escalation moves every detached shift still closing with the current one, in its
    /// transaction: one Critical row per shift, the current one's first, then the detached ones
    /// oldest first. A second call finds nothing to move and writes nothing.
    #[tokio::test]
    async fn the_escalation_moves_every_detached_shift_with_the_current_one() {
        let (_dir, pool) = fresh_pool().await;
        let first = seed_shift(&pool, "CLOSING_LOCAL_PENDING_DRAIN", 0).await;
        let second = seed_shift(&pool, "CLOSING_LOCAL_PENDING_DRAIN", 0).await;
        let third = seed_shift(&pool, "OPENED_LOCAL_PENDING_DRAIN", 0).await;
        seed_node(
            &pool,
            "STOP_MODE",
            "OPENED_LOCAL_PENDING_DRAIN",
            Some(third),
        )
        .await;

        let outcome = escalate(&pool).await.unwrap();
        assert!(matches!(outcome, EscalationOutcome::Escalated));
        for id in [first, second, third] {
            assert_eq!(
                shift_state(&pool, id).await,
                "REQUIRES_MANUAL_RECONCILIATION"
            );
        }
        assert_eq!(
            node(&pool).await.shift_state,
            ShiftState::RequiresManualReconciliation
        );
        let rows = audit(&pool).await;
        assert_eq!(
            rows,
            vec![
                (EV.to_string(), hex(third)),
                (EV.to_string(), hex(first)),
                (EV.to_string(), hex(second)),
            ]
        );
        let detached_row = payload_of(&pool, EV).await;
        assert_eq!(detached_row["detached"], true, "{detached_row}");
        assert_eq!(detached_row["shift_id"], hex(second), "{detached_row}");

        let again = escalate(&pool).await.unwrap();
        assert!(matches!(again, EscalationOutcome::Escalated));
        assert_eq!(audit(&pool).await, rows, "a second call writes nothing");
    }

    /// Atomic across the shift boundary: when a detached shift's move fails, the current shift's
    /// move rolls back with it — no ledger where only one moved, no row written.
    #[tokio::test]
    async fn the_escalation_is_one_transaction_across_the_shift_boundary() {
        let (_dir, pool) = fresh_pool().await;
        let first = seed_shift(&pool, "CLOSING_LOCAL_PENDING_DRAIN", 0).await;
        let second = seed_shift(&pool, "OPENED_LOCAL_PENDING_DRAIN", 0).await;
        seed_node(
            &pool,
            "STOP_MODE",
            "OPENED_LOCAL_PENDING_DRAIN",
            Some(second),
        )
        .await;
        sqlx::raw_sql(&format!(
            "CREATE TRIGGER test_detached_move_fails BEFORE UPDATE OF state ON shifts \
             WHEN OLD.shift_id = X'{}' BEGIN SELECT RAISE(ABORT, 'test: the move fails'); END;",
            hex(first)
        ))
        .execute(&pool)
        .await
        .unwrap();

        let err = escalate(&pool).await;
        assert!(err.is_err(), "{:?}", err.map(|_| ()));
        assert_eq!(
            shift_state(&pool, second).await,
            "OPENED_LOCAL_PENDING_DRAIN"
        );
        assert_eq!(
            node(&pool).await.shift_state,
            ShiftState::OpenedLocalPendingDrain
        );
        assert_eq!(
            shift_state(&pool, first).await,
            "CLOSING_LOCAL_PENDING_DRAIN"
        );
        assert!(audit(&pool).await.is_empty(), "{:?}", audit(&pool).await);
    }

    /// Early return 1: the current shift already in manual reconciliation — the detached shift
    /// still closing is moved all the same, in a transaction of its own, with its row; the
    /// answer stays `Escalated`. Again: nothing.
    #[tokio::test]
    async fn with_the_current_shift_already_stopped_a_detached_shift_is_moved_all_the_same() {
        let (_dir, pool) = fresh_pool().await;
        let first = seed_shift(&pool, "CLOSING_LOCAL_PENDING_DRAIN", 0).await;
        let second = seed_shift(&pool, "REQUIRES_MANUAL_RECONCILIATION", 0).await;
        seed_node(
            &pool,
            "STOP_MODE",
            "REQUIRES_MANUAL_RECONCILIATION",
            Some(second),
        )
        .await;

        let outcome = escalate(&pool).await.unwrap();
        assert!(matches!(outcome, EscalationOutcome::Escalated));
        assert_eq!(
            shift_state(&pool, first).await,
            "REQUIRES_MANUAL_RECONCILIATION"
        );
        let rows = audit(&pool).await;
        assert_eq!(rows, vec![(EV.to_string(), hex(first))]);
        let again = escalate(&pool).await.unwrap();
        assert!(matches!(again, EscalationOutcome::Escalated));
        assert_eq!(audit(&pool).await, rows, "a second call writes nothing");
    }

    /// Early return 2: no escalatable current shift (a stale pointer on a closed shift, or none):
    /// the no-shift row as before, the detached shift still closing moved all the same with its
    /// row; the answer stays `NoEscalatableShift`.
    #[tokio::test]
    async fn with_no_escalatable_current_shift_a_detached_shift_is_moved_all_the_same() {
        for stale_pointer in [true, false] {
            let (_dir, pool) = fresh_pool().await;
            let first = seed_shift(&pool, "CLOSING_LOCAL_PENDING_DRAIN", 0).await;
            let current = if stale_pointer {
                Some(seed_shift(&pool, "CLOSED", 0).await)
            } else {
                None
            };
            seed_node(&pool, "STOP_MODE", "CLOSED", current).await;

            let outcome = escalate(&pool).await.unwrap();
            assert!(matches!(outcome, EscalationOutcome::NoEscalatableShift));
            assert_eq!(
                shift_state(&pool, first).await,
                "REQUIRES_MANUAL_RECONCILIATION"
            );
            if let Some(closed) = current {
                assert_eq!(shift_state(&pool, closed).await, "CLOSED");
            }
            let events: Vec<(String, String)> = audit(&pool).await;
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[0].0, EV_NO);
            assert_eq!(events[1], (EV.to_string(), hex(first)));
        }
    }

    /// No detached shift: the escalation writes exactly what it always wrote — one row for a
    /// moved current shift, none when it is already stopped, the no-shift row when it cannot be
    /// moved.
    #[tokio::test]
    async fn with_no_detached_shift_the_escalation_writes_what_it_always_wrote() {
        let (_dir, pool) = fresh_pool().await;
        let current = seed_shift(&pool, "OPENED_LOCAL_PENDING_DRAIN", 0).await;
        seed_node(
            &pool,
            "STOP_MODE",
            "OPENED_LOCAL_PENDING_DRAIN",
            Some(current),
        )
        .await;
        let moved = escalate(&pool).await.unwrap();
        assert!(matches!(moved, EscalationOutcome::Escalated));
        assert_eq!(audit(&pool).await, vec![(EV.to_string(), hex(current))]);
        let again = escalate(&pool).await.unwrap();
        assert!(matches!(again, EscalationOutcome::Escalated));
        assert_eq!(audit(&pool).await.len(), 1, "already stopped: nothing");

        let (_dir2, pool2) = fresh_pool().await;
        seed_node(&pool2, "STOP_MODE", "CLOSED", None).await;
        let outcome = escalate(&pool2).await.unwrap();
        assert!(matches!(outcome, EscalationOutcome::NoEscalatableShift));
        let events: Vec<String> = audit(&pool2).await.into_iter().map(|(e, _)| e).collect();
        assert_eq!(events, vec![EV_NO.to_string()]);
    }
}
