//! W9 boot reconciliation — per-FN dispatch + per-DocState helpers.
//!
//! Per design freeze §4 + §5.4:
//! - W9.2 (this slice) lands 3 per-DocState helpers + `MAX_BOOT_ATTEMPTS`
//!   constant + a stub `run_boot_reconciliation` returning `Ok(())`.
//! - W9.3 wires the 6-branch decision tree on top.
//!
//! All helpers wrap exactly ONE `with_immediate` envelope each (W3
//! single-writer invariant; no foreign IO inside).
//!
//! **M3b W1 — service-layer transition_with_audit helper.**
//! Pre-M3b, the boot-phase helpers issued raw `UPDATE fiscal_documents
//! SET state = '<X>' WHERE … AND state = '<Y>'` SQL directly inside
//! their `with_immediate` envelopes, bypassing
//! [`crate::db::repositories::fiscal_documents::transition_state`]
//! (which is tx-bound and whitelist-gated).  That left the whitelist
//! gate not running on boot-phase CAS, which the M3a-handoff §6.1
//! carry-forward called out as a structural drift hazard.
//!
//! W1 closes that gap by introducing a service-layer composition
//! helper, [`transition_with_audit`], that:
//!   1. delegates the CAS to the existing repository
//!      `fiscal_documents::transition_state` (whitelist still the
//!      single source of truth);
//!   2. writes the boot-phase audit row via [`audit_log::append_tx`]
//!      ONLY when the transition outcome is
//!      [`TransitionOutcome::Applied`] — `Conflict` / `NotFound` /
//!      `Forbidden` paths leave no audit trail.
//!
//! The 7 prior raw-CAS sites are refactored to compose this helper
//! (simple sites) or to use `fiscal_documents::transition_state`
//! directly (sites that need supplementary writes ordered between
//! CAS and audit — see `advance_sent_to_kvt1_from_probe`,
//! `cas_sent_to_manual_reconciliation_from_probe`,
//! `cas_sent_not_found_to_manual_from_probe`).  Repository layer is
//! unchanged: no new pub fn on `fiscal_documents`.

use sqlx::SqlitePool;

use crate::db::models::enums::{DocState, NodeMode, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, ShiftId};
use crate::db::repositories::fiscal_documents::{self, TransitionOutcome};
use crate::db::repositories::{audit_log, document_files, transport_trace};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::{DbDocumentId, DbProtocol, DbShiftId, DbShiftState};
use crate::services::shift::transition as shift_transition;
use crate::services::write_path::signer_guard::SignerCashierMismatch as Scm;
use crate::services::write_path::stage_send;
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::dto::CheckAck;
use sha2::{Digest, Sha256};

/// M3b W1 — service-layer transition + audit composition helper.
///
/// Drives a fiscal-document state transition via the repository
/// [`fiscal_documents::transition_state`] (which gates on the
/// `allowed_transition` whitelist — the single source of truth for
/// valid `(from, to)` pairs) and, **only when the transition is
/// `Applied`**, writes one `audit_log` row with the supplied
/// `event_type` + `severity` + payload built by the closure.
///
/// Operator review criteria (M3b W1, 2026-05-14):
///   - Helper must call existing `fiscal_documents::transition_state`,
///     so the whitelist stays a single source of truth.  ✓
///   - Audit row written ONLY on `TransitionOutcome::Applied`.  ✓
///   - `Conflict` / `NotFound` / `Forbidden` outcomes leave NO audit
///     row (caller observes outcome + decides what to do).  ✓
///   - Stays inside the caller's `with_immediate` envelope — no
///     network, no crypto, no extra DB transaction.  ✓
///
/// **Closure shape.**  `FnOnce() -> serde_json::Value` (sync,
/// monomorphised, no async-lifetime complexity per plan OQ1 closure
/// — closed in-plan 2026-05-14).  Caller pre-computes any DB-read
/// data needed for the payload OUTSIDE the closure, capturing the
/// values, so the closure body itself does only JSON construction.
/// The closure is invoked ONLY on `Applied` — its side-effects (if
/// any beyond JSON building) only happen on the success path.
///
/// **Idempotency / replay.**  Identical to the prior raw-CAS shape:
/// a second invocation against the same `(doc_id, from, to)` after
/// the first applied returns `TransitionOutcome::Conflict` (doc
/// already in `to`), no audit row.  Replay-safe.
///
/// **Forbidden handling.**  If the `(from, to)` pair is not in the
/// `allowed_transition` whitelist (which should never happen for the
/// 7 boot_phase sites — all their pairs are explicitly whitelisted
/// at base, see fiscal_documents.rs:131-180), the helper returns
/// `Ok(TransitionOutcome::Forbidden)` without touching the DB.  No
/// CAS attempted, no audit row written.  Callers can treat this as
/// a programmer error (matches an `unreachable!` in a more strict
/// design, but plumbing the outcome through preserves the existing
/// caller contract that just inspects "rows_affected == 1").
async fn transition_with_audit<F>(
    tx: &mut WriteTxConn<'_>,
    doc_id: DocumentId,
    from: DocState,
    to: DocState,
    event_type: &str,
    severity: Severity,
    payload_fn: F,
) -> anyhow::Result<TransitionOutcome>
where
    F: FnOnce() -> serde_json::Value,
{
    let outcome = fiscal_documents::transition_state(tx, doc_id, from, to).await?;
    if matches!(outcome, TransitionOutcome::Applied) {
        let payload = payload_fn();
        audit_log::append_tx(
            tx,
            "fiscal_document",
            &hex_lower(doc_id.as_bytes()),
            event_type,
            severity,
            None,
            Some(&payload.to_string()),
        )
        .await?;
    }
    Ok(outcome)
}

/// P1 — boot twin of fix #192.  A post-sign offline refusal with the
/// TERMINAL `CodePoolExhausted` cause (the offline code pool is exhausted, so
/// the offline ack can NEVER acquire a code for this doc) must Abort the
/// dangling `SIGNED` doc.  Without this the doc rests non-terminal in `SIGNED`
/// and a later online resurrection would wrongly ISSUE a check that was
/// refused at offline-ack time — violating the ledger-only pin + Frozen
/// Invariant #8 (recovery must not change the terminal outcome).  Mirrors the
/// live path's `inline::terminalise_inbox` abort.
///
/// Standalone short `with_immediate` (CAS `SIGNED → Aborted` + audit), run as
/// a follow-up AFTER `dispatch_post_sign` returns the refusal — NOT folded
/// into the dispatcher's envelope.  Atomic by itself; a crash between the
/// refusal commit and this abort tx re-aborts idempotently on the next boot.
/// `from == SIGNED` on BOTH arcs (the PREPARED-resume chain has already
/// signed the doc via `stage_sign` before the refusal — see arc 3514).
///
/// CAS-not-Applied is a BENIGN no-op (unlike the live `inline.rs` path, which
/// errors): on a re-boot the doc is already `Aborted`/terminal, or a
/// concurrent admin override moved it — `transition_with_audit` writes the
/// audit ONLY on `Applied`, so the no-op is silent (the first boot already
/// emitted `BOOT_DOC_ABORTED`).  No network / crypto (Frozen #1); boot is
/// single-writer per FN (Frozen #2).
///
/// Returns whether the CAS Applied (`true` on the first, real abort).
async fn abort_signed_on_offline_code_exhaustion(
    pool: &SqlitePool,
    doc_id: DocumentId,
) -> anyhow::Result<bool> {
    abort_signed_at_boot(
        pool,
        doc_id,
        "CodePoolExhausted",
        "boot post-sign offline refusal (terminal): offline ack \
         cannot acquire a code; resurrecting online later would \
         wrongly issue a refused check — mirrors live #192 abort",
    )
    .await
}

/// The same abort for a dispatcher refusal `NodeStopMode` met INSIDE the per-document pass.
///
/// The pass never starts on a STOP_MODE register (branch f short-circuits it), so this refusal
/// means an EARLIER document of the same pass stopped the register — the `SENT` probe's
/// `NotFound` (CS-3 S7-1 F2, `sent_not_found_to_manual`) or a held send.  The refused document
/// was signed but never sent: an online document advances the chain seed only at SEND, so it is
/// not issued.  Deferring it (resting `SIGNED`) is not a transient: once the operator lifts the
/// stop and the register trades on, the seed moves past it and stage_send's pre-wire predecessor
/// check refuses it on every later start — it would never leave `SIGNED` (the #192/P1 ledger
/// pin).  The live write path aborts the very same refusal (`inline::terminalise_inbox`); this
/// mirrors it.  `NodeBlocked` keeps its documented defer (not reached by this find).
async fn abort_signed_on_mid_pass_stop(
    pool: &SqlitePool,
    doc_id: DocumentId,
) -> anyhow::Result<bool> {
    abort_signed_at_boot(
        pool,
        doc_id,
        "NodeStopMode",
        "boot post-sign dispatcher refusal: an earlier document of this start's \
         pass stopped the register; the signed document was never sent (not \
         issued) and could never be sent once the register trades on — mirrors \
         the live dispatch-refused abort",
    )
    .await
}

/// The one boot `SIGNED → Aborted` CAS + `BOOT_DOC_ABORTED` audit (`reason` names the
/// refusal).  See [`abort_signed_on_offline_code_exhaustion`] for the envelope contract.
async fn abort_signed_at_boot(
    pool: &SqlitePool,
    doc_id: DocumentId,
    reason: &'static str,
    rationale: &'static str,
) -> anyhow::Result<bool> {
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let outcome = transition_with_audit(
                tx,
                doc_id,
                DocState::Signed,
                DocState::Aborted,
                "BOOT_DOC_ABORTED",
                Severity::Warning,
                || {
                    serde_json::json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "from": "SIGNED",
                        "reason": reason,
                        "rationale": rationale,
                    })
                },
            )
            .await?;
            Ok::<bool, anyhow::Error>(matches!(outcome, TransitionOutcome::Applied))
        })
    })
    .await
}

/// Per W9 freeze §4.0: budget cap for `attempts_used(doc_id)` →
/// `RequiresManualReconciliation` escalation in §4.8 ERROR_RETRYABLE
/// pre-check.  Mirrors W0-3 §2 policy "retry up to
/// max_recovery_attempts=5".
pub const MAX_BOOT_ATTEMPTS: i64 = 5;

/// W9.4 fix (L1 + M1) — per-DocState dispatch histogram captured
/// during branch (c)/(e1) per-doc iteration.  Emitted in the
/// `NODE_STATE_BOOT_RECONCILED` audit payload as `"by_outcome": {...}`
/// per freeze §3.3 + aggregated into [`ReconciliationSummary`].
///
/// Counts are mutually exclusive per doc — each pending doc lands in
/// exactly one bucket (success or `dispatch_errors` if M3 try-and-
/// audit shim caught a helper failure).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchHistogram {
    pub sending_resumed: usize,
    pub kvt1_held: usize,
    pub encrypted_rerouted: usize,
    pub kvt2_finalized: usize,
    pub kvt2_failed: usize,
    pub prepared_deferred: usize,
    pub signed_deferred: usize,
    pub sent_deferred: usize,
    pub error_retryable_deferred: usize,
    /// W11 PR-2 — counter for SIGNED docs that the runtime-composed
    /// dispatcher (`reconcile_pending_with`) drove forward through
    /// `stage_send::run`.  Increments on successful dispatch invocation
    /// regardless of the doc's final state (Sent / KVT1 / Rejected /
    /// ErrorRetryable / RequiresManualReconciliation).  Helper failures
    /// route through `BOOT_DISPATCH_ERROR` + `dispatch_errors`.
    pub signed_dispatched: usize,
    /// W11 PR-2 — counter for ERROR_RETRYABLE docs that the runtime-
    /// composed dispatcher drove forward through `stage_send::run`
    /// (which allows `ErrorRetryable → Sending` per ADR-M3-A9).
    pub error_retryable_dispatched: usize,
    /// W11 PR-2b — SENT crash-recovery via `last_chk_probe::probe`,
    /// `ProbeOutcome::Match` arm.  Doc transitioned Sent → Kvt1 via
    /// `advance_sent_to_kvt1_from_probe`.
    pub sent_match_to_kvt1: usize,
    /// W11 PR-2b — SENT crash-recovery, `ProbeOutcome::Mismatch` arm.
    /// Doc transitioned Sent → RequiresManualReconciliation via the
    /// W11 prep-PR whitelist edge (operator handoff per W0-3 §6.4-b).
    pub sent_mismatch_to_manual: usize,
    /// M1-02 fix (architect ruling item 2(b), 2026-06-11) — SENT crash-recovery
    /// probe `Mismatch` where the probed doc is NOT the FN's newest submitted
    /// doc (its `lnd` < `max_submitted_lnd`).  It was provably DPS-acked (SENT
    /// ⇒ `WireDecision::Sent`) and merely SUPERSEDED by a newer submitted doc
    /// that became DPS's `last_chk` tip — so it is NOT terminalised to Manual.
    /// No document-state change; probe trace completed + `TIP_SUPERSEDED` audit;
    /// doc stays SENT for later doc-scoped confirmation (deferred B1-v2 proto).
    /// Counts as an answered wire exchange (the probe got a Mismatch reply).
    pub sent_mismatch_superseded: usize,
    /// SENT probe `Mismatch` whose returned check is a NEWER element of our own chain (its content
    /// is our delivered chain tip — a newer sale, or a granted T=112 code request): the tax service
    /// holds the document, which completed `SENT → ACK`
    /// ([`complete_sent_held_by_newer_chain_check`]).  No send.
    pub sent_held_by_newer_chain_check: usize,
    /// W11 PR-2b — SENT crash-recovery, `ProbeOutcome::NotFound` arm.
    /// CS-3 S7-1 F2 (boot): a Sent doc DPS reports NotFound is issuance-
    /// AMBIGUOUS → `cas_sent_not_found_to_manual_from_probe` escalates it
    /// Sent → RequiresManualReconciliation + node STOP (NOT the retired
    /// two-tick Sent → ErrorRetryable Pattern-B redrive — R6 killed the
    /// blind re-drive of a `CALL_STARTED` doc).
    pub sent_not_found_to_manual: usize,
    /// W11 PR-2b — SENT crash-recovery probe failure (TransportRetry
    /// / DecodeEscalate / Unexpected).  Doc state left at SENT; next
    /// boot tick re-attempts the probe.  Forensic audit
    /// `BOOT_SENT_PROBE_DEFERRED` fires alongside.  Also an answer that is
    /// behind (our own older document, [`complete_probe_trace_last_chk_behind`]):
    /// it settled nothing, so the tip guard asks for itself.
    pub sent_probe_failure_deferred: usize,
    /// W11 PR-2b — counter for PREPARED docs that the runtime-composed
    /// dispatcher drove forward through `stage_sign::run` →
    /// `stage_send::run` chain.  Increments on successful dispatch
    /// invocation regardless of the doc's final state.
    pub prepared_dispatched: usize,
    /// M3b W7b — counter for docs that the post-sign dispatcher
    /// routed to `stage_offline_ack::run` and that resulted in an
    /// `Applied` outcome (offline_local_ack emitted, code consumed).
    /// Increments for both PREPARED→dispatched (via
    /// `dispatch_prepared_via_chain`) and SIGNED→dispatched (boot
    /// recovery of a doc resumed in SIGNED with current mode
    /// Offline/GoingOffline) outcomes.
    pub offline_local_ack_emitted: usize,
    /// M3b W7b — counter for docs that the post-sign dispatcher
    /// REFUSED (mode in {Blocked, StopMode, CryptoDegraded,
    /// GoingOnline}) OR that stage_offline_ack itself refused at
    /// its internal validation layer (Refused outcome).  Either way:
    /// doc state unchanged; audit row emitted.  `dispatch_post_sign`
    /// emits `WRITE_PATH_DISPATCH_REFUSED`; stage_offline_ack emits
    /// `OFFLINE_ACK_REFUSED`.
    pub write_path_dispatch_refused: usize,
    /// M3a hardening pass 1 — ER docs whose durable `retry_class`
    /// (per `transport_trace.retry_class`) indicates the recovery
    /// branch is NOT auto-retryable.  Doc transitioned `ErrorRetryable
    /// → RequiresManualReconciliation` with audit
    /// `BOOT_ER_ESCALATED_TO_MANUAL`.  Applies to retry classes:
    /// `FnConfigError` / `WrapperBug` / `OperatorEscalation` /
    /// `MacRecovery` (Severity::Error) and `TerminalReject`
    /// (Severity::Critical — indicates a structurally inconsistent
    /// durable state, since TerminalReject routes targets `Rejected`
    /// directly and should never land in ErrorRetryable).
    pub error_retryable_escalated_to_manual: usize,
    /// M3a hardening pass 1 — ER docs whose durable `retry_class` is
    /// `ProbeRequired` (status `-2` / `-15` close-shift, status `0`
    /// decode-unknown).  Recovery does NOT auto-retry — submit-time
    /// `last_chk` reconciliation is deferred to M5's generic SENDING
    /// reconciler (per PRRO_GATE-6bj M3a closure annotation).  Doc
    /// stays in ER with audit `BOOT_ER_PROBE_DEFERRED`
    /// (Severity::Warning).
    pub error_retryable_probe_deferred: usize,
    /// M3a hardening pass 1 — ER docs whose durable `retry_class`
    /// row is missing OR carries an unknown wire-string OR is
    /// pre-migration-012 NULL.  Recovery has no durable evidence
    /// to choose a class; per `RetryClass::from_wire_str` contract,
    /// indeterminate state is held without auto-retry.  Doc stays
    /// in ER with audit `BOOT_ER_RETRY_CLASS_INDETERMINATE`
    /// (Severity::Error — durable forensic evidence is missing).
    pub error_retryable_indeterminate_deferred: usize,
    /// M3a hardening pass 1 — PREPARED docs whose
    /// `dispatch_prepared_via_chain` snapshot detected drift
    /// between `fiscal_documents` extras and the matching
    /// `ingress_inbox` row (mismatch on `fiscal_number`,
    /// `payload_sha256_canonical`, or `doc_type` vs
    /// `operation_type`).  Doc stays in PREPARED with audit
    /// `BOOT_PREPARED_REPLAY_DRIFT` (Severity::Critical).  Operator
    /// manual intervention required.
    pub prepared_replay_drift_deferred: usize,
    /// M3a hardening pass 1 — ER docs that would otherwise route
    /// to `stage_send::run` via the TransientRetry arm but have
    /// `attempts_used(doc_id) >= MAX_BOOT_ATTEMPTS` (W9 freeze
    /// §4.0).  Doc transitions `ErrorRetryable →
    /// RequiresManualReconciliation` with audit
    /// `BOOT_ER_BUDGET_EXHAUSTED` (Severity::Error).  Closes
    /// H2 (boot-attempt budget cap declared in
    /// `MAX_BOOT_ATTEMPTS` but never enforced — without this an
    /// infinitely-failing TransientRetry doc would re-dispatch
    /// `send_chk` on every boot tick forever).
    pub error_retryable_budget_exhausted: usize,
    /// W9.4 M3 fix counter — per-doc dispatch failures absorbed by
    /// the try-and-audit shim (helper-level Err that's NOT fatal at
    /// branch level).  Operator dashboard surfaces these via
    /// `BOOT_DISPATCH_ERROR` audit rows AND this counter.
    pub dispatch_errors: usize,
    /// W14a-2b Commit 5 — counter for operator-actionable
    /// `SignerCashierMismatch::Mismatch` refusals at stage_send 4-pre
    /// (spec §16.8 1-cashier-per-shift sign-time enforcement).  This
    /// bucket counts "operator typed wrong cashier id / signer pipeline
    /// misconfigured" — the operator can fix by reissuing with the
    /// correct cashier.  Distinct from the structural-bug bucket
    /// below so dashboards distinguish actionable from engineering
    /// concern (NIT-C5-5 split, 2026-05-20).
    pub signer_refused_mismatch: usize,
    /// W14a-2b Commit 5 — counter for structural caller-bug
    /// `SignerCashierMismatch` variants (`SignerIdMissing` /
    /// `ShiftMissingForFiscalDoc` / `ShiftIdMismatch` /
    /// `CrossFnMismatch`) at stage_send 4-pre.  These indicate
    /// ingress adapter / dispatcher / caller bugs — operator cannot
    /// remediate via reissue.  Engineering-tier signal; spikes here
    /// require ingress / dispatcher investigation.
    pub signer_refused_structural_bug: usize,
    /// M1-01 fix (architect ruling batch item 1, 2026-06-11) — a stage_send
    /// dispatch that returned `StageSendOutcome::StateConflict` (4-pre CAS saw
    /// the doc outside the send allowlist; "Stage 4 did NOT call send_chk").
    /// **Zero wire** — deliberately EXCLUDED from [`answered_wire_contact`] so
    /// the boot stale-tip guard still runs (the M1-01 bug was this outcome being
    /// absorbed into `*_dispatched` via the old `Ok(_)` catch-all, falsely
    /// suppressing the guard).  Shared across the SIGNED / ERROR_RETRYABLE /
    /// PREPARED dispatch sites.
    pub dispatch_state_conflict: usize,
    /// M1-01 fix — a stage_send dispatch that returned
    /// `StageSendOutcome::DocumentMissing` (doc row absent at 4-pre; "Stage 4
    /// did NOT call send_chk").  **Zero wire** — EXCLUDED from
    /// [`answered_wire_contact`].  Shared across the three dispatch sites.
    pub dispatch_document_missing: usize,
}

impl DispatchHistogram {
    pub fn total_visited(&self) -> usize {
        self.sending_resumed
            + self.kvt1_held
            + self.encrypted_rerouted
            + self.kvt2_finalized
            + self.kvt2_failed
            + self.prepared_deferred
            + self.signed_deferred
            + self.sent_deferred
            + self.error_retryable_deferred
            + self.signed_dispatched
            + self.error_retryable_dispatched
            + self.sent_match_to_kvt1
            + self.sent_mismatch_to_manual
            + self.sent_mismatch_superseded
            + self.sent_held_by_newer_chain_check
            + self.sent_not_found_to_manual
            + self.sent_probe_failure_deferred
            + self.prepared_dispatched
            + self.offline_local_ack_emitted
            + self.write_path_dispatch_refused
            + self.error_retryable_escalated_to_manual
            + self.error_retryable_probe_deferred
            + self.error_retryable_indeterminate_deferred
            + self.prepared_replay_drift_deferred
            + self.error_retryable_budget_exhausted
            + self.dispatch_errors
            + self.signer_refused_mismatch
            + self.signer_refused_structural_bug
            + self.dispatch_state_conflict
            + self.dispatch_document_missing
    }

    /// PR-B (RS-4 audit pass-2, architect ruling on the trigger-scope
    /// escalation, 2026-06-11) — did this boot complete at least one
    /// **answered** DPS wire exchange for the FN?  An "answered" exchange is a
    /// `send_chk` that returned an ack/reject, or a `lastChk` probe that
    /// returned `Match` / `Mismatch` / `NotFound`.
    ///
    /// The boot stale-tip guard ([`run_boot_tip_guard`]) is gated on the
    /// NEGATION of this: it runs only when the boot did **not** touch the wire
    /// for the FN.  Rationale (architect): after an answered exchange the guard
    /// probe is uninformative *by construction* — a `send_chk` re-drive means a
    /// post-hoc `lastChk` would return the doc we just submitted (a guaranteed
    /// `Match`, i.e. the guard is blind), and a `dispatch_sent_via_probe` arm
    /// already performed the very same `lastChk` comparison seconds earlier.
    /// The guard carries non-zero information exactly where the boot did not
    /// touch the wire: an all-`ACK` restore (test 8) and a passively-held
    /// restored `KVT1`/`KVT2` (test 13).
    ///
    /// **`TransportRetry` / `DecodeEscalate` are NOT evidence** (no answer was
    /// received): `sent_probe_failure_deferred` is deliberately excluded, so a
    /// boot whose only contact was a deferred probe still runs the guard (whose
    /// own probe will most likely also defer — consistent and harmless).
    ///
    /// **CLASSIFICATION OBLIGATION:** any NEW `DispatchHistogram` bucket that
    /// can involve a DPS wire call MUST be classified here (counted iff it
    /// implies an *answered* exchange).
    ///
    /// **M1-01 fix (batch item 1, 2026-06-11):** the three `*_dispatched` buckets
    /// now count ONLY `StageSendOutcome::{Sent, Routed}` — i.e. a real wire
    /// exchange (`Sent` ack, or `Routed` = `send_chk` returned a `DpsError`).
    /// The zero-wire `StateConflict` / `DocumentMissing` outcomes (which the old
    /// `Ok(_)` catch-all silently absorbed into `*_dispatched`, falsely
    /// suppressing the guard) are split into `dispatch_state_conflict` /
    /// `dispatch_document_missing` below and are NOT counted here. See
    /// [`classify_send_dispatch`] (exhaustive — a new variant is a compile error).
    ///
    /// **Residual (documented):** `Routed` still includes a *transport-failed*
    /// send (no ack), which counts as answered; such a doc lands in
    /// `ErrorRetryable` (NOT the submitted-tip set), so the only residual gap is
    /// "a prior submitted tip + a brand-new transport-failed send this boot",
    /// where the guard is skipped one boot early and the next boot re-covers it.
    pub fn answered_wire_contact(&self) -> bool {
        // Answered sends (the dispatched buckets each issue `send_chk`).
        self.signed_dispatched > 0
            || self.error_retryable_dispatched > 0
            || self.prepared_dispatched > 0
            // Answered probes — Match / Mismatch / NotFound.
            || self.sent_match_to_kvt1 > 0
            || self.sent_mismatch_to_manual > 0
            || self.sent_mismatch_superseded > 0
            || self.sent_held_by_newer_chain_check > 0
            || self.sent_not_found_to_manual > 0
        // NOT counted (no answered DPS exchange):
        //   - sent_probe_failure_deferred — TransportRetry/Decode probe (no answer).
        //   - sending_resumed / encrypted_rerouted — Sending/Encrypted→ER, no DPS.
        //   - kvt1_held / kvt2_finalized / kvt2_failed — passive hold / local
        //     finalize, no DPS query.
        //   - offline_local_ack_emitted — offline local ack, no wire.
        //   - write_path_dispatch_refused / signer_refused_* — refused before any send.
        //   - *_deferred (ctx-free) / error_retryable_{escalated_to_manual,
        //     probe_deferred,indeterminate_deferred,budget_exhausted} /
        //     prepared_replay_drift_deferred — durable-class routing, no wire.
        //   - dispatch_errors — helper error; conservatively NOT treated as evidence.
        //   - dispatch_state_conflict / dispatch_document_missing — zero-wire
        //     stage_send outcomes (M1-01 fix); NOT an answered exchange.
    }

    fn merge(&mut self, other: &DispatchHistogram) {
        self.sending_resumed += other.sending_resumed;
        self.kvt1_held += other.kvt1_held;
        self.encrypted_rerouted += other.encrypted_rerouted;
        self.kvt2_finalized += other.kvt2_finalized;
        self.kvt2_failed += other.kvt2_failed;
        self.prepared_deferred += other.prepared_deferred;
        self.signed_deferred += other.signed_deferred;
        self.sent_deferred += other.sent_deferred;
        self.error_retryable_deferred += other.error_retryable_deferred;
        self.signed_dispatched += other.signed_dispatched;
        self.error_retryable_dispatched += other.error_retryable_dispatched;
        self.sent_match_to_kvt1 += other.sent_match_to_kvt1;
        self.sent_mismatch_to_manual += other.sent_mismatch_to_manual;
        self.sent_mismatch_superseded += other.sent_mismatch_superseded;
        self.sent_held_by_newer_chain_check += other.sent_held_by_newer_chain_check;
        self.sent_not_found_to_manual += other.sent_not_found_to_manual;
        self.sent_probe_failure_deferred += other.sent_probe_failure_deferred;
        self.prepared_dispatched += other.prepared_dispatched;
        self.offline_local_ack_emitted += other.offline_local_ack_emitted;
        self.write_path_dispatch_refused += other.write_path_dispatch_refused;
        self.error_retryable_escalated_to_manual += other.error_retryable_escalated_to_manual;
        self.error_retryable_probe_deferred += other.error_retryable_probe_deferred;
        self.error_retryable_indeterminate_deferred += other.error_retryable_indeterminate_deferred;
        self.prepared_replay_drift_deferred += other.prepared_replay_drift_deferred;
        self.error_retryable_budget_exhausted += other.error_retryable_budget_exhausted;
        self.dispatch_errors += other.dispatch_errors;
        self.signer_refused_mismatch += other.signer_refused_mismatch;
        self.signer_refused_structural_bug += other.signer_refused_structural_bug;
        self.dispatch_state_conflict += other.dispatch_state_conflict;
        self.dispatch_document_missing += other.dispatch_document_missing;
    }
}

/// M1-01 fix (architect ruling batch item 1, 2026-06-11) — which
/// [`DispatchHistogram`] bucket CLASS a `stage_send::run` success outcome maps
/// to.  A pure, `match`-exhaustive classifier shared by all three boot dispatch
/// sites (SIGNED / ERROR_RETRYABLE / PREPARED), so a NEW `StageSendOutcome`
/// variant is a COMPILE ERROR here — it can no longer be silently absorbed into
/// an answered-wire `*_dispatched` bucket (the M1-01 / B1-Mismatch bug class).
#[derive(Debug, PartialEq, Eq)]
enum SendDispatchClass {
    /// `Sent` (DPS ack) or `Routed` (wire `send_chk` returned a `DpsError`,
    /// re-routed) — a REAL wire exchange → the per-site `*_dispatched`
    /// answered-wire bucket.
    Dispatched,
    /// `StateConflict` — 4-pre CAS saw the doc outside the send allowlist; no wire.
    StateConflict,
    /// `DocumentMissing` — doc row absent at 4-pre; no wire.
    DocumentMissing,
    /// `SignerRefused(Mismatch)` — operator-actionable signer refusal, pre-wire.
    SignerRefusedMismatch,
    /// `SignerRefused(_)` — structural caller-bug signer refusal, pre-wire.
    SignerRefusedStructural,
}

/// M1-01 fix — pure, total classifier; see [`SendDispatchClass`].
fn classify_send_dispatch(outcome: &stage_send::StageSendOutcome) -> SendDispatchClass {
    use stage_send::StageSendOutcome as O;
    match outcome {
        O::Sent { .. } | O::Routed { .. } => SendDispatchClass::Dispatched,
        O::StateConflict { .. } => SendDispatchClass::StateConflict,
        O::DocumentMissing => SendDispatchClass::DocumentMissing,
        O::SignerRefused(Scm::Mismatch { .. }) => SendDispatchClass::SignerRefusedMismatch,
        O::SignerRefused(_) => SendDispatchClass::SignerRefusedStructural,
    }
}

/// W9.4 fix (M1) — sub-branch tag for `BranchOutcome::Reconciled`
/// distinguishing pure pending-set processing (c) from mid-transition
/// shift cascade (e1).  Freeze §3.7 partition: (e1) implies
/// `shift_state ∈ {Opening, Closing}` AND matching pending doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubBranch {
    /// (c) pure pending-set processing; shift_state ∉ {Opening, Closing}.
    C,
    /// (e1) mid-transition shift with matching pending doc; cascades to (c).
    E1,
}

impl SubBranch {
    pub fn as_str(&self) -> &'static str {
        match self {
            SubBranch::C => "c",
            SubBranch::E1 => "e1",
        }
    }
}

/// W9.4 fix (M1) — per-call aggregate returned by
/// [`crate::App::reconcile_pending`].  Each FN's `BranchOutcome`
/// folds into one of the branch-count fields; per-DocState dispatches
/// fold into `docs_advanced`.  Operator / test consumers read the
/// summary directly instead of re-querying `audit_log`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconciliationSummary {
    pub branch_a: usize,
    /// (a-block) NC-03: FNs whose `node_state` row was lost while the ledger
    /// survived — allocator + MAC seed reconstructed, node BLOCKED + CRITICAL
    /// (NOT silently bootstrapped).
    pub branch_a_blocked_ledger_survived: usize,
    pub branch_b: usize,
    pub branch_c: usize,
    /// W9.4 cycle-2 LOW-5 fix: symmetric field for branch (d).
    /// 0 under the ctx-free boot-gate (`App::boot` / `reconcile_pending`,
    /// `deps == None`), which still maps the FIRST OfflineRefusal to
    /// `BootError::OfflineModeRefusal` and fails-fast.  **RS-1 F7
    /// (2026-05-30):** under the runtime path (`reconcile_pending_with`,
    /// `deps == Some`) a `GoingOnline` FN is no longer fatal — it is
    /// deferred to the W9 drain loop and counted HERE, so this field is
    /// the live count of FNs handed off to the drain loop at boot.
    pub branch_d_offline_refusal: usize,
    pub branch_e1: usize,
    pub branch_e2: usize,
    pub branch_f_blocked: usize,
    pub branch_f_stop_mode: usize,
    pub branch_f_crypto_degraded: usize,
    /// (f4) sweep SW-1 — FNs preserved at boot because shift_state==RMR
    /// (manual-recon-halted) — counted so operators see halted FNs at boot.
    pub branch_f_manual_recon: usize,
    /// Aggregated per-DocState dispatch outcomes across all FNs
    /// processed in this `reconcile_pending` call.  Tied to L1
    /// histogram payload — same shape, multi-FN union.
    pub docs_advanced: DispatchHistogram,
    /// (e2) sub-branch: count of orphan shifts forcibly transitioned
    /// to `ERROR` across all FNs.  One FN may contribute multiple
    /// orphans (rare; verified by `branch_e2_handles_multiple_orphan_shifts`).
    pub shift_orphans_to_error: usize,
    /// X1 (Phase-3 U1) — docs found resting in a NON-terminal pipeline state
    /// (`PREPARED`/`SIGNED`/`ENCRYPTED`/`SENDING`) on a SETTLED
    /// (Online/Offline) FN at the post-recovery quiescent boundary — the
    /// runtime detector for the #192/P1 ledger-only pin.  Each counted doc
    /// also emitted a `BOOT_STUCK_NON_TERMINAL_DOC` CRITICAL audit row.
    /// 0 under the ctx-free boot gate (`deps == None`): ctx-needy docs are
    /// legitimately deferred to the runtime pass there — deferred, not stuck.
    pub stuck_non_terminal_docs: usize,
}

impl ReconciliationSummary {
    /// Fold one FN's [`BranchOutcome`] into this summary.  The histogram
    /// (if any) is merged into `docs_advanced`; the orphan count is
    /// added directly.
    pub fn record(&mut self, outcome: &BranchOutcome) {
        match outcome {
            BranchOutcome::Bootstrapped => self.branch_a += 1,
            BranchOutcome::IdempotentNoop => self.branch_b += 1,
            BranchOutcome::Reconciled {
                histogram,
                sub_branch,
            } => {
                match sub_branch {
                    SubBranch::C => self.branch_c += 1,
                    SubBranch::E1 => self.branch_e1 += 1,
                }
                self.docs_advanced.merge(histogram);
            }
            BranchOutcome::OfflineRefusal { .. } => {
                // LOW-5 symmetric field.  The ctx-free boot-gate
                // (`deps == None`) returns `BootError::OfflineModeRefusal`
                // before reaching `record`, so it never lands here.  RS-1
                // F7 (2026-05-30) DOES reach here: the runtime reconcile
                // path defers a `GoingOnline` FN to the W9 drain loop and
                // records it instead of aborting — this counts those
                // hand-offs.
                self.branch_d_offline_refusal += 1;
            }
            BranchOutcome::OrphanShiftResolved { orphans_resolved } => {
                self.branch_e2 += 1;
                self.shift_orphans_to_error += orphans_resolved;
            }
            BranchOutcome::PreservedBlocked => self.branch_f_blocked += 1,
            BranchOutcome::PreservedStopMode => self.branch_f_stop_mode += 1,
            BranchOutcome::PreservedCryptoDegraded => self.branch_f_crypto_degraded += 1,
            BranchOutcome::PreservedManualRecon => self.branch_f_manual_recon += 1,
            BranchOutcome::BlockedLedgerWithoutNodeState => {
                self.branch_a_blocked_ledger_survived += 1
            }
        }
    }
}

/// W9 freeze §4.4 — `Sending` crash-resume helper.
///
/// Single `with_immediate` envelope containing a CAS
/// `Sending → ErrorRetryable` and an audit
/// `BOOT_RESUME_SENDING_TO_ERROR_RETRYABLE` ERROR.  No DPS call: boot
/// never sends (ADR-M3-A5 / W0-2 §5.2) — it has no evidence of what the
/// tax service holds.  The only resend anywhere is the held resolver's
/// (slice E1a): the SAME stored bytes, only when `lastChk` shows the held
/// document's predecessor, at most three wire attempts per document.
///
/// **Whitelist alignment (LOW 1 fix).**  The raw `UPDATE ... WHERE
/// state = 'SENDING'` CAS hardcodes the
/// `Sending → ErrorRetryable` edge and bypasses
/// [`crate::db::repositories::fiscal_documents::transition_state`]
/// (the pool-bound helper that consults the
/// `fiscal_documents::allowed_transition` whitelist).  This edge IS
/// in the whitelist (W7 added it for Pattern B crash-resume).
/// Future maintainers MUST keep this CAS aligned with the whitelist
/// — if `Sending → ErrorRetryable` is ever removed from the
/// whitelist (extremely unlikely; the edge is structural Pattern B
/// safety), this helper would silently violate I8.  Consider
/// promoting to a `transition_state_tx` variant when a tx-bound
/// transition helper lands.
///
/// **Idempotency.**  CAS guard `WHERE state = 'SENDING'` makes a
/// second invocation a no-op (the first call moved state to
/// `ErrorRetryable`; second sees no rows).
///
/// **Outcome shape.**  `Ok(true)` → CAS applied, audit appended.
/// `Ok(false)` → CAS didn't apply (doc not in Sending — already
/// resumed by prior boot tick OR state changed by parallel writer;
/// under M3a's single-writer-per-FN invariant the latter cannot
/// occur within boot — see ADR-M3-A10).
///
/// **ADR-M3-A10 §4 carry-forward (M1 review item 6, 2026-06-11).** This and the
/// other per-DocState boot helpers (`advance_sent_to_kvt1_from_probe`,
/// `cas_sent_*_from_probe`, `passive_hold_kvt1`, `complete_probe_trace_*`,
/// `dispatch_sent_via_probe`, `cas_error_retryable_*`) are `pub`/`pub(crate)`
/// and do NOT take the W2 `ReconcileGuard` token — only the two top-level
/// entries (`run_boot_reconciliation`, `run_boot_tip_guard`) require it.  A
/// direct in-crate caller could therefore mutate state without the App recon
/// mutex; this is SAFE today (each helper is one `with_immediate` + per-row CAS,
/// so a lost race is `Ok(false)`, never corruption — single-process invariant).
/// Threading the token through every helper is the deferred multi-worker
/// obligation (NOT done here — churn without a current attacker).
pub async fn resume_sending_to_error_retryable(
    pool: &SqlitePool,
    doc_id: DocumentId,
) -> anyhow::Result<bool> {
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // M3b W1 — service-layer helper: gates CAS through
            // `fiscal_documents::transition_state` (whitelist single
            // source of truth) and writes audit ONLY when Applied.
            let outcome = transition_with_audit(
                tx,
                doc_id,
                DocState::Sending,
                DocState::ErrorRetryable,
                "BOOT_RESUME_SENDING_TO_ERROR_RETRYABLE",
                Severity::Error,
                || {
                    serde_json::json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "branch": "c-sending",
                        "rationale":
                            "boot never sends: without evidence of what DPS holds, a re-send is not allowed",
                    })
                },
            )
            .await?;
            Ok::<bool, anyhow::Error>(matches!(outcome, TransitionOutcome::Applied))
        })
    })
    .await
}

/// W9 freeze §4.5 (HIGH 1+5+8+9 fixes consolidated) — advance a
/// `Sent` doc to `Kvt1` after the `last_chk_probe::probe` matched.
///
/// Single `with_immediate` envelope, four atomic writes:
///   1. CAS `Sent → Kvt1` on `fiscal_documents`.
///   2. `document_files::replace_tx(doc_id, Kvt1Raw, ack.data_sign)`
///      — forensic record of the receipt bytes (W9 captures these
///      even though live W7 `Sent → Kvt1` path doesn't yet; freeze
///      HIGH 5 asymmetry note).
///   3. `transport_trace::complete_via_recovery_tx` — completes the
///      in-flight trace row with `outcome_kind = 'OK'` (HIGH 8) and
///      the probe's wire times (HIGH 9 — schema all-or-none CHECK
///      forces wire times non-NULL on completion).
///   4. Audit `BOOT_LAST_CHK_MATCH_KVT1` INFO.
///
/// **`attempt_no` parameter.**  Caller MUST pass the in-flight
/// trace row's `attempt_no` (looked up before calling, since W9.2
/// helpers don't read transport_trace inside `with_immediate`).
/// W9.3 dispatch fetches this via `transport_trace::list_for`
/// filtering on `completed_at IS NULL`.
///
/// **CAS conflict shape.**  Returns `Ok(false)` if the `Sent → Kvt1`
/// CAS didn't apply (doc no longer in Sent — already advanced by
/// parallel writer OR by prior boot tick).  In that case the
/// envelope rolls back (none of the 4 writes commit).  Caller sees
/// `Ok(false)` and decides to skip / escalate.
///
/// **Whitelist alignment (LOW 1 fix).**  Raw `UPDATE ... WHERE state
/// = 'SENT'` CAS hardcodes the `Sent → Kvt1` edge and bypasses
/// [`crate::db::repositories::fiscal_documents::transition_state`].
/// This edge IS in the
/// `fiscal_documents::allowed_transition` whitelist (W1 base; W0-1
/// §2.1 row 5).  Future maintainers MUST keep this CAS aligned —
/// if `Sent → Kvt1` is ever removed from the whitelist (the doc
/// transition is structurally fundamental, so removal would be a
/// major schema redesign), this helper would silently violate I8.
/// Consider promoting to a `transition_state_tx` variant when a
/// tx-bound transition helper lands.
pub async fn advance_sent_to_kvt1_from_probe(
    pool: &SqlitePool,
    doc_id: DocumentId,
    attempt_no: i32,
    ack: &CheckAck,
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
) -> anyhow::Result<bool> {
    // NC-01 (external-critic finding, adjudicated 2026-06-11): an empty
    // `ack.data_sign` must NOT advance SENT→KVT1 — persisting empty KVT1_RAW
    // would write forensic evidence that is no evidence at all.  Mirror
    // `kvt2_advance::advance_to_ack`'s StructuralDrift-on-empty guard (the
    // established contract: empty data_sign routes to Hold upstream, never
    // reaches an advance).  A matching id with empty data_sign is abnormal;
    // fail-loud BEFORE the CAS so the doc holds at SENT (the Match arm absorbs
    // this Err via `emit_dispatch_error` → BOOT_DISPATCH_ERROR, "doc stays in
    // source state") and the next probe tick retries.  No state change, no
    // empty KVT1_RAW row.
    if ack.data_sign.len() < crate::transports::dps::dto::MIN_KVT1_DATA_SIGN_LEN {
        anyhow::bail!(
            "advance_sent_to_kvt1_from_probe: probe Matched on id but ack.data_sign is \
             {} bytes (< {} min) for doc {doc_id:?} — empty/implausibly-short KVT1 evidence \
             must not advance SENT→KVT1 (mirrors kvt2_advance::advance_to_ack \
             StructuralDrift-on-empty; NC-01 + RISK 1 byzantine-garbage harden). Doc holds \
             at SENT for re-probe.",
            ack.data_sign.len(),
            crate::transports::dps::dto::MIN_KVT1_DATA_SIGN_LEN,
        );
    }

    // NIT 1 fix: single clone layer.  `move |tx|` captures the
    // outer-scope owned strings; the `async move` block then takes
    // them into the future.  No inner re-clone needed under FnOnce.
    let ack_id = ack.id.clone();
    let ack_data_sign = ack.data_sign.clone();
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (1) CAS Sent → Kvt1 — M3b W1: routed through the
            // repository `transition_state` so the whitelist gate
            // runs.  Supplementary writes (KVT1_RAW + transport_trace
            // completion) and the audit row land BELOW because they
            // need to be ordered after the CAS but before the audit;
            // they cannot fit into the generic `transition_with_audit`
            // closure shape.  All four writes still commit (or roll
            // back) atomically inside this one `with_immediate`.
            let cas =
                fiscal_documents::transition_state(tx, doc_id, DocState::Sent, DocState::Kvt1)
                    .await?;
            if !matches!(cas, TransitionOutcome::Applied) {
                // Conflict / NotFound — bail out early, no partial trail.
                return Ok::<bool, anyhow::Error>(false);
            }

            // (2) Persist KVT1_RAW from ack.data_sign.
            document_files::replace_tx(
                tx,
                doc_id,
                document_files::DocumentFileKind::Kvt1Raw,
                &ack_data_sign,
            )
            .await?;

            // (3) Complete transport_trace row via recovery helper.
            let n_completed = transport_trace::complete_via_recovery_tx(
                tx,
                doc_id,
                attempt_no,
                &ack_id,
                &wire_started,
                &wire_finished,
            )
            .await?;
            if n_completed != 1 {
                // In-flight row missing or already completed.  Surface
                // as anyhow error → envelope rolls back; caller observes
                // failure and can escalate (W9.3 handling).
                anyhow::bail!(
                    "transport_trace recovery completion: rows_affected = {n_completed} \
                     (expected 1; doc {doc_id:?}, attempt_no = {attempt_no})"
                );
            }

            // (4) Audit BOOT_LAST_CHK_MATCH_KVT1 INFO.
            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-sent",
                "ack_id": ack_id,
                "attempt_no": attempt_no,
            });
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                "BOOT_LAST_CHK_MATCH_KVT1",
                crate::db::models::enums::Severity::Info,
                None,
                Some(&payload.to_string()),
            )
            .await?;

            Ok::<bool, anyhow::Error>(true)
        })
    })
    .await
}

/// W11 PR-2b — SENT crash-recovery, `ProbeOutcome::Mismatch` arm.
///
/// CAS `Sent → RequiresManualReconciliation` via the W11 prep-PR
/// whitelist edge + complete the in-flight `transport_trace` row
/// with `OutcomeKind::Rejected` (DPS protocol-state divergence is
/// recorded as a doc-level rejection from the local PoV) + audit
/// `BOOT_SENT_LAST_CHK_MISMATCH_RM`.
///
/// All three writes commit inside one `with_immediate` envelope.
/// `actual_id` carries the DPS-returned id for forensic audit
/// (operator inspects to understand why the divergence happened).
pub async fn cas_sent_to_manual_reconciliation_from_probe(
    pool: &SqlitePool,
    doc_id: DocumentId,
    attempt_no: i32,
    actual_id: &str,
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
) -> anyhow::Result<bool> {
    let actual_id_owned = actual_id.to_string();
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (1) CAS Sent → RequiresManualReconciliation
            // (whitelist edge added in prep PR per W0-3 §6.4-b;
            // M3b W1 routes through repository `transition_state`
            // so the whitelist gate runs).  Supplementary writes
            // (transport_trace completion + audit) land below because
            // they need to be ordered after the CAS — same envelope.
            let cas = fiscal_documents::transition_state(
                tx,
                doc_id,
                DocState::Sent,
                DocState::RequiresManualReconciliation,
            )
            .await?;
            if !matches!(cas, TransitionOutcome::Applied) {
                // Conflict / NotFound — bail early, no partial trail.
                return Ok::<bool, anyhow::Error>(false);
            }

            // (2) Complete transport_trace row with Rejected outcome
            // and the DPS-returned id captured for forensics.
            let n = transport_trace::complete_tx(
                tx,
                doc_id,
                attempt_no,
                transport_trace::AttemptCompletion {
                    wire_call_started_at: wire_started,
                    wire_call_finished_at: wire_finished,
                    outcome_kind: transport_trace::OutcomeKind::Rejected,
                    server_fiscal_no: Some(actual_id_owned.clone()),
                    server_status_code: None,
                    error_kind: Some("LAST_CHK_MISMATCH".to_string()),
                    error_message: Some(format!(
                        "DPS last_chk returned id={actual_id_owned} not matching transport_request_id; operator handoff"
                    )),
                    retry_class: None,
                },
            )
            .await?;
            if n != 1 {
                anyhow::bail!(
                    "transport_trace mismatch completion: rows_affected = {n} (expected 1; doc {doc_id:?}, attempt_no = {attempt_no})"
                );
            }

            // (3) Audit BOOT_SENT_LAST_CHK_MISMATCH_RM.
            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-sent-mismatch",
                "attempt_no": attempt_no,
                "actual_id_from_dps": actual_id_owned,
                "rationale":
                    "last_chk returned different id than recorded transport_request_id — protocol-state divergence; operator handoff via RequiresManualReconciliation",
            });
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                "BOOT_SENT_LAST_CHK_MISMATCH_RM",
                crate::db::models::enums::Severity::Error,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<bool, anyhow::Error>(true)
        })
    })
    .await
}

/// W11 PR-2b + S7-1 F2 re-audit — SENT crash-recovery, `ProbeOutcome::NotFound` arm.
///
/// A `Sent` doc whose `last_chk` probe returns NotFound is issuance-AMBIGUOUS (DPS may have accepted
/// it and lost the record, or never saw it), so it escalates ATOMICALLY to
/// `RequiresManualReconciliation` + node `STOP_MODE` via `sent_not_found_to_manual` — NOT the old
/// `Sent → ErrorRetryable` auto-redrive. The old path left a reachable window: between the
/// `Sent → ErrorRetryable` CAS and R6's later escalation the node stayed `Online`, and an online ER
/// doc with a stamped SFN counts as *issued*, so the sibling-gate let the NEXT document issue as a
/// chain-fork head (re-audit external-F2 / internal-B4). R6 collapsed the redrive, so the old
/// `retry_class = TransientRetry` two-tick contract is dead; the recovery trace is now completed with
/// `retry_class = None`. All writes land in ONE `with_immediate` envelope.
pub async fn cas_sent_not_found_to_manual_from_probe(
    pool: &SqlitePool,
    doc_id: DocumentId,
    fiscal_number: &str,
    attempt_no: i32,
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
) -> anyhow::Result<bool> {
    let fscl = fiscal_number.to_string();
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (1) Sent → RequiresManualReconciliation + node STOP_MODE + Critical operator-handoff
            // audit — the fiscal-critical writes, atomic with the trace completion below.
            match super::sent_not_found::sent_not_found_to_manual(tx, doc_id, &fscl).await {
                Ok(()) => {}
                Err(super::sent_not_found::SentNotFoundError::DocNotSent(_)) => {
                    // Someone else already moved the doc out of Sent — benign, no partial trail.
                    return Ok::<bool, anyhow::Error>(false);
                }
                Err(e) => return Err(anyhow::Error::new(e)),
            }

            // (2) Complete the recovery trace — server-side condition (DPS has no record). NOT a
            // retry: `retry_class = None` so no dispatcher re-drives it. R6 retired the two-tick
            // ErrorRetryable redrive; the doc is now terminal-manual (RMR), not an ER cohort member,
            // and `sent_not_found_to_manual` already wrote the Critical operator-handoff audit above.
            let n = transport_trace::complete_tx(
                tx,
                doc_id,
                attempt_no,
                transport_trace::AttemptCompletion {
                    wire_call_started_at: wire_started,
                    wire_call_finished_at: wire_finished,
                    outcome_kind: transport_trace::OutcomeKind::RetryableServer,
                    server_fiscal_no: None,
                    server_status_code: None,
                    error_kind: Some("LAST_CHK_NOTFOUND".to_string()),
                    error_message: Some(
                        "DPS last_chk returned NotFound for a Sent doc; escalated to RequiresManualReconciliation + STOP (issuance-ambiguous, no blind re-drive)".to_string()
                    ),
                    retry_class: None,
                },
            )
            .await?;
            if n != 1 {
                anyhow::bail!(
                    "transport_trace notfound completion: rows_affected = {n} (expected 1; doc {doc_id:?}, attempt_no = {attempt_no})"
                );
            }
            Ok::<bool, anyhow::Error>(true)
        })
    })
    .await
}

/// W11 PR-2b — SENT crash-recovery probe failure (TransportRetry /
/// DecodeEscalate / Unexpected ProbeOutcome variants).
///
/// Complete the in-flight `transport_trace` row with the supplied
/// outcome kind + emit `BOOT_SENT_PROBE_DEFERRED` audit.  **No state
/// transition** — doc stays in SENT; next boot tick re-attempts the
/// probe.  Single `with_immediate` envelope.
#[allow(clippy::too_many_arguments)]
pub async fn complete_probe_trace_no_state_change(
    pool: &SqlitePool,
    doc_id: DocumentId,
    attempt_no: i32,
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
    outcome_kind: transport_trace::OutcomeKind,
    failure_label: &'static str,
    failure_reason: &str,
) -> anyhow::Result<()> {
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    let reason_owned = failure_reason.to_string();
    let failure_label_owned = failure_label.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let n = transport_trace::complete_tx(
                tx,
                doc_id,
                attempt_no,
                transport_trace::AttemptCompletion {
                    wire_call_started_at: wire_started,
                    wire_call_finished_at: wire_finished,
                    outcome_kind,
                    server_fiscal_no: None,
                    server_status_code: None,
                    error_kind: Some(failure_label_owned.clone()),
                    error_message: Some(reason_owned.clone()),
                    retry_class: None,
                },
            )
            .await?;
            if n != 1 {
                anyhow::bail!(
                    "transport_trace probe-failure completion: rows_affected = {n} (expected 1; doc {doc_id:?}, attempt_no = {attempt_no})"
                );
            }

            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-sent-probe-deferred",
                "attempt_no": attempt_no,
                "failure_label": failure_label_owned,
                "failure_reason": reason_owned,
                "rationale":
                    "last_chk probe failed mid-recovery; doc stays in SENT; next boot tick re-attempts",
            });
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                "BOOT_SENT_PROBE_DEFERRED",
                crate::db::models::enums::Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// M1-02 fix (architect ruling item 2(b), 2026-06-11) — SENT crash-recovery
/// probe `Mismatch` on a SUPERSEDED doc (its `lnd` < the FN's newest submitted
/// `lnd`).  A SENT doc was provably DPS-acked; a Mismatch here means a NEWER
/// submitted doc is now DPS's `last_chk` tip — NOT that this doc was lost.  So
/// it is **NOT** terminalised to `RequiresManualReconciliation`: complete the
/// in-flight probe trace (`RetryableServer`, carrying the DPS tip id for
/// forensics) + emit a `TIP_SUPERSEDED` audit, and leave the doc in SENT for
/// later doc-scoped confirmation (the deferred ER-probe / B1-v2 protocol;
/// monitoring v1's stuck-detector owns visibility).  No document-state CAS.
/// Single `with_immediate` envelope (the wire probe already ran outside it).
#[allow(clippy::too_many_arguments)]
pub async fn complete_probe_trace_tip_superseded(
    pool: &SqlitePool,
    doc_id: DocumentId,
    attempt_no: i32,
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
    actual_id: &str,
    doc_lnd: i64,
    max_submitted_lnd: i64,
) -> anyhow::Result<()> {
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    let actual_id_owned = actual_id.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let n = transport_trace::complete_tx(
                tx,
                doc_id,
                attempt_no,
                transport_trace::AttemptCompletion {
                    wire_call_started_at: wire_started,
                    wire_call_finished_at: wire_finished,
                    outcome_kind: transport_trace::OutcomeKind::RetryableServer,
                    server_fiscal_no: Some(actual_id_owned.clone()),
                    server_status_code: None,
                    error_kind: Some("LAST_CHK_TIP_SUPERSEDED".to_string()),
                    error_message: Some(format!(
                        "last_chk tip id={actual_id_owned} is a newer submitted doc \
                         (this doc lnd={doc_lnd} < max submitted lnd={max_submitted_lnd}); \
                         doc was DPS-acked and is superseded, NOT lost — held in SENT"
                    )),
                    retry_class: None,
                },
            )
            .await?;
            if n != 1 {
                anyhow::bail!(
                    "transport_trace tip-superseded completion: rows_affected = {n} (expected 1; doc {doc_id:?}, attempt_no = {attempt_no})"
                );
            }
            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-sent-mismatch-superseded",
                "attempt_no": attempt_no,
                "doc_lnd": doc_lnd,
                "max_submitted_lnd": max_submitted_lnd,
                "dps_tip_id": actual_id_owned,
                "rationale":
                    "SENT doc was DPS-acked; last_chk tip is a NEWER submitted doc — superseded, not lost; held in SENT for deferred doc-scoped confirmation (NOT RequiresManualReconciliation)",
            });
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                "TIP_SUPERSEDED",
                crate::db::models::enums::Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// The audit `event_type` of a question about a taken document answered with one of our own OLDER
/// taken documents: the `SENT` probe's ([`complete_probe_trace_last_chk_behind`]), the offline
/// drain's and the online send's own, told apart by `asked_by` ([`append_answer_behind_rows_tx`]).
pub const SENT_PROBE_LAST_CHK_BEHIND_EVENT: &str = "SENT_PROBE_LAST_CHK_BEHIND";

/// The audit `event_type` of a `SENT` document whose answer has been behind for
/// [`ANSWER_BEHIND_SHOWN_AFTER_SECS`]: one Warning row per document for its whole life. The problem
/// journal counts it as the tax service's, and its watchdog leaves such a document out.
pub const SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT: &str = "SENT_DOCUMENT_WAITS_ANSWER_BEHIND";

/// How long the tax service's answer may stay behind a `SENT` document before a person is shown it:
/// 15 minutes from the document's first [`SENT_PROBE_LAST_CHK_BEHIND_EVENT`] row
/// (`fiscal_documents::waiting_answer_behind`). A sign only: it bounds nothing.
pub const ANSWER_BEHIND_SHOWN_AFTER_SECS: i64 = 900;

/// The documents this run of the gateway has written [`SENT_PROBE_LAST_CHK_BEHIND_EVENT`] for: the
/// convergence tick asks again every pass, and the row is written once per document per run.
static BEHIND_AUDITED: std::sync::Mutex<std::collections::BTreeSet<[u8; 16]>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// SENT probe `Mismatch` whose returned check is a document of OURS the tax service took BEFORE this
/// one (`fiscal_documents::submitted_below_lnd_with_number`): the answer is behind our own proof (a
/// `SENT` document was answered with its number), it says nothing against the document. No
/// document-state change: the in-flight probe trace is completed (`RetryableServer`, carrying the
/// returned id) and [`SENT_PROBE_LAST_CHK_BEHIND_EVENT`] (Info) is written, once per document per
/// run; the document stays `SENT` and is asked about again on the next pass. Once the first of those
/// rows is [`ANSWER_BEHIND_SHOWN_AFTER_SECS`] old, [`SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT`]
/// (Warning) is written, once per document for good (asked of `audit_log` in the transaction that
/// writes it, not remembered). One `with_immediate` envelope; the wire probe already ran outside it.
#[allow(clippy::too_many_arguments)]
pub async fn complete_probe_trace_last_chk_behind(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    attempt_no: i32,
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
    actual_id: &str,
    doc_lnd: i64,
    returned_lnd: i64,
) -> anyhow::Result<()> {
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    let rows = AnswerBehindRows {
        fiscal_number: fiscal_number.to_string(),
        document_id: doc_id,
        held_in: DocState::Sent,
        attempt_no: Some(attempt_no),
        actual_id: actual_id.to_string(),
        doc_lnd,
        returned_lnd: Some(returned_lnd),
        answer: "own_behind",
        asked_by: "probe",
    };
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let n = transport_trace::complete_tx(
                tx,
                doc_id,
                attempt_no,
                rows.trace_completion(wire_started, wire_finished),
            )
            .await?;
            if n != 1 {
                anyhow::bail!(
                    "transport_trace last-chk-behind completion: rows_affected = {n} (expected 1; doc {doc_id:?}, attempt_no = {attempt_no})"
                );
            }
            append_answer_behind_rows_tx(tx, &rows).await
        })
    })
    .await?;
    answer_behind_rows_committed(doc_id);
    Ok(())
}

/// One answer that is behind a document of ours, as its rows tell it
/// ([`append_answer_behind_rows_tx`]). The SENT probe, the offline drain's confirmation
/// (`offline_sync::kvt2_confirm`) and the online send's own (`write_path::inline`) record the same
/// fact by the same rows.
pub(crate) struct AnswerBehindRows {
    pub(crate) fiscal_number: String,
    pub(crate) document_id: DocumentId,
    /// The state the document waits in (it is not changed).
    pub(crate) held_in: DocState,
    /// The question's own `transport_trace` row, where the asker keeps one.
    pub(crate) attempt_no: Option<i32>,
    /// The number the tax service named; empty — it named none ("no document of this register").
    pub(crate) actual_id: String,
    pub(crate) doc_lnd: i64,
    /// Our own older taken document it named; `None` — it named none (an empty answer, a code
    /// request of ours, a document a person ruled out).
    pub(crate) returned_lnd: Option<i64>,
    /// What came back instead of the document (`tax_answer::Reading::label`).
    pub(crate) answer: &'static str,
    /// `"probe"`, `"drain"`, or `"sale"` (the question right after an online send, whatever the
    /// document's type).
    pub(crate) asked_by: &'static str,
}

impl AnswerBehindRows {
    fn named_id(&self) -> Option<&str> {
        Some(self.actual_id.as_str()).filter(|id| !id.trim().is_empty())
    }

    /// How the question's own `transport_trace` row ends.
    pub(crate) fn trace_completion(
        &self,
        wire_call_started_at: String,
        wire_call_finished_at: String,
    ) -> transport_trace::AttemptCompletion {
        transport_trace::AttemptCompletion {
            wire_call_started_at,
            wire_call_finished_at,
            outcome_kind: transport_trace::OutcomeKind::RetryableServer,
            server_fiscal_no: self.named_id().map(str::to_string),
            server_status_code: None,
            error_kind: Some("LAST_CHK_BEHIND".to_string()),
            error_message: Some(match self.returned_lnd {
                Some(returned_lnd) => format!(
                    "last_chk returned id={}, our own older document \
                     (lnd={returned_lnd} < this doc lnd={}): the answer is behind; \
                     held in {}",
                    self.actual_id,
                    self.doc_lnd,
                    self.held_in.as_str(),
                ),
                None => format!(
                    "last_chk returned id={:?} (answer: {}), not this taken document \
                     (lnd={}): the answer is behind; held in {}",
                    self.actual_id,
                    self.answer,
                    self.doc_lnd,
                    self.held_in.as_str(),
                ),
            }),
            retry_class: None,
        }
    }
}

/// The audit rows of an answer that is behind: [`SENT_PROBE_LAST_CHK_BEHIND_EVENT`] (Info), once
/// per document per run, and [`SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT`] (Warning), once per
/// document for good, when `fiscal_documents::waiting_answer_behind` shows the document. The caller
/// calls [`answer_behind_rows_committed`] after its commit.
pub(crate) async fn append_answer_behind_rows_tx(
    tx: &mut WriteTxConn<'_>,
    rows: &AnswerBehindRows,
) -> anyhow::Result<()> {
    let entity_id = hex_lower(rows.document_id.as_bytes());
    let audited = BEHIND_AUDITED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(rows.document_id.as_bytes());
    if !audited {
        let held_in = rows.held_in.as_str();
        let payload = serde_json::json!({
            "document_id": entity_id,
            "branch": "c-sent-mismatch-behind",
            "asked_by": rows.asked_by,
            "attempt_no": rows.attempt_no,
            "doc_lnd": rows.doc_lnd,
            "actual_id_from_dps": rows.named_id(),
            "answer": rows.answer,
            "returned_lnd": rows.returned_lnd,
            "rationale": format!(
                "{held_in} doc was answered with its fiscal number; last_chk returned {} — the \
                 answer is behind, not a mismatch; held in {held_in}, asked again on the next pass",
                if rows.returned_lnd.is_some() {
                    "our own OLDER taken document"
                } else {
                    "what does not name it yet (see `answer`)"
                },
            ),
        });
        audit_log::append_tx(
            tx,
            "fiscal_document",
            &entity_id,
            SENT_PROBE_LAST_CHK_BEHIND_EVENT,
            Severity::Info,
            None,
            Some(&payload.to_string()),
        )
        .await?;
    }
    let Some(waits) = fiscal_documents::waiting_answer_behind(&mut **tx, &rows.fiscal_number)
        .await?
        .into_iter()
        .find(|d| d.document_id == rows.document_id && d.is_shown())
    else {
        return Ok(());
    };
    if audit_log::exists_tx(
        tx,
        "fiscal_document",
        &entity_id,
        SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT,
    )
    .await?
    {
        return Ok(());
    }
    let mut payload = serde_json::json!({
        "document_id": entity_id,
        "doc_lnd": waits.lnd,
        "doc_type": waits.doc_type.as_str(),
        "server_fiscal_no": waits.server_fiscal_no,
        "actual_id_from_dps": rows.named_id(),
        "answer": rows.answer,
        "asked_by": rows.asked_by,
        "first_behind_at": waits.first_behind_at,
        "age_secs": waits.age_secs,
    });
    if waits.blocks_z_report() {
        payload["blocks"] = serde_json::json!("Z_REPORT");
    }
    audit_log::append_tx(
        tx,
        "fiscal_document",
        &entity_id,
        SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT,
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// The transaction of [`append_answer_behind_rows_tx`] has committed: this run has written the
/// document's Info row. Never before the commit — a rolled-back row is written by the next pass.
pub(crate) fn answer_behind_rows_committed(doc_id: DocumentId) {
    BEHIND_AUDITED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(*doc_id.as_bytes());
}

/// The audit `event_type` of a `SENT` document completed because the tax service's latest check is
/// a newer element of our own chain ([`complete_sent_held_by_newer_chain_check`]).
pub const SENT_HELD_BY_NEWER_CHAIN_CHECK_EVENT: &str = "SENT_HELD_BY_NEWER_CHAIN_CHECK";

/// Is the check a `lastChk` probe got back (a `Mismatch`: not this document's id) a NEWER element of
/// our own chain — so that the tax service provably holds this submitted (`SENT` / `KVT1`)
/// document?  Used by the SENT probe ([`dispatch_sent_via_probe`]) and by the online-convergence
/// KVT1 handler on a superseded hold.
///
/// The decision is [`tip_consistency`] — the ONE shared "is the tax service's latest check our tip"
/// verdict of the boot tip guard and `admin recheck-tip` — plus "and it is not this document":
///
/// - `tip_consistency` is `Consistent` on a `Mismatch` only when `sha256(eContent(data_sign))`
///   equals our DELIVERED chain tip (`fiscal_documents::delivered_chain_tip_unsigned_xml_sha256`).
/// - The delivered tip lies at or above every submitted document (the undelivered tail starts
///   above the newest one), and this document is submitted (`SENT`, its server fiscal number
///   stamped at the `Sending → Sent` CAS); so a delivered tip that is not this document's own
///   content hash is a strictly NEWER element of the chain this document is on: a newer sale, or a
///   granted T=112 code request (a non-document seed).
/// - The tax service chain-checks every check it takes (`-12 ERROR_BAD_HASH_PREV` otherwise — the
///   T=112 request included, settled live, see `offline_code_replenish.rs`), so holding a newer
///   element of our chain means it holds every element below it — this document included.
///
/// One more proof, one link further: the check is a T=112 code request whose `<MAC>` IS our
/// delivered chain tip ([`code_request_chained_from`]).  That is an AMBIGUOUS code request (the tax
/// service processed it, its answer was lost, we recorded nothing — bd `PRRO_GATE-2ds`): its content
/// hash is no value of ours, but it names the element it chains from.  The tax service took it, so
/// it held what it chains from — our delivered tip, at or above this document — and, chain-checked
/// all the way down, this document.  Only a code request counts: its content is our own request
/// XML verbatim (live-proven, `offline_code_replenish.rs` step 6), and a code request is the one
/// check of ours that can become the tax service's latest without our ledger knowing.  The chain
/// DIVERGENCE it leaves (the tax service's tip is that request, ours is not) is unchanged and is not
/// this function's business: the next send earns `-12` and the operator's MacReseed takes the tip
/// the tax service names (bd `PRRO_GATE-3uo`).
///
/// A foreign or unreadable check, a check whose content is this document's own (under a different
/// id), or one that neither is nor (as a code request) chains from our delivered tip, is NOT a
/// proof: the caller keeps its existing arms.  Reads only; no network.
pub async fn held_by_newer_chain_check(
    pool: &SqlitePool,
    doc: &crate::db::repositories::fiscal_documents::DocumentRow,
    outcome: &super::last_chk_probe::ProbeOutcome,
) -> anyhow::Result<bool> {
    let super::last_chk_probe::ProbeOutcome::Mismatch { data_sign, .. } = outcome else {
        return Ok(false);
    };
    let Some(own) = doc.unsigned_xml_sha256 else {
        return Ok(false);
    };
    let content = prro_crypto::cms::signed_data::extract_econtent(data_sign).ok();
    let theirs: Option<[u8; 32]> = content
        .as_deref()
        .map(|content| Sha256::digest(content).into());
    if matches!(
        tip_consistency(pool, &doc.fiscal_number, outcome).await?,
        TipConsistency::Consistent { .. }
    ) {
        return Ok(theirs.is_some_and(|theirs| theirs != own));
    }
    // Not our tip: is it a code request chained FROM our delivered tip?
    let Some(chained_from) = content.as_deref().and_then(code_request_chained_from) else {
        return Ok(false);
    };
    if theirs.is_none_or(|theirs| theirs == own) {
        return Ok(false);
    }
    let delivered =
        fiscal_documents::delivered_chain_tip_unsigned_xml_sha256(pool, &doc.fiscal_number).await?;
    Ok(delivered.is_some_and(|tip| tip.as_slice() == chained_from.as_slice()))
}

/// The chain link a T=112 code request names: `Some(h)` when `content` is a code request
/// (`<C T='112'>`, the shape `transports::dps::t112::build_t112_request` emits) whose `<MAC>` is a
/// 32-byte hex hash; `None` for any other check, a genesis `<MAC></MAC>`, or malformed hex.  Pure.
pub fn code_request_chained_from(content: &[u8]) -> Option<[u8; 32]> {
    let text = std::str::from_utf8(content).ok()?;
    if !text.contains("<C T='112'>") {
        return None;
    }
    let start = text.rfind("<MAC>")? + "<MAC>".len();
    let hex = &text[start..start + text[start..].find("</MAC>")?];
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Complete a `SENT` document the tax service provably holds ([`held_by_newer_chain_check`]):
/// `SENT → KVT1 → KVT2 → ACK`.  No send — the only wire call was the probe, already made.
///
/// Its own `lastChk` answer can never come back (the tax service's latest check has moved on and
/// there is no lookup by id), so the `KVT1_RAW` evidence is the `lastChk` answer that proved it:
/// the tax service's latest check, a newer element of our chain.  The
/// [`SENT_HELD_BY_NEWER_CHAIN_CHECK_EVENT`] audit row says so, with that check's id and content hash.
///
/// Envelopes, each one short `BEGIN IMMEDIATE`, no IO inside:
/// 1. the probe's `transport_trace` row completed `OK` (with the id the tax service answered) +
///    the audit row — the document stays `SENT`;
/// 2. `kvt2_advance::advance_to_ack` from `Sent` — the online ladder's own confirmer: Envelope 1a
///    (`KVT1_RAW` + `Sent → Kvt1 → Kvt2`) and Envelope 2 (`stage_finalize`, `Kvt2 → Ack`).
///
/// A crash between them leaves `SENT` (the next start probes again and decides the same) or `KVT2`
/// (the start finalizes it locally).
#[allow(clippy::too_many_arguments)]
pub async fn complete_sent_held_by_newer_chain_check(
    pool: &SqlitePool,
    doc: &crate::db::repositories::fiscal_documents::DocumentRow,
    own_server_fiscal_no: &str,
    attempt_no: i32,
    dps_tip_id: &str,
    dps_tip_data_sign: &[u8],
    wire_call_started_at: &str,
    wire_call_finished_at: &str,
) -> anyhow::Result<()> {
    let doc_id = doc.document_id;
    let doc_lnd = doc.lnd;
    let tip_id = dps_tip_id.to_string();
    let own_sfn = own_server_fiscal_no.to_string();
    let tip_content = prro_crypto::cms::signed_data::extract_econtent(dps_tip_data_sign).ok();
    let tip_content_sha256 = tip_content
        .as_deref()
        .map(|content| hex_lower(&Sha256::digest(content)));
    // When the check is a code request (T=112): the element of ours its `<MAC>` chains from — the
    // forensic trail of the "chains from our tip" proof (an ambiguous T=112, see
    // `held_by_newer_chain_check`); `null` for any other check.
    let tip_code_request_chained_from = tip_content
        .as_deref()
        .and_then(code_request_chained_from)
        .map(|h| hex_lower(&h));
    let wire_started = wire_call_started_at.to_string();
    let wire_finished = wire_call_finished_at.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let n = transport_trace::complete_via_recovery_tx(
                tx,
                doc_id,
                attempt_no,
                &tip_id,
                &wire_started,
                &wire_finished,
            )
            .await?;
            if n != 1 {
                anyhow::bail!(
                    "transport_trace chain-proof completion: rows_affected = {n} (expected 1; doc \
                     {doc_id:?}, attempt_no = {attempt_no})"
                );
            }
            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-sent-mismatch-held-by-newer-chain-check",
                "attempt_no": attempt_no,
                "doc_lnd": doc_lnd,
                "server_fiscal_no": own_sfn,
                "dps_tip_id": tip_id,
                "dps_tip_content_sha256": tip_content_sha256,
                "dps_tip_code_request_chained_from": tip_code_request_chained_from,
                "kvt1_raw_is": "the tax service's latest check (a newer element of our chain), not this document's own lastChk answer",
                "rationale":
                    "SENT doc: the tax service's latest check is our delivered chain tip, or a code request chained from it, strictly newer than this document; it chain-checks every check it takes, so it holds this document — completed SENT -> ACK, no send",
            });
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                SENT_HELD_BY_NEWER_CHAIN_CHECK_EVENT,
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await?;
    crate::services::write_path::kvt2_advance::advance_to_ack(
        pool,
        doc_id,
        dps_tip_data_sign.to_vec(),
        own_server_fiscal_no,
        DocState::Sent,
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!("chain-proven SENT doc {doc_id:?} -> ACK: {e}"))
}

/// W9 freeze §4.6 (HIGH 6 fix option A) — passive hold for `Kvt1`
/// docs.  No DPS call; no state mutation; no `transport_trace`
/// write.  Single audit-row INSERT documenting that this Kvt1
/// doc is held under passive observation only.
///
/// **Why no state change.**  Per W0-1 §2.1, `Kvt1 → Kvt2` requires
/// authoritative DPS evidence (the second receipt).  The DPS proto
/// surface as inspected during the W0b gate decision
/// (`docs/superpowers/specs/2026-05-14-m3b-w0b-w12-gate-decision.md`)
/// does not produce per-doc KVT2 evidence for arbitrary stale Kvt1
/// rows: `status_rro` / `infoRro` are RRO-wide aggregates, and
/// `lastChk(fn_sign)` returns evidence ONLY for the latest doc on
/// the FN (insufficient for a stale doc that's no longer the
/// latest).  W0b verdict is scoped YES: M3b's W12 confirmation
/// step (in-drain `lastChk` after `stage_send(doc_i)`) advances
/// the **currently-being-drained** doc through `Kvt1 → Kvt2 →
/// Ack`; this `passive_hold_kvt1` helper continues to handle
/// stale / pre-existing / random-boot-time Kvt1 docs that fall
/// outside the W9 drain window.  Resolving those is M3c/M4 scope
/// or operator-driven manual reconciliation.
///
/// **M3a follow-up — age-based severity escalation.**  Senior-review
/// finding noted that an unbounded passive hold can mask a genuinely
/// stuck doc: if DPS never delivers the second receipt, the doc
/// stays in Kvt1 forever and the only operator-visible signal is a
/// stream of identical `INFO`-severity audit rows on every reboot.
/// We compute the time the doc has been in Kvt1 (from
/// `fiscal_documents.first_kvt1_at`, the dedicated column added in
/// M3b W3 migration 014 — pre-W3 the code read `updated_at` as a
/// proxy via the `fd_updated_at` trigger) and escalate audit
/// severity:
///   - age `< 1h`              → `Severity::Info`     (normal hold window)
///   - age `1h ..< 24h`        → `Severity::Warning`  (operator should investigate)
///   - age `>= 24h`            → `Severity::Error`    (likely stuck; manual reconciliation indicated)
///
/// The age in seconds and the `first_kvt1_at` timestamp are also
/// emitted in the payload so log-aggregation queries don't need
/// to join back to `fiscal_documents`.
pub async fn passive_hold_kvt1(pool: &SqlitePool, doc_id: DocumentId) -> anyhow::Result<()> {
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // LOW 4 fix: defensive state validation.  The helper
            // emits a forensic audit claiming the doc is in Kvt1;
            // firing on a non-Kvt1 doc would produce a misleading
            // audit trail.  W9.3 dispatch will guard this externally
            // too, but in-helper check hardens against ad-hoc
            // admin / test callers.
            //
            // **M3b W3** — read `first_kvt1_at` (dedicated column
            // added in migration 014) instead of `updated_at`.
            // PR #45's `updated_at` proxy worked under M3a's "no
            // other UPDATE during Kvt1 hold" property, but the
            // dedicated column makes the Kvt1-entry timestamp
            // unambiguous and decouples it from the
            // `fd_updated_at` trigger.  Stamped automatically by
            // `fiscal_documents::transition_state` on every
            // `to == Kvt1` CAS (W3 extension, COALESCE semantics
            // preserve the timestamp on idempotent re-entry).
            //
            // The column is nullable for non-Kvt1 rows; on Kvt1 rows
            // post-migration 014 it is ALWAYS populated (either by
            // the W3 transition_state stamp or by the migration
            // backfill from `updated_at`).  We read as
            // `Option<String>` and treat `None` as a database-shape
            // regression: degrade to age=0 + Info severity rather
            // than crashing boot reconcile (consistent with PR #45
            // unparseable-timestamp fallback policy).
            let (state, first_kvt1_at_text): (String, Option<String>) = sqlx::query_as(
                "SELECT state, first_kvt1_at FROM fiscal_documents WHERE document_id = ?",
            )
            .bind(DbDocumentId(doc_id))
            .fetch_one(&mut **tx)
            .await?;
            anyhow::ensure!(
                state == "KVT1",
                "passive_hold_kvt1: doc not in Kvt1 (got {state})"
            );

            // SQLite `CURRENT_TIMESTAMP` format: `YYYY-MM-DD HH:MM:SS`
            // (UTC, no T separator, no Z suffix).  If the column is
            // NULL (database-shape regression — should be impossible
            // post-W3 migration on a doc in Kvt1) or parsing fails,
            // we fall back to age=0 + Info severity rather than
            // crashing the boot reconcile; the audit row still emits
            // so the operator gets the signal.
            let timestamp_for_audit = first_kvt1_at_text.clone().unwrap_or_default();
            let (kvt1_age_seconds, severity) = age_and_severity_for_kvt1(
                first_kvt1_at_text.as_deref().unwrap_or(""),
                chrono::Utc::now(),
            );

            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-kvt1",
                // M3b W0b verdict: KVT2 evidence is achievable only
                // for the doc CURRENTLY being drained (W12 in-drain
                // lastChk after stage_send(doc_i)).  This helper
                // covers stale / pre-existing / random-boot-time
                // Kvt1 docs that are NOT in the active drain window
                // — their KVT2 resolution is M3c/M4 scope or
                // operator manual reconciliation.
                "deferred_to": "M3c/M4 or operator manual reconciliation (out of W9 drain window; W12 covers only the current drain doc)",
                "first_kvt1_at": timestamp_for_audit,
                "kvt1_age_seconds": kvt1_age_seconds,
                "severity_threshold": severity.as_str(),
            });
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                "BOOT_KVT1_HOLD_DEFERRED",
                severity,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// Bucket the Kvt1 hold age into a severity level.  Pulled out as a
/// free function so the boundary logic is unit-testable without an
/// in-memory pool.  Returns `(age_seconds, severity)`; on parse
/// failure of `first_kvt1_at_text` returns `(0, Severity::Info)` —
/// preferring to emit the audit row with a degraded signal over
/// crashing boot reconcile on a malformed timestamp.
///
/// Thresholds:
///   - `age < 3600s`     → `Severity::Info`
///   - `3600 ≤ age < 86400` → `Severity::Warning`
///   - `age ≥ 86400`     → `Severity::Error`
///
/// Negative ages (clock skew, e.g. the row's `first_kvt1_at` is in
/// the future relative to `now`) are clamped to 0.
///
/// **W3 (M3b)**: parameter renamed from `updated_at_text` to
/// `first_kvt1_at_text` to reflect the W3 column switch (was a
/// `fiscal_documents.updated_at` proxy pre-W3; now reads the
/// dedicated `first_kvt1_at` column populated by migration 014 +
/// `fiscal_documents::transition_state` Kvt1 arm stamp).
fn age_and_severity_for_kvt1(
    first_kvt1_at_text: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> (i64, crate::db::models::enums::Severity) {
    use crate::db::models::enums::Severity;
    // SQLite default datetime format used by `CURRENT_TIMESTAMP`.
    let parsed = chrono::NaiveDateTime::parse_from_str(first_kvt1_at_text, "%Y-%m-%d %H:%M:%S")
        .map(|naive| naive.and_utc())
        // Also accept RFC3339 / ISO-8601 (Z-suffixed or `+00:00`),
        // so test fixtures or future migrations that store the
        // timestamp in that form keep working without
        // round-tripping through the SQLite default format.
        .or_else(|_| {
            chrono::DateTime::parse_from_rfc3339(first_kvt1_at_text)
                .map(|dt| dt.with_timezone(&chrono::Utc))
        });
    let Ok(kvt1_at) = parsed else {
        return (0, Severity::Info);
    };
    let age_seconds = (now - kvt1_at).num_seconds().max(0);
    let severity = if age_seconds >= 86_400 {
        Severity::Error
    } else if age_seconds >= 3_600 {
        Severity::Warning
    } else {
        Severity::Info
    };
    (age_seconds, severity)
}

/// W9.3 — per-FN decision-tree dispatch.  Closed-enum outcome lets
/// the caller (`App::reconcile_pending`) accumulate per-FN
/// histograms without re-reading the DB.
///
/// Size delta tolerated (W14a-2b NIT-C5-5 added 2 more `usize`
/// counters to `DispatchHistogram`): `Reconciled` carries the
/// histogram inline, dwarfing the small unit-like variants
/// (`Bootstrapped` / `OfflineRefusal`).  Boxing the histogram would
/// trade allocation cost on every call for memory savings; current
/// call-path is hot enough that staying inline is the right tradeoff.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum BranchOutcome {
    /// (a) FN row absent → upsert_initial executed.
    Bootstrapped,
    /// (b) FN row + mode=Online + no pending docs → idempotent no-op.
    IdempotentNoop,
    /// (c) FN row + pending docs → per-doc dispatch executed.  W9.4
    /// (M1 + L1 fix): carries per-DocState histogram + sub-branch
    /// tag (c vs e1 cascade).
    Reconciled {
        histogram: DispatchHistogram,
        sub_branch: SubBranch,
    },
    /// (d) M3b W7b update (2026-05-16): mode == `GoingOnline` at boot.
    /// The CALLER decides fatality (**RS-1 F7, 2026-05-30**): the ctx-free
    /// boot-gate (`reconcile_pending`, `deps == None`) fails-closed and
    /// surfaces `BootError::OfflineModeRefusal`; the runtime path
    /// (`reconcile_pending_with`, `deps == Some`) DEFERS this FN to the W9
    /// drain loop — records it in `branch_d_offline_refusal` and continues
    /// the other FNs.  Pre-W7b this also covered `Offline` / `GoingOffline`,
    /// but those modes now fall through to per-doc dispatch via W7b's
    /// `dispatch_post_sign` (see `dispatch_pending_doc::DocState::Signed`
    /// and `dispatch_prepared_via_chain`).  `GoingOnline` stays this
    /// branch's outcome because that's W9 backlog-drain territory.
    OfflineRefusal {
        observed_mode: NodeMode,
    },
    /// (e2) Mid-transition shift orphan with no matching pending
    /// doc → shift→Error + node_state.shift_state→Closed.  Carries
    /// the count of orphans resolved (one FN may have multiple).
    OrphanShiftResolved {
        orphans_resolved: usize,
    },
    /// (f) Mode ∈ {Blocked, StopMode, CryptoDegraded} → preserved.
    PreservedBlocked,
    PreservedStopMode,
    PreservedCryptoDegraded,
    /// (f4) sweep SW-1 — shift_state==RMR (a manual-reconciliation-halted FN)
    /// while mode ∈ {Online, Offline, GoingOffline} (the Batch-C convergence /
    /// boot-KVT2 escalation leaves mode; GoingOnline+RMR is branch (d)).  Boot
    /// PRESERVES it — no per-doc dispatch — until operator resolution.  No wire,
    /// no doc-state transition.  Mirrors the drain's AUD-K8-1 re-entry guard.
    PreservedManualRecon,
    /// (a-block) NC-03 (external-critic FT, adjudicated 2026-06-11): the FN's
    /// `node_state` row was absent BUT the `fiscal_documents` ledger survived
    /// (partial restore / corruption / rebaseline).  Branch (a) did NOT silently
    /// bootstrap a fresh FN — it reconstructed the LND allocator
    /// (`next_lnd = MAX(lnd)+1`), projected the MAC seed from the last ACK, and
    /// BLOCKED the node with a CRITICAL audit.  No wire, no doc-state transition.
    BlockedLedgerWithoutNodeState,
}

impl BranchOutcome {
    /// W9.4 fix (N2) — stable string tag for this branch, used in
    /// audit payloads and operator-facing tooling.  Single source of
    /// truth — adding a new variant requires extending this map AND
    /// the corresponding audit-emission paths in
    /// `run_boot_reconciliation`.
    pub fn branch_tag(&self) -> &'static str {
        match self {
            BranchOutcome::Bootstrapped => "a",
            BranchOutcome::IdempotentNoop => "b",
            BranchOutcome::Reconciled { sub_branch, .. } => sub_branch.as_str(),
            BranchOutcome::OfflineRefusal { .. } => "d",
            BranchOutcome::OrphanShiftResolved { .. } => "e2",
            BranchOutcome::PreservedBlocked => "f1",
            BranchOutcome::PreservedStopMode => "f2",
            BranchOutcome::PreservedCryptoDegraded => "f3",
            BranchOutcome::PreservedManualRecon => "f4",
            BranchOutcome::BlockedLedgerWithoutNodeState => "a-block",
        }
    }

    /// PR-B (RS-4 audit pass-2, architect trigger-scope ruling 2026-06-11) —
    /// did this FN's boot reconciliation complete an answered DPS wire exchange?
    /// Only the per-doc dispatch path (branch (c)/(e1) → [`Reconciled`]) can
    /// touch the wire; every other branch (Bootstrapped / IdempotentNoop /
    /// OfflineRefusal / OrphanShiftResolved / Preserved*) does no DPS call, so
    /// it answers `false`.  See [`DispatchHistogram::answered_wire_contact`] for
    /// the per-bucket classification and the gate rationale.
    ///
    /// [`Reconciled`]: BranchOutcome::Reconciled
    pub fn answered_wire_contact(&self) -> bool {
        match self {
            BranchOutcome::Reconciled { histogram, .. } => histogram.answered_wire_contact(),
            _ => false,
        }
    }
}

/// W9 freeze §3 + §4 — per-FN decision tree.
///
/// Reads `node_state::get(pool, fn_id)` + pending-doc list, dispatches
/// to one of branches (a)–(f) per the partition matrix in §3.7.
/// Returns the [`BranchOutcome`] so the caller can aggregate without
/// re-reading the DB.
///
/// **Branch (d) — GoingOnline refusal** (M3b W7b update,
/// 2026-05-16).  Returns `BranchOutcome::OfflineRefusal {
/// observed_mode }` rather than erroring directly; the caller
/// decides fatality.  The ctx-free boot-gate (`App::reconcile_pending`,
/// `deps == None`) maps this to `BootError::OfflineModeRefusal` and
/// fails-fast on the first GoingOnline FN.  **RS-1 F7 (2026-05-30):**
/// the runtime path (`reconcile_pending_with`, `deps == Some`) instead
/// DEFERS the GoingOnline FN to the W9 drain loop (records it, continues
/// the other FNs) so one transitioning FN cannot deny the runtime to all
/// the rest.  Pre-W7b this also covered Offline
/// / GoingOffline (per freeze §13.3); post-W7b those modes fall
/// through to the per-doc dispatch loop where the W7b post-sign
/// dispatcher (`services::write_path::dispatch::dispatch_post_sign`)
/// routes SIGNED / PREPARED docs to `stage_offline_ack::run` for
/// local fiscalisation.  Only `GoingOnline` (W9 backlog-drain
/// territory) still aborts boot at this branch — boot reconciliation
/// defers to W9's drain loop for those FNs.
///
/// **Branch (c)/(e1) — per-doc dispatch scope.**  W9.3 ships the
/// dispatch shell that loops `list_pending_for_fn` in
/// `(lnd, created_at, document_id)` order.  Per-DocState routing:
///
///   | DocState        | action (ctx-free / ctx-wired, post-W7b)|
///   | --------------- | -------------------------------------- |
///   | `Sending`       | `resume_sending_to_error_retryable`    |
///   | `Kvt1`          | `passive_hold_kvt1`                    |
///   | `Encrypted`     | transition → ErrorRetryable + audit    |
///   | `Kvt2`          | `stage_finalize::run` (W8; no ctx)     |
///   | `Prepared`      | deps=None: DEFERRED audit; deps=Some:  |
///   |                 | `dispatch_prepared_via_chain` →        |
///   |                 | stage_sign → **W7b post-sign           |
///   |                 | dispatcher** → stage_send OR           |
///   |                 | stage_offline_ack (per node mode)      |
///   | `Signed`        | deps=None: DEFERRED audit; deps=Some:  |
///   |                 | **W7b post-sign dispatcher** routes by |
///   |                 | node mode (Online → stage_send;        |
///   |                 | Offline/GoingOffline → stage_offline_ack;|
///   |                 | non-routable modes → typed refusal)    |
///   | `Sent`          | DEFERRED audit / `dispatch_sent_via_probe` |
///   | `ErrorRetryable`| DEFERRED audit / `dispatch_error_retryable_by_class` |
///
/// Ctx-needy DocStates (Prepared/Signed/Sent/ErrorRetryable) emit
/// `BOOT_DISPATCH_DEFERRED` WARN per occurrence so operators see the
/// docs that the boot tick observed but couldn't drive forward.
/// W11+ runtime composition will wire the missing dispatches; until
/// then those docs stay in their source state.
///
/// **Module-level enforcement of ADR-M3-A10 (since M3b W2).**  The
/// first parameter is a `&ReconcileGuard<'_>` lock-token proving the
/// caller holds (or is exempt from, via the test seam) the App
/// reconcile mutex.  Production callers obtain the token from
/// `App::reconcile_pending_inner` after `reconcile_mutex.lock().await`;
/// the token's lifetime ties to the `MutexGuard`, so mutex release
/// follows token drop.  Integration tests use
/// `ReconcileGuard::for_integration_test_only()` (explicit test seam;
/// see `guard.rs` for the contract).  Token does not change
/// behaviour — its sole purpose is to enforce at compile time that
/// no caller can invoke `run_boot_reconciliation` while bypassing the
/// App mutex.  Closes the bypass left over from M3a HP2.
/// **M3b W12 Post-Closure Hardening Phase 3 / REC-3 (2026-05-24)** —
/// scan `transport_trace` for orphan rows (allocated by Envelope 1c-pre
/// but never completed) that pre-date `ttl_secs` before now.  Close
/// each з `outcome_kind=SystemCrash` + emit `TRANSPORT_TRACE_ORPHAN_
/// CLOSED` Info audit.
///
/// **Scenario**: SentReplay path в `services/offline_sync/kvt2_confirm.
/// rs::commit_sent_replay_envelope_1c_pre` allocates `transport_trace`
/// row BEFORE DPS lastChk wire call.  If process crashes mid-call
/// (SIGKILL / OOM / power loss), row stays in `Allocated` state
/// (`outcome_kind = NULL`).  Next-tick SentReplay re-allocates a fresh
/// row; orphan persists forever без this scanner.
///
/// **TTL buffer (default 60s)**: in-flight DPS calls на graceful-
/// shutdown boundary may have started seconds before App restart;
/// `ttl_secs` guards against false-positive close of legitimately
/// in-flight rows that started right before App init started its own
/// timer.  60s default = upper bound на typical DPS call duration +
/// generous buffer.
///
/// **Atomicity (I4)**: per-row `with_immediate` envelope — each orphan
/// closed з 1 UPDATE + 1 audit row.  Crash mid-scan leaves
/// partially-closed traces; next boot scanner pass re-processes the
/// remainder.  Idempotent (already-closed rows excluded by `WHERE
/// outcome_kind IS NULL` predicate).
///
/// **Returns**: number of orphan rows closed (for boot summary +
/// operator analytics).
pub async fn close_orphan_transport_traces(
    pool: &SqlitePool,
    ttl_secs: i64,
) -> anyhow::Result<usize> {
    use crate::db::repositories::transport_trace;
    use crate::db::tx::with_immediate;

    // Snapshot orphan candidate rows pre-scan.  Per-row close envelopes
    // avoid single-large-tx amplification (rare-event scanner) + give
    // operator per-row audit visibility.
    let orphans: Vec<(Vec<u8>, i32, String)> = sqlx::query_as(
        "SELECT document_id, attempt_no, started_at \
         FROM transport_trace \
         WHERE outcome_kind IS NULL \
           AND started_at < datetime('now', ?) \
         ORDER BY started_at",
    )
    .bind(format!("-{ttl_secs} seconds"))
    .fetch_all(pool)
    .await?;

    let mut closed_count = 0usize;
    let now_iso = iso8601_now();
    for (doc_id_bytes, attempt_no, started_at) in &orphans {
        // Doc ID from BLOB → DocumentId.
        let doc_id_arr: [u8; 16] = doc_id_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!(
                "boot orphan scanner: transport_trace.document_id length != 16 для started_at={started_at}"
            ))?;
        let doc_id = crate::db::models::ids::DocumentId::from_bytes(doc_id_arr);
        let id_hex = hex_lower(doc_id_bytes);
        let payload = serde_json::json!({
            "document_id": id_hex,
            "attempt_no": attempt_no,
            "started_at": started_at,
            "closed_at": now_iso,
            "outcome_kind": transport_trace::OutcomeKind::SystemCrash.as_str(),
            "reason": "Process exited mid-wire-call; no outcome captured (boot scanner)",
            "ttl_secs": ttl_secs,
        });
        let payload_owned = payload.to_string();
        let id_hex_owned = id_hex.clone();
        let started_at_owned = started_at.clone();
        let now_iso_owned = now_iso.clone();
        let attempt_no_owned = *attempt_no;
        with_immediate(pool, move |tx| {
            Box::pin(async move {
                // (a) Close orphan з SystemCrash outcome.  Use the
                // original started_at as wire_call_started_at (best-
                // effort recovery — actual call may have started slightly
                // later, but DDL CHECK requires all 4 completion fields
                // NOT NULL).
                let rows = sqlx::query(
                    "UPDATE transport_trace SET \
                        completed_at = ?, \
                        wire_call_started_at = ?, \
                        wire_call_finished_at = ?, \
                        outcome_kind = 'SYSTEM_CRASH', \
                        error_kind = 'ORPHANED_AT_BOOT_RECOVERY', \
                        error_message = 'Process exited mid-wire-call; no outcome captured' \
                     WHERE document_id = ? AND attempt_no = ? AND outcome_kind IS NULL",
                )
                .bind(&now_iso_owned)
                .bind(&started_at_owned)
                .bind(&now_iso_owned)
                .bind(DbDocumentId(doc_id))
                .bind(attempt_no_owned)
                .execute(&mut **tx)
                .await?
                .rows_affected();
                // rows_affected==0 means another writer closed it
                // between SELECT and UPDATE — race-safe skip (idempotent).
                if rows == 0 {
                    return Ok::<bool, anyhow::Error>(false);
                }
                // (b) Audit row.
                audit_log::append_tx(
                    tx,
                    "transport_trace",
                    &id_hex_owned,
                    "TRANSPORT_TRACE_ORPHAN_CLOSED",
                    crate::db::models::enums::Severity::Info,
                    None,
                    Some(&payload_owned),
                )
                .await?;
                Ok(true)
            })
        })
        .await?;
        closed_count += 1;
    }
    Ok(closed_count)
}

/// X1 (Phase-3 U1) — production runtime DETECTOR for the #192/P1 ledger-only
/// pin: after the runtime reconciliation pass, no doc may rest in a
/// non-terminal pipeline state (`PREPARED`/`SIGNED`/`ENCRYPTED`/`SENDING`) on
/// a SETTLED FN.  Until now that invariant was enforced only by the
/// test-gated `invariant_scan` (zero prod callers); this is its cheap
/// prod-compilable subset.
///
/// - **Mode-gated**: only FNs settled in `Online`/`Offline` are scanned.
///   `GoingOnline` docs are deferred to the W9 drain loop (branch d) and
///   `Blocked`/`StopMode`/`CryptoDegraded` are operator-recoverable
///   short-circuits (branch f) — resting docs there are TRANSIENT, and
///   flagging them would be a false alarm (the same SETTLED gate the fuzzer's
///   scan uses).
/// - **Detector, not repairer**: no state transition, no abort (that is
///   #192/P1 fix territory), no boot failure (Frozen #9 — one stuck doc must
///   not take the node down).  Surfaces each stuck doc as a CRITICAL
///   `BOOT_STUCK_NON_TERMINAL_DOC` audit row + `tracing::error` and returns
///   the count for [`ReconciliationSummary::stuck_non_terminal_docs`].
/// - Reuses [`fiscal_documents::list_pending_for_fn`] (the boot enumerator)
///   and filters to the pre-send states — no new SQL surface.
///
/// **Returns**: number of stuck docs found (0 on a healthy FN).
pub async fn run_stuck_doc_guard(pool: &SqlitePool, fiscal_number: &str) -> anyhow::Result<usize> {
    let Some(ns) = crate::db::repositories::node_state::get(pool, fiscal_number).await? else {
        return Ok(0);
    };
    if !matches!(ns.mode, NodeMode::Online | NodeMode::Offline) {
        return Ok(0);
    }
    let stuck: Vec<_> = fiscal_documents::list_pending_for_fn(pool, fiscal_number)
        .await?
        .into_iter()
        .filter(|d| {
            matches!(
                d.state,
                DocState::Prepared | DocState::Signed | DocState::Encrypted | DocState::Sending
            )
        })
        .collect();
    for doc in &stuck {
        let doc_hex = hex_lower(doc.document_id.as_bytes());
        tracing::error!(
            fiscal_number,
            document_id = %doc_hex,
            state = doc.state.as_str(),
            lnd = doc.lnd,
            "X1 ledger-pin guard: doc rests NON-TERMINAL on a settled FN after \
             reconciliation — a leaked write-path artifact (the #192/P1 class); \
             operator resolution required"
        );
        let payload = format!(
            r#"{{"fiscal_number":"{fiscal_number}","state":"{}","lnd":{}}}"#,
            doc.state.as_str(),
            doc.lnd
        );
        audit_log::append(
            pool,
            "fiscal_document",
            &doc_hex,
            "BOOT_STUCK_NON_TERMINAL_DOC",
            Severity::Critical,
            None,
            Some(&payload),
        )
        .await?;
    }
    Ok(stuck.len())
}

/// An NC-03 payload with `shifts_not_closed` added when there is a list (more than one row not
/// closed); unchanged otherwise.
fn with_shifts_not_closed(
    mut payload: serde_json::Value,
    list: Option<&serde_json::Value>,
) -> serde_json::Value {
    if let (Some(list), Some(map)) = (list, payload.as_object_mut()) {
        map.insert("shifts_not_closed".to_string(), list.clone());
    }
    payload
}

/// NC-03 recovery — reconstruct a LOST `node_state` row from the surviving ledger.
///
/// (external-critic FT, adjudicated 2026-06-11; AUD-L6-1 2026-06-14; SEAM-D-1 2026-06-12.)
/// When `node_state` is absent but `fiscal_documents` holds ANY row, node_state was LOST while the
/// ledger SURVIVED (partial restore / corruption / rebaseline) — NOT a fresh FN. A silent bootstrap
/// would reset the LND allocator to 1 (the allocator reads `node_state.next_lnd`) → the next write
/// duplicates lnd / forks the MAC chain. Reconstruct the allocator (`next_lnd = MAX(lnd)+1`) + project
/// the MAC seed from the ACTIVE chain tip (`active_chain_tip_unsigned_xml_sha256`, AUD-L6-1 lineage but
/// rewind-aware per bd PRRO_GATE-2nk: a `NotAcceptedOffline`-superseded held doc yields its own
/// `previous_hash`, NOT its resurrected hash; NOT the ACK-only tail), surface any surviving OPEN shift
/// in the CRITICAL audit (SEAM-D-1: it is NOT
/// auto-recovered), then BLOCK. One `with_immediate` envelope; the transient `Online` is never
/// observable (boot runs before ingress).
///
/// Returns `true` when it reconstructed (ledger non-empty), `false` when the ledger is empty (a
/// genuinely fresh FN — the caller keeps the original bootstrap). Extracted from branch-(a) so the
/// S7-1 boot-first reservation pass (§7.2 step 3) can invoke the SAME repair for a deferred FN —
/// UNFENCED there because a live PENDING reservation is EXPECTED during it (fencing this write would
/// strand the deferred apply — S7-2 exclusion).
///
/// **`restore`** (CS-3 S7-1 A3 cutover fix, external review): branch-(a) passes `None` — node ends
/// **BLOCKED**, `active_delivery_reservation_id = NULL` (a lost node_state with no surviving
/// reservation is operator-led). The reservation pass passes `Some(reservation_id)` for a deferred FN
/// whose active reservation survived: the node's authority columns are restored **in the same tx** to
/// that reservation's captured `authorized_generation` + pointer, and the node ends **STOP_MODE** (not
/// BLOCKED) — WITHOUT this, both `apply_outcome` and `complete_operator_pending` fail the identical
/// generation/pointer CAS forever and the reservation is unrecoverable (the "operator-led" path is a
/// dead end). Single active reservation per FN (the §3.1 fence) + node_state loss (no other survivor)
/// ⇒ no fork / no stale-generation collision.
pub(crate) async fn reconstruct_lost_node_state(
    pool: &SqlitePool,
    fiscal_number: &str,
    restore: Option<crate::db::repositories::delivery_reservation::ReservationId>,
) -> anyhow::Result<bool> {
    use crate::db::repositories::{fiscal_documents, node_state};

    let Some(max_lnd) = fiscal_documents::max_lnd_any_state(pool, fiscal_number).await? else {
        return Ok(false); // empty ledger → genuinely fresh FN (caller bootstraps)
    };
    let next_lnd = max_lnd + 1;
    // bd PRRO_GATE-2nk — project the ACTIVE chain tip, NOT merely the last issued doc's hash: after a
    // `NotAcceptedOffline` rewind the tip is the held doc's own `previous_hash` (which may be a non-doc
    // T=112 seed), and last_issued would resurrect the rewound-away doc. `active_chain_tip` reads the
    // rewind target directly from the superseded doc.
    let projected_seed: Option<[u8; 32]> =
        match fiscal_documents::active_chain_tip_unsigned_xml_sha256(pool, fiscal_number).await? {
            Some(bytes) => Some(<[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
                anyhow::anyhow!(
                    "AUD-L6-1: active chain tip for FN {fiscal_number} is not 32 bytes — corrupted \
                     MAC seed, refusing to project"
                )
            })?),
            None => None,
        };
    let surviving_open_shift =
        match crate::db::repositories::shifts::active_shift_for_fn(pool, fiscal_number).await? {
            Some((id_bytes, state)) => serde_json::json!({
                "shift_id": hex_lower(&id_bytes),
                "state": state,
            }),
            None => serde_json::Value::Null,
        };
    // Design "a new shift during a long outage", slice 4: with more than one row not closed (a
    // detached shift beside the current one — closed offline, not yet delivered), EVERY such row
    // is listed, oldest first, under `shifts_not_closed`: the operator reconciles them all. The
    // key is absent otherwise, so the payload of a register without a detached shift is
    // byte-identical to what it was.
    let not_closed =
        crate::db::repositories::shifts::not_closed_shifts_for_fn(pool, fiscal_number).await?;
    let shifts_not_closed = (not_closed.len() > 1).then(|| {
        serde_json::Value::Array(
            not_closed
                .iter()
                .map(|(id_bytes, state)| {
                    serde_json::json!({ "shift_id": hex_lower(id_bytes), "state": state })
                })
                .collect(),
        )
    });
    let fn_owned = fiscal_number.to_string();
    // The branch-(a) BLOCKED payload — kept byte-identical (existing NC-03 tests pin it).
    let blocked_payload = with_shifts_not_closed(
        serde_json::json!({
            "fiscal_number": fiscal_number,
            "branch": "a-block",
            "recovered_next_lnd": next_lnd,
            "max_ledger_lnd": max_lnd,
            "mac_seed_projected": projected_seed.is_some(),
            // SEAM-D-1: non-null ⇒ a surviving OPEN shift the operator MUST reconcile before unblocking.
            "surviving_open_shift": surviving_open_shift.clone(),
            "rationale":
                "node_state row LOST while the fiscal_documents ledger SURVIVED — LND allocator + MAC seed reconstructed from the ledger; node BLOCKED (no silent bootstrap, no trading until an operator clears the block). If surviving_open_shift is non-null, the operator MUST reconcile that shift before clearing the block — it is surfaced here, NOT auto-recovered.",
        }),
        shifts_not_closed.as_ref(),
    );
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            node_state::upsert_initial_tx(
                tx,
                &fn_owned,
                NodeMode::Online,
                ShiftState::Closed,
                next_lnd,
            )
            .await?;
            if let Some(seed) = projected_seed {
                node_state::update_last_known_xml_sha_tx(tx, &fn_owned, &seed).await?;
            }
            match restore {
                None => {
                    let blocked = node_state::set_mode_blocked_tx(tx, &fn_owned).await?;
                    anyhow::ensure!(
                        blocked,
                        "NC-03: node_state row vanished mid-bootstrap for FN {fn_owned}"
                    );
                    audit_log::append_tx(
                        tx,
                        "node_state",
                        &fn_owned,
                        "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED",
                        crate::db::models::enums::Severity::Critical,
                        None,
                        Some(&blocked_payload.to_string()),
                    )
                    .await?;
                }
                Some(res_id) => {
                    // Restore the surviving reservation's authority so the operator can complete it:
                    // set delivery_generation = R.authorized_generation and the active pointer = R,
                    // matching authorize_submission's write (delivery_reservation.rs:542). STOP (not
                    // BLOCKED) so complete_operator_pending's STOP_MODE→target mode-CAS matches.
                    let gen: Option<i64> = sqlx::query_scalar(
                        "SELECT authorized_generation FROM delivery_reservation \
                         WHERE reservation_id = ?",
                    )
                    .bind(&res_id[..])
                    .fetch_one(&mut **tx)
                    .await?;
                    let gen = gen.ok_or_else(|| {
                        anyhow::anyhow!(
                            "NC-03 restore: active reservation for FN {fn_owned} has no \
                             authorized_generation"
                        )
                    })?;
                    sqlx::query(
                        "UPDATE node_state SET delivery_generation = ?, \
                             active_delivery_reservation_id = ? WHERE fiscal_number = ?",
                    )
                    .bind(gen)
                    .bind(&res_id[..])
                    .bind(&fn_owned)
                    .execute(&mut **tx)
                    .await?;
                    let stopped = node_state::set_mode_stop_mode_tx(tx, &fn_owned).await?;
                    anyhow::ensure!(
                        stopped,
                        "NC-03 restore: node_state row vanished mid-bootstrap for FN {fn_owned}"
                    );
                    let restore_payload = with_shifts_not_closed(
                        serde_json::json!({
                            "fiscal_number": fn_owned,
                            "branch": "a-block-reservation-restored",
                            "recovered_next_lnd": next_lnd,
                            "max_ledger_lnd": max_lnd,
                            "mac_seed_projected": projected_seed.is_some(),
                            "surviving_open_shift": surviving_open_shift,
                            "restored_reservation_id": hex_lower(&res_id),
                            "restored_generation": gen,
                            "rationale":
                                "node_state row LOST while the ledger AND a live delivery reservation SURVIVED — allocator + MAC seed reconstructed, and the reservation's authority (generation + active pointer) restored so operator completion can resolve it; node STOP_MODE (not trading) pending operator resolution.",
                        }),
                        shifts_not_closed.as_ref(),
                    );
                    audit_log::append_tx(
                        tx,
                        "node_state",
                        &fn_owned,
                        "BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED",
                        crate::db::models::enums::Severity::Critical,
                        None,
                        Some(&restore_payload.to_string()),
                    )
                    .await?;
                }
            }
            Ok::<(), anyhow::Error>(())
        })
    })
    .await?;
    Ok(true)
}

/// The initial `node_state` of a fresh register (empty ledger): `ONLINE`, shift `CLOSED`,
/// `next_lnd = 1`, no seed — and its INFO `NODE_STATE_INITIALISED` row (branch "a"), in the
/// caller's write transaction. THE initialiser: boot branch (a) and `adopt-register` on a
/// database the service has not started with yet (`super::adopt`) both call it.
pub(crate) async fn initialise_fresh_node_state_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
) -> anyhow::Result<()> {
    crate::db::repositories::node_state::upsert_initial_tx(
        tx,
        fiscal_number,
        NodeMode::Online,
        ShiftState::Closed,
        1,
    )
    .await?;
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "branch": "a",
    });
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        "NODE_STATE_INITIALISED",
        crate::db::models::enums::Severity::Info,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// How many documents of the register are in flight or wait for something: everything but `ACK` /
/// `REJECTED` / `CANCELLED` / `ABORTED` and a document a person ruled out
/// (`fiscal_documents::is_ruled_out`). The "nothing in flight" of [`recover_refused_shift_open`]
/// and [`recover_refused_close`].
async fn documents_not_settled(tx: &mut WriteTxConn<'_>, fiscal_number: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
           AND state NOT IN ('ACK', 'REJECTED', 'CANCELLED', 'ABORTED') AND NOT {}",
        fiscal_documents::RULED_OUT_SQL
    ))
    .bind(fiscal_number)
    .fetch_one(&mut **tx)
    .await
}

/// P1 2026-12-13 — boot recovery of a register dead-ended by a DEFINITE tax-service
/// refusal of its online `SHIFT_OPEN` that the inline reject arm escalated to manual
/// reconciliation (edge 4).  The shift was never opened at the tax service (spec §16.7:
/// edges 4 / 12 are for the AMBIGUOUS case only), so it is quarantined the boot-orphan
/// way — shift row → `ERROR`, projection → "no active shift" — in ONE `with_immediate`
/// with a CRITICAL `SHIFT_BOOT_REFUSED_OPEN_RECOVERED` audit row; the refused document
/// stays `REJECTED` (D2).  Every condition is read inside the envelope; any miss →
/// `Ok(false)` and the caller preserves the state exactly as before:
///   1. node_state: `ONLINE`, `REQUIRES_MANUAL_RECONCILIATION`, pointing at shift S,
///      and S itself in `REQUIRES_MANUAL_RECONCILIATION`;
///   2. S has exactly ONE document — a `SHIFT_OPEN`, `REJECTED`, without a server
///      number (an ambiguous open rests `SENDING` / is held, never `REJECTED`);
///   3. the escalation is the inline SHIFT_OPEN / Z reject arm's, from `OPENING`, for
///      that document (`INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL` — not a drain, boot,
///      convergence or operator escalation, and not a refused Z from `CLOSING`);
///   4. the register has nothing in flight ([`documents_not_settled`]) and no `OPENING` / `OPEN` /
///      `DRAINING` offline session.
async fn recover_refused_shift_open(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> anyhow::Result<bool> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // 1. The projection and the shift row.
            let shift: Option<(Vec<u8>, String, String)> = sqlx::query_as(
                "SELECT ns.current_shift_id, ns.mode, s.state FROM node_state ns \
                 JOIN shifts s ON s.shift_id = ns.current_shift_id \
                 WHERE ns.fiscal_number = ? AND ns.shift_state = 'REQUIRES_MANUAL_RECONCILIATION'",
            )
            .bind(&fn_owned)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((shift_bytes, mode, shift_row_state)) = shift else {
                return Ok(false);
            };
            if mode != NodeMode::Online.as_str()
                || shift_row_state != ShiftState::RequiresManualReconciliation.as_str()
            {
                return Ok(false);
            }
            // 2. The shift's only document: a refused SHIFT_OPEN, no server number.
            // (document_id, lnd, doc_type, state, server_fiscal_no)
            type ShiftDoc = (Vec<u8>, i64, String, String, Option<String>);
            let docs: Vec<ShiftDoc> = sqlx::query_as(
                "SELECT document_id, lnd, doc_type, state, server_fiscal_no \
                 FROM fiscal_documents WHERE shift_id = ?",
            )
            .bind(&shift_bytes)
            .fetch_all(&mut **tx)
            .await?;
            let [(doc_bytes, lnd, doc_type, doc_state, server_fiscal_no)] = docs.as_slice() else {
                return Ok(false);
            };
            if doc_type != "SHIFT_OPEN"
                || doc_state != "REJECTED"
                || server_fiscal_no.as_deref().is_some_and(|s| !s.is_empty())
            {
                return Ok(false);
            }
            let doc_hex = hex_lower(doc_bytes);
            // 3. The escalation evidence: the inline reject arm's, from OPENING, for it.
            let evidence: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM audit_log \
                 WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' \
                   AND json_extract(event_payload_json, '$.document_id') = ? \
                   AND json_extract(event_payload_json, '$.current_shift_state') = 'OPENING'",
            )
            .bind(&doc_hex)
            .fetch_one(&mut **tx)
            .await?;
            if evidence == 0 {
                return Ok(false);
            }
            // 4. Nothing in flight, no live offline session.
            let in_flight = documents_not_settled(tx, &fn_owned).await?;
            let sessions: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ? \
                   AND state IN ('OPENING', 'OPEN', 'DRAINING')",
            )
            .bind(&fn_owned)
            .fetch_one(&mut **tx)
            .await?;
            if in_flight != 0 || sessions != 0 {
                return Ok(false);
            }
            let shift_id = <[u8; 16]>::try_from(shift_bytes.as_slice())
                .map(ShiftId::from_bytes)
                .map_err(|_| anyhow::anyhow!("refused-open recovery: malformed shift_id"))?;
            shift_transition::force_orphan_shift_to_error(tx, shift_id).await?;
            let moved = shift_transition::clear_refused_open_manual_recon_projection(
                tx, &fn_owned, shift_id,
            )
            .await?;
            anyhow::ensure!(
                moved == 1,
                "refused-open recovery: the projection moved {moved} rows (expected 1)"
            );
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "shift_id": hex_lower(shift_id.as_bytes()),
                "document_id": doc_hex,
                "lnd": lnd,
                "observed_shift_state_pre": "REQUIRES_MANUAL_RECONCILIATION",
                "node_shift_state_post": "CLOSED",
                "branch": "sw1_refused_shift_open",
                "reason": "the tax service definitively refused the shift's SHIFT_OPEN: \
                           the shift was never opened",
            });
            audit_log::append_tx(
                tx,
                "shift",
                &hex_lower(shift_id.as_bytes()),
                "SHIFT_BOOT_REFUSED_OPEN_RECOVERED",
                crate::db::models::enums::Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<bool, anyhow::Error>(true)
        })
    })
    .await
}

/// P1 2026-12-13 (operator decision) — boot recovery of a register whose online
/// `Z_REPORT` / `SHIFT_CLOSE` the tax service DEFINITELY refused: the shift was NOT closed
/// there, so it goes back to `OPENED` in ONE `with_immediate` with a CRITICAL
/// `SHIFT_BOOT_REFUSED_CLOSE_REOPENED` audit row; the refused document stays `REJECTED`
/// (D2) and keeps its Z number N, given back to the counter when it is exactly N+1
/// (`node_state::give_back_z_report_number`).  Two shapes:
///   * `REQUIRES_MANUAL_RECONCILIATION` — the pre-fix inline reject arm escalated it
///     (edge 12); out through the release seam (the shift row and its projection mirror);
///   * `CLOSING` — a crash between the refusal's commit and the inline reopen
///     (`inline::reopen_refused_close`); edge 11 through the transition seam.  Without it
///     the orphan branch (e2) would quarantine a shift the tax service still holds open.
///
/// Every condition is read inside the envelope; any miss → `Ok(false)` and the caller
/// goes on exactly as before:
///   1. node_state: `ONLINE`, pointing at shift S, in `REQUIRES_MANUAL_RECONCILIATION`
///      or `CLOSING`, and S itself in that same state;
///   2. S's newest document is a `Z_REPORT` / `SHIFT_CLOSE`, `REJECTED`, without a server
///      number (an ambiguous Z rests `SENDING` / is held, never `REJECTED`);
///   3. manual reconciliation only: the escalation is the inline SHIFT_OPEN / Z reject
///      arm's, from `CLOSING`, for that document (`INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL`
///      — not a drain, boot, convergence or operator escalation, nor a refused open);
///   4. the register has nothing in flight ([`documents_not_settled`]) and no `OPENING` / `OPEN` /
///      `DRAINING` offline session.
async fn recover_refused_close(pool: &SqlitePool, fiscal_number: &str) -> anyhow::Result<bool> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // 1. The projection and the shift row, in the same state.
            let shift: Option<(Vec<u8>, String, String, String)> = sqlx::query_as(
                "SELECT ns.current_shift_id, ns.mode, ns.shift_state, s.state FROM node_state ns \
                 JOIN shifts s ON s.shift_id = ns.current_shift_id WHERE ns.fiscal_number = ?",
            )
            .bind(&fn_owned)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((shift_bytes, mode, projected, shift_row_state)) = shift else {
                return Ok(false);
            };
            let from = match projected.as_str() {
                "REQUIRES_MANUAL_RECONCILIATION" => ShiftState::RequiresManualReconciliation,
                "CLOSING" => ShiftState::Closing,
                _ => return Ok(false),
            };
            if mode != NodeMode::Online.as_str() || shift_row_state != projected {
                return Ok(false);
            }
            // 2. The shift's newest document: a refused Z / close, no server number.
            // (document_id, lnd, doc_type, state, server_fiscal_no, z_report_number)
            type Newest = (Vec<u8>, i64, String, String, Option<String>, Option<i64>);
            // ordering-justified: `lnd` is unique per register (ux_fd_fn_lnd(fiscal_number,
            // lnd)) and the WHERE pins `fiscal_number = ?` — no two rows tie.
            let newest: Option<Newest> = sqlx::query_as(
                "SELECT document_id, lnd, doc_type, state, server_fiscal_no, z_report_number \
                 FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ? \
                 ORDER BY lnd DESC LIMIT 1",
            )
            .bind(&fn_owned)
            .bind(&shift_bytes)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((doc_bytes, lnd, doc_type, doc_state, server_fiscal_no, z_report_number)) =
                newest
            else {
                return Ok(false);
            };
            if !matches!(doc_type.as_str(), "Z_REPORT" | "SHIFT_CLOSE")
                || doc_state != "REJECTED"
                || server_fiscal_no.as_deref().is_some_and(|s| !s.is_empty())
            {
                return Ok(false);
            }
            let doc_hex = hex_lower(&doc_bytes);
            // 3. Manual reconciliation: the inline reject arm's escalation, from CLOSING.
            if from == ShiftState::RequiresManualReconciliation {
                let evidence: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM audit_log \
                     WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' \
                       AND json_extract(event_payload_json, '$.document_id') = ? \
                       AND json_extract(event_payload_json, '$.current_shift_state') = 'CLOSING'",
                )
                .bind(&doc_hex)
                .fetch_one(&mut **tx)
                .await?;
                if evidence == 0 {
                    return Ok(false);
                }
            }
            // 4. Nothing in flight, no live offline session.
            let in_flight = documents_not_settled(tx, &fn_owned).await?;
            let sessions: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ? \
                   AND state IN ('OPENING', 'OPEN', 'DRAINING')",
            )
            .bind(&fn_owned)
            .fetch_one(&mut **tx)
            .await?;
            if in_flight != 0 || sessions != 0 {
                return Ok(false);
            }
            let shift_id = <[u8; 16]>::try_from(shift_bytes.as_slice())
                .map(ShiftId::from_bytes)
                .map_err(|_| anyhow::anyhow!("refused-close recovery: malformed shift_id"))?;
            let moved = if from == ShiftState::RequiresManualReconciliation {
                shift_transition::release_shift_from_manual_reconciliation(tx, &fn_owned, shift_id)
                    .await?
            } else {
                shift_transition::apply_shift_transition(
                    tx,
                    &fn_owned,
                    shift_id,
                    ShiftState::Closing,
                    ShiftState::Opened,
                )
                .await?
            };
            anyhow::ensure!(
                moved == crate::db::repositories::shifts::TransitionOutcome::Applied,
                "refused-close recovery: {projected}→OPENED did not apply ({moved:?})"
            );
            // The refused number was never accepted: give it back (counter exactly N+1).
            let z_number_given_back = match z_report_number {
                Some(n) => {
                    crate::db::repositories::node_state::give_back_z_report_number(tx, &fn_owned, n)
                        .await?
                }
                None => false,
            };
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "shift_id": hex_lower(shift_id.as_bytes()),
                "document_id": doc_hex,
                "doc_type": doc_type,
                "lnd": lnd,
                "z_report_number": z_report_number,
                "z_number_given_back": z_number_given_back,
                "observed_shift_state_pre": projected,
                "shift_state_post": "OPENED",
                "branch": "refused_close",
                "reason": "the tax service definitively refused the shift's Z / close: \
                           the shift was not closed",
            });
            audit_log::append_tx(
                tx,
                "shift",
                &hex_lower(shift_id.as_bytes()),
                "SHIFT_BOOT_REFUSED_CLOSE_REOPENED",
                crate::db::models::enums::Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<bool, anyhow::Error>(true)
        })
    })
    .await
}

/// bd `PRRO_GATE-e69` step 3, review round R6 — the first step of boot's order for a register
/// that sells offline over a resting drain hold (an interrupted drain): its documents not issued
/// yet (`PREPARED` / `SIGNED`: a sale the process died in the middle of) are settled while the
/// register is still `OFFLINE`, by the same per-document dispatch boot runs for any offline
/// register (the offline acknowledgement — no wire call). Only then does the caller give the
/// classic stop back (`drain_interrupt::restore_stop`), which the per-register pass preserves
/// (branch f). The register's other pending documents are not visited here: the held one rests
/// `SENDING`, and that dispatch would move it to `ERROR_RETRYABLE` under the hold. The outcomes
/// join `summary.docs_advanced`. The caller checks that the hold rests offline.
pub async fn settle_unissued_before_stop(
    _guard: &super::ReconcileGuard<'_>,
    pool: &SqlitePool,
    fiscal_number: &str,
    deps: Option<&super::RuntimeView<'_>>,
    summary: &mut ReconciliationSummary,
) -> anyhow::Result<()> {
    use crate::db::models::enums::DocState;
    let mut histogram = DispatchHistogram::default();
    for doc in crate::db::repositories::fiscal_documents::list_pending_for_fn(pool, fiscal_number)
        .await?
        .iter()
        .filter(|doc| matches!(doc.state, DocState::Prepared | DocState::Signed))
    {
        dispatch_pending_doc(pool, doc, deps, &mut histogram).await?;
    }
    summary.docs_advanced.merge(&histogram);
    Ok(())
}

pub async fn run_boot_reconciliation(
    _guard: &super::ReconcileGuard<'_>,
    pool: &SqlitePool,
    fiscal_number: &str,
    deps: Option<&super::RuntimeView<'_>>,
) -> anyhow::Result<BranchOutcome> {
    use crate::db::repositories::{fiscal_documents, node_state};

    let row = node_state::get(pool, fiscal_number).await?;

    // ── Branch (a) — FN row absent ───────────────────────────────
    let Some(row) = row else {
        // NC-03 (external-critic FT, adjudicated 2026-06-11; AUD-L6-1; SEAM-D-1): the `node_state`
        // row is absent.  If ANY `fiscal_documents` row survived, node_state was LOST (partial
        // restore / corruption) — NOT a fresh FN.  A silent bootstrap would reset the LND allocator
        // to 1 → duplicate lnd / forked MAC chain, so reconstruct the allocator + MAC seed and BLOCK.
        // Extracted to `reconstruct_lost_node_state` (shared verbatim with the S7-1 boot-first
        // reservation pass §7.2 step 3, which invokes the SAME repair UNFENCED for a deferred FN).
        if reconstruct_lost_node_state(pool, fiscal_number, None).await? {
            return Ok(BranchOutcome::BlockedLedgerWithoutNodeState);
        }

        // Empty ledger → genuinely fresh FN → original bootstrap (the same row and audit; one
        // transaction, shared with `adopt-register` on a database the service has not started
        // with yet).
        let fn_owned = fiscal_number.to_string();
        with_immediate(pool, move |tx| {
            Box::pin(async move { initialise_fresh_node_state_tx(tx, &fn_owned).await })
        })
        .await?;
        return Ok(BranchOutcome::Bootstrapped);
    };

    // ── Branch (d) — GoingOnline refused at boot ─────────────────
    //
    // M3b W7b update (operator PR #57 Round 1 HIGH, 2026-05-16):
    // pre-W7 this branch refused ALL three offline-class modes
    // (Offline / GoingOffline / GoingOnline) because boot
    // reconciliation had no W7-aware path.  Post-W7, boot CAN
    // process docs in Offline / GoingOffline modes — per-doc
    // dispatch routes them through `dispatch_post_sign` →
    // `stage_offline_ack::run` (see `dispatch_pending_doc` SIGNED
    // arm and `dispatch_prepared_via_chain` PREPARED arm).
    //
    // `GoingOnline` stays refused at THIS branch — it's W9
    // backlog-drain mode and boot reconciliation defers to W9's
    // drain loop (out of W7b scope per memory
    // `m3b-w7-review-criteria` criterion 6 + `m3b-w7b-review-criteria`
    // criterion 4).  Per-FN single refusal audit here (vs
    // per-doc spam if we let dispatch_post_sign handle it for
    // every pending doc).
    if matches!(row.mode, NodeMode::GoingOnline) {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "observed_mode": row.mode.as_str(),
            "message": "FN in GOING_ONLINE mode — W9 backlog drain owns this FN's reconciliation",
        });
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            "NODE_STATE_BOOT_OFFLINE_REFUSAL",
            crate::db::models::enums::Severity::Error,
            None,
            Some(&payload.to_string()),
        )
        .await?;
        return Ok(BranchOutcome::OfflineRefusal {
            observed_mode: row.mode,
        });
    }

    // ── Branch (f) — Blocked / StopMode / CryptoDegraded ─────────
    // N1 fix: Option<tuple> shape instead of sentinel-string tuple
    // for the unreachable Online arm.  Online path drops through to
    // the (e2)/(b)/(c)/(e1) cascade below.
    let preserved: Option<(
        &'static str,
        crate::db::models::enums::Severity,
        BranchOutcome,
    )> = match row.mode {
        NodeMode::Blocked => Some((
            "NODE_STATE_BOOT_BLOCKED_PRESERVED",
            crate::db::models::enums::Severity::Info,
            BranchOutcome::PreservedBlocked,
        )),
        NodeMode::StopMode => Some((
            "NODE_STATE_BOOT_STOP_MODE_PRESERVED",
            crate::db::models::enums::Severity::Warning,
            BranchOutcome::PreservedStopMode,
        )),
        NodeMode::CryptoDegraded => Some((
            "NODE_STATE_BOOT_CRYPTO_DEGRADED_PRESERVED",
            crate::db::models::enums::Severity::Warning,
            BranchOutcome::PreservedCryptoDegraded,
        )),
        _ => None,
    };
    if let Some((preserved_event, preserved_severity, outcome)) = preserved {
        // N2 fix: use BranchOutcome::branch_tag() instead of inline
        // match-on-variant — single source of truth.
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "branch": outcome.branch_tag(),
            "observed_mode": row.mode.as_str(),
        });
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            preserved_event,
            preserved_severity,
            None,
            Some(&payload.to_string()),
        )
        .await?;
        return Ok(outcome);
    }

    // ── sweep SW-1 — RMR re-entry guard (AUD-K8-1 parity) ─────────
    // A FN escalated to shift_state==RMR while mode stayed
    // {Online, Offline, GoingOffline} (the Batch-C convergence / boot-KVT2
    // escalate_fn_to_manual_recon CAS's the shift to RMR but leaves mode;
    // GoingOnline+RMR drain-escalation already returns at branch (d)) is
    // HALTED until operator resolution.  Boot must NOT re-drive its pending
    // docs (per-doc dispatch → real DPS wire on a halted FN).  Mirror the
    // drain() entry guard (backlog_drain.rs): preserve + one Info audit, no
    // dispatch.  Placed BEFORE the pending SELECT + per-doc loop.
    if row.shift_state == ShiftState::RequiresManualReconciliation {
        // P1 2026-12-13 — the one RMR shape boot recovers by itself: a shift whose
        // online SHIFT_OPEN the tax service definitively refused (never opened there).
        if recover_refused_shift_open(pool, fiscal_number).await? {
            return Ok(BranchOutcome::OrphanShiftResolved {
                orphans_resolved: 1,
            });
        }
        // P1 2026-12-13 (operator decision) — and a shift whose online Z / close the tax
        // service definitively refused (not closed there): back to OPENED.
        if recover_refused_close(pool, fiscal_number).await? {
            return Ok(BranchOutcome::OrphanShiftResolved {
                orphans_resolved: 1,
            });
        }
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "branch": BranchOutcome::PreservedManualRecon.branch_tag(),
            "observed_mode": row.mode.as_str(),
        });
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            "NODE_STATE_BOOT_MANUAL_RECON_PRESERVED",
            crate::db::models::enums::Severity::Info,
            None,
            Some(&payload.to_string()),
        )
        .await?;
        return Ok(BranchOutcome::PreservedManualRecon);
    }

    // ── sweep SW-2 — orphaned pending-drain shift (STOP-O3-1 fix (b), boot
    //    half — the #196 re-run pattern).  A shift resting in
    //    `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain` whose ANCHOR
    //    lifecycle doc is dead (offline SHIFT_OPEN for OLPD; offline
    //    SHIFT_CLOSE / Z_REPORT for CLPD — every one ABORTED / REJECTED /
    //    CANCELLED, none in flight and none locally issued) can never fire its
    //    only exit (edge 5 / 13): the runtime half of the fix escalates at
    //    abort time, and this sweep closes the crash/error gap between the
    //    committed abort and that escalation, idempotently re-running the same
    //    `escalate_fn_to_manual_recon` seam (edges 6/14 → RMR, spec §16.7
    //    family 1).  A LIVE anchor doc (PREPARED/SIGNED — the per-doc loop
    //    below re-drives it; OFFLINE_LOCAL_ACK — the drain owns it) means the
    //    shift is NOT orphaned → fall through untouched.
    // The check and the escalation are shared with the operator-completion
    // path (`backlog_drain::escalate_orphaned_pending_drain_shift`), which
    // runs them at once instead of leaving the orphan to the next boot.
    //
    // NULL current_shift_id with a pending-drain shift_state is the
    // ShiftStateMirrorDrift class — surfaced by the invariant scan; the
    // per-doc loop below proceeds (nothing to escalate against).
    if crate::services::offline_sync::backlog_drain::escalate_orphaned_pending_drain_shift(
        pool,
        fiscal_number,
        &row,
        "orphaned_pending_drain_shift",
        "BOOT_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
        "BOOT_ORPHANED_PENDING_DRAIN_SHIFT_NO_SHIFT",
    )
    .await
    .map_err(|e| anyhow::anyhow!("sweep SW-2 escalation failed: {e:?}"))?
    .is_some()
    {
        return Ok(BranchOutcome::PreservedManualRecon);
    }

    // From here: row.mode is one of {Online, Offline, GoingOffline}.
    // (M3b W7b: branches d + f already returned for refused modes;
    // Offline / GoingOffline fall through to per-doc dispatch via
    // W7b's `dispatch_post_sign`.)
    // Decision: pending docs?  shift_state ∈ {Opening, Closing}?
    let pending = fiscal_documents::list_pending_for_fn(pool, fiscal_number).await?;

    // ── Branch (e2) — mid-transition shift orphan (no pending) ───
    //
    // M3b W7b operator PR #57 Round 2 HIGH fix (2026-05-16):
    // gated on `row.mode == NodeMode::Online`.  Branch (e2)
    // performs invasive shift recovery (orphan shifts → ERROR
    // + node_state.shift_state → CLOSED) which is an
    // online-mode invariant.  For Offline / GoingOffline modes
    // shift lifecycle is managed by the W4-W6 offline session
    // machinery, NOT by boot reconciliation; (e2) must NOT
    // touch shift state for those modes.  Offline / GoingOffline
    // + no pending falls through to branch (b) below
    // (idempotent no-op).
    if row.mode == NodeMode::Online
        && matches!(row.shift_state, ShiftState::Opening | ShiftState::Closing)
        && pending.is_empty()
    {
        // P1 2026-12-13 — a CLOSING shift whose online Z / close the tax service
        // definitively refused (a crash before the inline reopen) is NOT an orphan: the
        // tax service still holds it open.  Back to OPENED instead of quarantined.
        if recover_refused_close(pool, fiscal_number).await? {
            return Ok(BranchOutcome::OrphanShiftResolved {
                orphans_resolved: 1,
            });
        }
        // LOW 5 fix: SELECT shifts + per-shift UPDATE + node_state
        // reset ALL inside a single `with_immediate` envelope.  The
        // BEGIN IMMEDIATE serialisation removes the read-then-update
        // gap that the earlier pool-bound SELECT had — no need to
        // rely on the SWFN invariant as the sole guard.
        // N3 fix: single move into the closure body — no inner re-clone.
        let fn_owned = fiscal_number.to_string();
        let orphans_resolved = with_immediate(pool, move |tx| {
            Box::pin(async move {
                // Read orphan shifts inside the envelope so any
                // parallel writer (theoretical under non-SWFN) cannot
                // race between SELECT and UPDATE.
                let orphans: Vec<(ShiftId, ShiftState)> =
                    sqlx::query_as::<_, (DbShiftId, DbShiftState)>(
                        "SELECT shift_id, state FROM shifts \
                         WHERE fiscal_number = ? AND state IN ('OPENING', 'CLOSING')",
                    )
                    .bind(&fn_owned)
                    .fetch_all(&mut **tx)
                    .await?
                    .into_iter()
                    .map(|(id, state)| (id.0, state.0))
                    .collect();
                let orphans_resolved = orphans.len();
                for (shift_id, current) in orphans {
                    // Branch e2 system-context recovery — raw UPDATE to
                    // 'ERROR' bypasses `shifts::transition_state` (which
                    // would `Forbidden` per §4.1 whitelist) AND bypasses
                    // `force_to_error_with_audit` (which requires
                    // operator evidence_json — system-context has no
                    // operator identity at boot).
                    //
                    // PR #66 R6 HIGH clarification: codified in spec §4.4
                    // as ONE OF TWO entry surfaces for `Error` (the other
                    // being operator-driven force seam).  Audit shape
                    // `SHIFT_BOOT_ORPHAN_ERROR` (spec §8) distinct from
                    // `SHIFT_FORCE_TO_ERROR` so forensic queries separate
                    // boot recovery from operator escalation.  I8
                    // preserved (no silent transition; audit emitted with
                    // observed pre-state + branch context).
                    //
                    // RS-3 C1: the raw shift→ERROR write lives in the
                    // transition-service (the sole home for shift+projection
                    // writes); the projection reset follows once after the
                    // loop via `clear_active_shift_projection`.
                    shift_transition::force_orphan_shift_to_error(tx, shift_id).await?;
                    let payload = serde_json::json!({
                        "fiscal_number": fn_owned,
                        "shift_id": hex_lower(shift_id.as_bytes()),
                        "observed_shift_state_pre": current.as_str(),
                        "node_shift_state_post": "Closed",
                        "branch": "e2",
                    });
                    audit_log::append_tx(
                        tx,
                        "shift",
                        &hex_lower(shift_id.as_bytes()),
                        "SHIFT_BOOT_ORPHAN_ERROR",
                        crate::db::models::enums::Severity::Critical,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                }
                // Reset node_state.shift_state to Closed (HIGH 10 fix) +
                // clear current_shift_id (RS-3 C2) so a resolved orphan
                // leaves no dangling pointer; per Q1-A′ node_state is a
                // read-projection.  Runs once per FN — including when zero
                // orphan rows were found — to repair a dangling
                // OPENING/CLOSING projection with no backing shift.
                // RS-3 C1: routed through the transition-service so no raw
                // node_state shift write survives in boot_phase.
                shift_transition::clear_active_shift_projection(tx, &fn_owned).await?;
                Ok::<usize, anyhow::Error>(orphans_resolved)
            })
        })
        .await?;
        return Ok(BranchOutcome::OrphanShiftResolved { orphans_resolved });
    }

    // ── Branch (b) — Online + no pending ─────────────────────────
    if pending.is_empty() {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "branch": "b",
            "observed_mode": row.mode.as_str(),
            "observed_shift_state": row.shift_state.as_str(),
        });
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            "NODE_STATE_BOOT_IDEMPOTENT",
            crate::db::models::enums::Severity::Info,
            None,
            Some(&payload.to_string()),
        )
        .await?;
        return Ok(BranchOutcome::IdempotentNoop);
    }

    // ── Branch (c) / (e1) — pending docs ─────────────────────────
    let sub_branch = if matches!(row.shift_state, ShiftState::Opening | ShiftState::Closing) {
        SubBranch::E1
    } else {
        SubBranch::C
    };
    let mut histogram = DispatchHistogram::default();
    for doc in &pending {
        // M3 fix: per-doc dispatch is failure-isolated.  Helper-level
        // errors absorbed into BOOT_DISPATCH_ERROR audit + histogram
        // counter; only infrastructure-level errors (audit insert
        // failure) propagate.
        dispatch_pending_doc(pool, doc, deps, &mut histogram).await?;
    }
    // L1 fix: emit histogram in the FN-level audit payload.
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "branch": sub_branch.as_str(),
        "by_outcome": {
            "sending_resumed": histogram.sending_resumed,
            "kvt1_held": histogram.kvt1_held,
            "encrypted_rerouted": histogram.encrypted_rerouted,
            "kvt2_finalized": histogram.kvt2_finalized,
            "kvt2_failed": histogram.kvt2_failed,
            "prepared_deferred": histogram.prepared_deferred,
            "signed_deferred": histogram.signed_deferred,
            "sent_deferred": histogram.sent_deferred,
            "error_retryable_deferred": histogram.error_retryable_deferred,
            "signed_dispatched": histogram.signed_dispatched,
            "error_retryable_dispatched": histogram.error_retryable_dispatched,
            "sent_match_to_kvt1": histogram.sent_match_to_kvt1,
            "sent_mismatch_to_manual": histogram.sent_mismatch_to_manual,
            "sent_held_by_newer_chain_check": histogram.sent_held_by_newer_chain_check,
            "sent_not_found_to_manual": histogram.sent_not_found_to_manual,
            "sent_probe_failure_deferred": histogram.sent_probe_failure_deferred,
            "prepared_dispatched": histogram.prepared_dispatched,
            // M3b W7b — post-sign dispatcher outcomes (operator PR
            // #57 Round 1 MED-3 fix, 2026-05-16): bucket sums in
            // `by_outcome` must reconcile to `pending_visited`.
            "offline_local_ack_emitted": histogram.offline_local_ack_emitted,
            "write_path_dispatch_refused": histogram.write_path_dispatch_refused,
            "error_retryable_escalated_to_manual": histogram.error_retryable_escalated_to_manual,
            "error_retryable_probe_deferred": histogram.error_retryable_probe_deferred,
            "error_retryable_indeterminate_deferred": histogram.error_retryable_indeterminate_deferred,
            "prepared_replay_drift_deferred": histogram.prepared_replay_drift_deferred,
            "error_retryable_budget_exhausted": histogram.error_retryable_budget_exhausted,
            "dispatch_errors": histogram.dispatch_errors,
            // W14a-2b Commit 5 NIT-C5-2 + NIT-C5-5: signer-refused
            // split into operator-actionable Mismatch vs structural
            // caller-bug bucket so dashboards can route alerts to the
            // right responder (operator vs engineering).
            "signer_refused_mismatch": histogram.signer_refused_mismatch,
            "signer_refused_structural_bug": histogram.signer_refused_structural_bug,
        },
        "pending_visited": histogram.total_visited(),
    });
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        "NODE_STATE_BOOT_RECONCILED",
        crate::db::models::enums::Severity::Info,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(BranchOutcome::Reconciled {
        histogram,
        sub_branch,
    })
}

/// PR-B (RS-4 audit pass-2, spec §B-1) — boot stale-tip guard classification.
///
/// Mutually exclusive per FN per boot tick.  Carries enough context for the
/// caller / tests to assert the path taken without re-reading `audit_log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TipGuardOutcome {
    /// `tip_guard_enabled = false` (config kill-switch).  Short-circuits
    /// BEFORE any DB read or wire call — zero wire, zero audit.
    Disabled,
    /// Node is in a non-trading degraded mode (`Blocked` / `StopMode` /
    /// `CryptoDegraded`) — the guard is pointless (the node won't trade) and
    /// flipping to BLOCKED would clobber operator-relevant degradation context.
    /// Skipped with an INFO log; zero wire (architect ruling 4(b), 2026-06-11).
    SkippedMode { mode: NodeMode },
    /// Empty submitted tail (a fresh FN with no doc past `Sending → Sent`
    /// yet) — the guard is silently skipped; zero wire.
    SkippedNoAckTail,
    /// `lastChk` matched the ledger's last ACK doc `server_fiscal_no`, or its content
    /// is our delivered chain tip (a T=112 code request, see [`tip_consistency`]) — the
    /// tip is consistent with DPS.  INFO `TIP_GUARD_OK` audit (`matched_by`); node
    /// untouched.
    TipConsistent,
    /// `lastChk` Mismatch, or NotFound against a non-empty ACK tail — we are
    /// behind DPS (stale restore) OR a foreign party fiscalised on our FN.
    /// `node_state.mode → BLOCKED` (existing W10.3 setter) + CRITICAL
    /// `TIP_GUARD_STALE_LEDGER` audit carrying both ids.
    Blocked { expected: String, observed: String },
    /// `lastChk` failed transiently (`TransportRetry` / `DecodeEscalate` /
    /// `Unexpected`).  The node is NOT blocked (offline-first: a boot without
    /// network must not block the till); the guard re-runs on the next boot.
    ProbeDeferred { reason: String },
    /// **AUD-L4-1 (2026-06-14)** — `lastChk` NotFound on a non-ACK in-flight
    /// `SENT` tip.  This is NOT a stale-ledger divergence: the tip doc was sent
    /// but never confirmed, and the drain's documented HIGH-C5-3 path safely
    /// re-sends it (Sent→ER→Pattern-B).  The node is NOT blocked — the guard
    /// DEFERS to the drain.  BLOCKing here (the pre-fix behaviour) wedged the
    /// whole FN (the BLOCKED mode-gate then skips the drain) + refused ingress.
    DeferredInFlightSent { expected: String },
    /// `lastChk` is our OWN outstanding code request: its answer was lost, the tax service
    /// processed it, and it could not be settled here (offline documents were chained past it —
    /// [`TipConsistency::OwnOutstandingRequest`]).  The tip is explained: no block, the node
    /// untouched, INFO `TIP_GUARD_DEFERRED_OWN_REQUEST`; the drain re-chains the undelivered
    /// documents onto it before it sends the first of them (`offline_sync::rechain`).
    DeferredOwnRequest { expected: String, observed: String },
    /// `lastChk` is one of our own OLDER taken documents ([`TipConsistency::AnswerBehind`]): the
    /// answer is behind and settles nothing.  No block, the node untouched, WARNING
    /// `TIP_GUARD_DEFERRED_ANSWER_BEHIND`.
    DeferredAnswerBehind { expected: String, observed: String },
}

/// PR-B (RS-4 audit pass-2, spec §B) — boot stale-tip guard.
///
/// Runs per FN AFTER [`run_boot_reconciliation`] (the recovery arm-ups have
/// already driven the tail to its final state), when runtime deps are present
/// (the `reconcile_pending_with` path; `deps == None` boots never reach here).
/// It re-uses the W9 [`last_chk_probe::probe`](super::last_chk_probe::probe)
/// to compare the ledger's last (max-`lnd`) ACK doc's `server_fiscal_no`
/// against DPS's latest check (`lastChk`), and on divergence flips
/// `node_state.mode → BLOCKED` via the existing W10.3
/// [`node_state::set_mode_blocked_tx`] setter + a CRITICAL audit.  Why this is
/// production-critical lives in spec §0: a node restored from an old snapshot
/// is "behind" DPS and would re-use `lnd` / break the MAC chain / double
/// fiscal numbers if it traded — so it must block, not trade.
///
/// **Fence (spec §B-2 — boot-recon hot zone):**
///   - NO document-state transition — the guard touches ONLY
///     `node_state.mode`, through the existing setter (no new edge, no new
///     SQL envelope shape).
///   - NO auto-resend and NO ledger repair — detect + BLOCK + audit only.
///   - The wire call (`lastChk`) runs OUTSIDE any transaction (invariant #1);
///     only the BLOCK + audit form a single short `with_immediate` envelope.
///   - Offline-first: a transient probe failure DEFERS (does not block); the
///     guard re-runs on the next boot once DPS is reachable.
///
/// **Residual risk (accepted + documented; architect ruling 2026-06-11).** The
/// guard does NOT protect against a snapshot that captured a *pre-wire* doc
/// (`PREPARED` / `SIGNED`) that is then restored: on boot the recovery arm-ups
/// re-drive that doc through `send_chk` BEFORE the guard, so the
/// [`answered_wire_contact`](DispatchHistogram::answered_wire_contact) gate
/// skips the guard for that FN (and a re-used `lnd` is possible before any tip
/// check).  Placing the guard *before* the arm-ups was rejected — it would
/// false-block normal crash-recovery.  Mitigation: snapshot frequency vs. the
/// short pre-wire window.  Full closure (a pre-arms, ACK-tail-only check) is a
/// separate spec after the legacy review, NOT this PR.  See
/// `docs/operations/BACKUP_RESTORE_RUNBOOK.md`.
pub async fn run_boot_tip_guard(
    _guard: &super::ReconcileGuard<'_>,
    pool: &SqlitePool,
    fiscal_number: &str,
    deps: &super::RuntimeView<'_>,
    tip_guard_enabled: bool,
) -> anyhow::Result<TipGuardOutcome> {
    use super::last_chk_probe::{self, ProbeOutcome};
    use crate::db::repositories::{fiscal_documents, node_state};

    // Kill-switch — short-circuit BEFORE any DB read or wire call (spec §B-1.4).
    if !tip_guard_enabled {
        tracing::info!(
            fiscal_number = %fiscal_number,
            "boot tip-guard disabled by config (tip_guard_enabled = false)"
        );
        return Ok(TipGuardOutcome::Disabled);
    }

    // Mode gate (architect ruling 4(b), 2026-06-11) — a node already in a
    // non-trading degraded mode (Blocked / StopMode / CryptoDegraded) gets NO
    // guard: it won't trade, so the tip check is pointless, and a BLOCKED flip
    // would clobber the operator-relevant degradation context.  GoingOnline is
    // deliberately NOT skipped (ruling 4(a)) — a snapshot can be taken
    // mid-drain, so a restore can legitimately boot straight into GoingOnline
    // and DOES need the guard; ruling 3's in-flight expected-tip set removes
    // the drain-lag false positive.  Pool-bound read, no wire.
    //
    // Changed 2026-12-09 (operator decision): a node THIS guard blocked on a MISMATCH is no
    // longer left alone forever — `App::reconcile_one_fn` re-checks it BEFORE reconciliation
    // (`tip_block::recheck_at_boot`): when the tax service now confirms our tip (by number,
    // or by content — e.g. a request for offline codes a former binary did not recognise)
    // the block is lifted and the node reaches this gate un-blocked, so the guard runs and
    // reports `TIP_GUARD_OK`.  Every other blocked / stopped / degraded node — another block
    // cause, a NOT_FOUND / MALFORMED_TAIL block, a real divergence — is still left alone
    // here, for the reason above.
    if let Some(row) = node_state::get(pool, fiscal_number).await? {
        if matches!(
            row.mode,
            NodeMode::Blocked | NodeMode::StopMode | NodeMode::CryptoDegraded
        ) {
            tracing::info!(
                fiscal_number = %fiscal_number,
                mode = row.mode.as_str(),
                "boot tip-guard skipped — node in a non-trading degraded mode"
            );
            return Ok(TipGuardOutcome::SkippedMode { mode: row.mode });
        }
    }

    // NC-04 (external-critic, adjudicated 2026-06-11): Step 1's
    // `last_submitted_server_fiscal_no` filters NULL/'' sfn, so a malformed NEWER
    // {SENT,KVT1,KVT2} row (NULL/empty sfn) is SKIPPED — the guard would then
    // validate an OLDER tail as OK while the real max-`lnd` submitted doc is
    // unrecoverable+pending.  SENT-with-NULL-sfn is unreachable in healthy code
    // (`SENT ⇐ WireDecision::Sent` stamps sfn), but a restored/corrupted DB
    // carries exactly such rows — the domain this guard exists for.  If the
    // NEWEST pending-submitted row by `lnd` has NULL/empty sfn → block-worthy
    // anomaly.  Reuse the existing BLOCK + CRITICAL machinery (`block_on_stale_tip`
    // — same `TIP_GUARD_STALE_LEDGER` audit, only the divergence label differs);
    // NO new doc transition, and NO probe (the tip is provably unrecoverable, so
    // a Match on an older id would be a false OK).  Runs BEFORE the Step-1 None
    // skip so a no-ACK-but-malformed-SENT tail is not missed.
    if let Some((lnd, sfn)) =
        fiscal_documents::newest_pending_submittable(pool, fiscal_number).await?
    {
        if sfn.as_deref().unwrap_or("").is_empty() {
            let observed = format!("malformed-tail lnd={lnd} (NULL/empty server_fiscal_no)");
            block_on_stale_tip(pool, fiscal_number, "(none)", &observed, "MALFORMED_TAIL").await?;
            return Ok(TipGuardOutcome::Blocked {
                expected: "(none)".to_string(),
                observed,
            });
        }
    }

    // Step 1 — the FN's newest SUBMITTED server fiscal number: the max-`lnd`
    // doc in {SENT, KVT1, KVT2, ACK} that crossed the `Sending → Sent` CAS
    // (ruling 3).  `None` = empty submitted tail (fresh FN): guard silently
    // skipped, zero wire.  Pool-bound read, no transaction.
    let Some(expected) =
        fiscal_documents::last_submitted_server_fiscal_no(pool, fiscal_number).await?
    else {
        return Ok(TipGuardOutcome::SkippedNoAckTail);
    };

    // Step 2 — reuse the W9 probe.  Wire call, OUTSIDE any transaction
    // (invariant #1).
    let outcome = last_chk_probe::probe(deps.dps, deps.fn_sign, &expected).await;

    match outcome {
        returned @ (ProbeOutcome::Match { .. } | ProbeOutcome::Mismatch { .. }) => {
            // 2026-12-21 — an outstanding lost code-request answer is settled with THIS answer
            // first (processed → our seed is the request's hash and the verdict below is ours).
            crate::services::offline_sync::offline_code_replenish::settle_with_latest_check(
                pool,
                fiscal_number,
                &returned,
                crate::services::offline_sync::offline_code_replenish::TRIGGER_BOOT_TIP_GUARD,
            )
            .await;
            // DPS returned a check: whether it is our tip is decided in ONE place,
            // shared with the operator's `admin recheck-tip` (`tip_consistency`).
            match tip_consistency(pool, fiscal_number, &returned).await? {
                TipConsistency::Consistent {
                    dps_last_chk_id,
                    matched_by,
                } => {
                    // Tip consistent with DPS — INFO audit, node untouched.
                    let payload = serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "expected_server_fiscal_no": expected,
                        "dps_last_chk_id": dps_last_chk_id,
                        "matched_by": matched_by.as_str(),
                    });
                    audit_log::append(
                        pool,
                        "node_state",
                        fiscal_number,
                        "TIP_GUARD_OK",
                        Severity::Info,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    Ok(TipGuardOutcome::TipConsistent)
                }
                TipConsistency::OwnOutstandingRequest {
                    dps_last_chk_id,
                    request_sha256,
                } => {
                    // Explained, not a stale ledger: a BLOCK would only keep the drain, which
                    // heals it, from running.
                    let payload = serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "expected_server_fiscal_no": expected,
                        "dps_last_chk_id": dps_last_chk_id,
                        "request_sha256": hex_lower(&request_sha256),
                    });
                    audit_log::append(
                        pool,
                        "node_state",
                        fiscal_number,
                        "TIP_GUARD_DEFERRED_OWN_REQUEST",
                        Severity::Info,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    Ok(TipGuardOutcome::DeferredOwnRequest {
                        expected,
                        observed: dps_last_chk_id,
                    })
                }
                TipConsistency::AnswerBehind { dps_last_chk_id } => {
                    let payload = serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "expected_server_fiscal_no": expected,
                        "dps_last_chk_id": dps_last_chk_id,
                    });
                    audit_log::append(
                        pool,
                        "node_state",
                        fiscal_number,
                        "TIP_GUARD_DEFERRED_ANSWER_BEHIND",
                        Severity::Warning,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    Ok(TipGuardOutcome::DeferredAnswerBehind {
                        expected,
                        observed: dps_last_chk_id,
                    })
                }
                TipConsistency::Diverged { dps_last_chk_id } => {
                    // **AUD-L4-1 re-examined (2026-06-14):** Mismatch STAYS a BLOCK.
                    // `expected` is the FN's NEWEST submitted doc (max lnd), so there is
                    // no NEWER submitted doc of ours — a different DPS tip id whose
                    // content is not our chain tip either is a genuine divergence
                    // (foreign fiscalisation / stale restore), which the drain itself
                    // also treats as fatal `StructuralDrift` (NOT the safe-redrive).  So
                    // BLOCK + CRITICAL is correct and consistent.
                    block_on_stale_tip(
                        pool,
                        fiscal_number,
                        &expected,
                        &dps_last_chk_id,
                        "MISMATCH",
                    )
                    .await?;
                    Ok(TipGuardOutcome::Blocked {
                        expected,
                        observed: dps_last_chk_id,
                    })
                }
            }
        }
        ProbeOutcome::NotFound => {
            // **AUD-L4-1 (2026-06-14):** `expected` is the newest SUBMITTED tip,
            // which post-ruling-3 may be a non-ACK in-flight `SENT` doc — NOT a
            // confirmed ACK.  A `lastChk` NotFound on a SENT in-flight tip is the
            // drain's documented HIGH-C5-3 SAFE re-send (Sent→ER→Pattern-B), NOT
            // a stale-ledger BLOCK.  The tip-guard runs BEFORE the drain, so
            // BLOCKing here would wedge the whole FN (the BLOCKED mode-gate then
            // skips the drain) + refuse ingress.  So DEFER to the drain for a
            // SENT tip; BLOCK only on a genuine ACK/KVT-tail divergence (DPS lost
            // a doc it confirmed past the send stage — a real stale ledger).
            match fiscal_documents::newest_submitted_state(pool, fiscal_number)
                .await?
                .as_deref()
            {
                Some("SENT") => {
                    let payload = serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "expected_server_fiscal_no": expected,
                        "rationale":
                            "boot tip-guard: lastChk NotFound on a non-ACK in-flight SENT tip — \
                             deferring to the drain's HIGH-C5-3 safe re-send (Sent→ER→Pattern-B), \
                             NOT a stale-ledger block (AUD-L4-1)",
                    });
                    audit_log::append(
                        pool,
                        "node_state",
                        fiscal_number,
                        "TIP_GUARD_DEFERRED_INFLIGHT",
                        Severity::Info,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    Ok(TipGuardOutcome::DeferredInFlightSent { expected })
                }
                _ => {
                    // Genuine ACK/KVT-tail divergence — DPS has no record of a
                    // doc we confirmed past the send stage.  BLOCK + CRITICAL.
                    block_on_stale_tip(pool, fiscal_number, &expected, "NotFound", "NOT_FOUND")
                        .await?;
                    Ok(TipGuardOutcome::Blocked {
                        expected,
                        observed: "NotFound".to_string(),
                    })
                }
            }
        }
        ProbeOutcome::TransportRetry { reason } => {
            // DPS unreachable — offline-first: do NOT block; defer to next boot.
            defer_probe(
                pool,
                fiscal_number,
                &expected,
                "TRANSPORT_RETRY",
                &reason,
                Severity::Warning,
            )
            .await?;
            tracing::warn!(
                fiscal_number = %fiscal_number,
                reason = %reason,
                "boot tip-guard: DPS transport error — deferring (offline-first), guard re-runs next boot"
            );
            Ok(TipGuardOutcome::ProbeDeferred { reason })
        }
        ProbeOutcome::DecodeEscalate { reason } => {
            // Per spec §B-1: "as TransportRetry but ERROR-log".  Same
            // non-blocking defer; ERROR severity + log.
            defer_probe(
                pool,
                fiscal_number,
                &expected,
                "DECODE_ESCALATE",
                &reason,
                Severity::Error,
            )
            .await?;
            tracing::error!(
                fiscal_number = %fiscal_number,
                reason = %reason,
                "boot tip-guard: lastChk decode error — deferring (offline-first), guard re-runs next boot"
            );
            Ok(TipGuardOutcome::ProbeDeferred { reason })
        }
        ProbeOutcome::Unexpected { dps_error, .. } => {
            // FINDING (architect): spec §B-1 enumerates 5 ProbeOutcomes and
            // does NOT mention the W9.4-L4 `Unexpected` variant (Authorization
            // / Server{code} / Internal — wire faults that "shouldn't" surface
            // from a query probe).  We fail-OPEN (defer, do NOT block) to honour
            // offline-first — blocking the till on a boot-time auth/wire fault
            // would be worse than letting the guard re-run next boot — with an
            // ERROR log so operator alerting fires on the right signal.
            defer_probe(
                pool,
                fiscal_number,
                &expected,
                "UNEXPECTED",
                &dps_error,
                Severity::Error,
            )
            .await?;
            tracing::error!(
                fiscal_number = %fiscal_number,
                dps_error = %dps_error,
                "boot tip-guard: unexpected lastChk error — deferring (offline-first), guard re-runs next boot"
            );
            Ok(TipGuardOutcome::ProbeDeferred { reason: dps_error })
        }
    }
}

/// How DPS's latest check (`lastChk`) was recognised as our own tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipMatchedBy {
    /// Its id is our newest submitted document's `server_fiscal_no`.
    ServerFiscalNo,
    /// Its id is one we never learned, but its content hashes to our delivered chain tip
    /// (`fiscal_documents::delivered_chain_tip_unsigned_xml_sha256`) — a check that is not a
    /// fiscal document of ours (a T=112 code request).
    ChainTipContent,
}

impl TipMatchedBy {
    /// The audit label (`matched_by`).
    pub fn as_str(self) -> &'static str {
        match self {
            TipMatchedBy::ServerFiscalNo => "SERVER_FISCAL_NO",
            TipMatchedBy::ChainTipContent => "CHAIN_TIP_CONTENT",
        }
    }
}

/// The verdict of [`tip_consistency`] on a check DPS returned from `lastChk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TipConsistency {
    /// DPS's latest check is our tip.
    Consistent {
        dps_last_chk_id: String,
        matched_by: TipMatchedBy,
    },
    /// DPS's latest check is not our tip, but it IS our outstanding code request (T=112, its
    /// answer lost — `offline_code_replenish::outstanding_ambiguity`), by content: explained,
    /// and to be settled by the drain.  NOT `Consistent`: our chain is not on it yet.
    OwnOutstandingRequest {
        dps_last_chk_id: String,
        request_sha256: [u8; 32],
    },
    /// DPS returned one of our own taken documents that is not our tip: its answer is behind.
    /// Neither a confirmation nor a divergence — ask again.
    AnswerBehind { dps_last_chk_id: String },
    /// DPS's latest check is not our tip (or its content cannot be read).
    Diverged { dps_last_chk_id: String },
}

/// The tax service's chain tip as its latest check (`lastChk`) shows it:
/// `sha256(eContent(data_sign))` — the hash of the signed content it holds (an attached CMS).
/// `None` when `data_sign` carries no readable content. The recipe [`tip_consistency`] trusts,
/// shared with the late confirmation of a code request whose answer was lost
/// (`offline_code_replenish::clear_ambiguity`), so the two cannot compute the tip differently.
pub fn last_chk_content_hash(data_sign: &[u8]) -> Option<[u8; 32]> {
    prro_crypto::cms::signed_data::extract_econtent(data_sign)
        .ok()
        .map(|content| Sha256::digest(&content).into())
}

/// Is the check DPS returned from `lastChk` our own tip?  The ONE decision shared by the
/// boot tip guard ([`run_boot_tip_guard`]) and the operator's `admin recheck-tip`, so the
/// two cannot drift apart.
///
/// - `Match` (its id is our newest submitted `server_fiscal_no`) → consistent,
///   [`TipMatchedBy::ServerFiscalNo`].
/// - `Mismatch` → consistent ONLY if `sha256(eContent(data_sign))` equals our DELIVERED chain
///   tip, read through the one projection
///   [`fiscal_documents::delivered_chain_tip_unsigned_xml_sha256`]: the active chain tip
///   (it folds in the T=112 witness and the rewind marker) when nothing of our chain awaits
///   delivery, else the element our undelivered offline tail chains from →
///   [`TipMatchedBy::ChainTipContent`].  A `data_sign` that is not an attached CMS has no
///   content and is NOT consistent; no chain tip is NOT consistent.
/// - `Mismatch` whose content is not our delivered tip but IS the request of the register's
///   outstanding ambiguity → [`TipConsistency::OwnOutstandingRequest`].  Callers that settle the
///   ambiguity with this very answer do so first (`settle_with_latest_check`): what is still
///   outstanding here could not be settled that way, the offline documents issued since having
///   been chained past the request.
/// - `Mismatch` that is neither, whose id is the `server_fiscal_no` of another SUBMITTED document
///   of ours → [`TipConsistency::AnswerBehind`].  The guard exists for a stale restore and for
///   someone else fiscalising on our register; in both the returned check is NOT one of ours.
/// - Any other outcome is not a returned check: `Err` (callers handle those themselves).
///
/// Why the content match is safe: a T=112 code request is a check DPS records as the
/// register's latest, under an id we never learn, and its content hash is exactly the seed
/// the request moved our chain to.  Offline documents issued after it chain FROM that seed
/// and stay undelivered until the drain, so until then the request is still the last thing
/// DPS took — the delivered tip, not the active one.  The guard exists for "the ledger is
/// behind DPS" (stale restore) and "someone else fiscalised on our register"; in both, DPS's
/// latest check is not where delivery of our chain stopped, so its content hash differs from
/// our delivered tip and the verdict stays `Diverged`.
///
/// Deliberately NOT "the delivered OR the active tip": a tail document the tax service already
/// holds while we still count it undelivered, with the node not stopped, is exactly what a
/// ledger restored from a mid-offline backup looks like — accepting it would let the drain send
/// that document a second time.  The legitimate lost-answer case holds the document and puts
/// the node in `STOP_MODE`, where the guard does not run.
///
/// Reads only (pool-bound, no transaction); no network.
pub async fn tip_consistency(
    pool: &SqlitePool,
    fiscal_number: &str,
    outcome: &super::last_chk_probe::ProbeOutcome,
) -> anyhow::Result<TipConsistency> {
    use super::last_chk_probe::ProbeOutcome;
    match outcome {
        ProbeOutcome::Match { ack } => Ok(TipConsistency::Consistent {
            dps_last_chk_id: ack.id.clone(),
            matched_by: TipMatchedBy::ServerFiscalNo,
        }),
        ProbeOutcome::Mismatch {
            actual_id,
            data_sign,
        } => {
            let theirs: Option<[u8; 32]> = last_chk_content_hash(data_sign);
            let ours =
                fiscal_documents::delivered_chain_tip_unsigned_xml_sha256(pool, fiscal_number)
                    .await?;
            let is_our_chain_tip = match (&ours, &theirs) {
                (Some(ours), Some(theirs)) => ours.as_slice() == theirs.as_slice(),
                _ => false,
            };
            if is_our_chain_tip {
                return Ok(TipConsistency::Consistent {
                    dps_last_chk_id: actual_id.clone(),
                    matched_by: TipMatchedBy::ChainTipContent,
                });
            }
            let outstanding =
                crate::services::offline_sync::offline_code_replenish::outstanding_ambiguity(
                    pool,
                    fiscal_number,
                )
                .await?;
            match outstanding {
                Some(ambiguity) if theirs == Some(ambiguity.request_sha256) => {
                    Ok(TipConsistency::OwnOutstandingRequest {
                        dps_last_chk_id: actual_id.clone(),
                        request_sha256: ambiguity.request_sha256,
                    })
                }
                // One of our own taken documents: neither a stale ledger nor a foreign check.
                _ if fiscal_documents::is_submitted_number(pool, fiscal_number, actual_id)
                    .await? =>
                {
                    Ok(TipConsistency::AnswerBehind {
                        dps_last_chk_id: actual_id.clone(),
                    })
                }
                _ => Ok(TipConsistency::Diverged {
                    dps_last_chk_id: actual_id.clone(),
                }),
            }
        }
        other => anyhow::bail!(
            "tip_consistency: lastChk returned no check ({other:?}) — there is no tip to compare"
        ),
    }
}

/// PR-B helper — flip the node to BLOCKED + write the CRITICAL
/// `TIP_GUARD_STALE_LEDGER` audit in ONE `with_immediate` envelope (the wire
/// probe already ran outside any tx).  No document-state transition; only
/// `node_state.mode` via the existing W10.3 setter.
async fn block_on_stale_tip(
    pool: &SqlitePool,
    fiscal_number: &str,
    expected: &str,
    observed: &str,
    divergence: &str,
) -> anyhow::Result<()> {
    use crate::db::repositories::node_state;
    let fn_owned = fiscal_number.to_string();
    let expected_owned = expected.to_string();
    let observed_owned = observed.to_string();
    let divergence_owned = divergence.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let updated = node_state::set_mode_blocked_tx(tx, &fn_owned).await?;
            // `false` = missing node_state row — a structural breach (the FN
            // just yielded an ACK doc, so its node_state row MUST exist).
            // Surface as an error so the envelope rolls back and the caller
            // observes the failure rather than silently "blocking" a ghost FN.
            anyhow::ensure!(
                updated,
                "tip-guard BLOCK: node_state row missing for FN {fn_owned} despite a non-empty ACK tail"
            );
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "divergence": divergence_owned,
                "expected_server_fiscal_no": expected_owned,
                "dps_last_chk_id": observed_owned,
                "rationale":
                    "boot tip-guard: our newest SUBMITTED tip's server_fiscal_no diverges from DPS lastChk (AUD-L4-2: the tip is the max-lnd submitted doc, which may be a non-ACK in-flight SENT — but a NotFound on a SENT tip defers to the drain and does NOT reach this block) — the node is behind DPS (stale restore) OR a foreign party fiscalised on this FN; node BLOCKED, no resend, no ledger repair",
            });
            audit_log::append_tx(
                tx,
                "node_state",
                &fn_owned,
                "TIP_GUARD_STALE_LEDGER",
                Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// PR-B helper — record a deferred (non-blocking) tip-guard probe failure as a
/// single audit row.  No state change; the guard re-runs on the next boot.
async fn defer_probe(
    pool: &SqlitePool,
    fiscal_number: &str,
    expected: &str,
    failure_label: &str,
    reason: &str,
    severity: Severity,
) -> anyhow::Result<()> {
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "expected_server_fiscal_no": expected,
        "failure_label": failure_label,
        "failure_reason": reason,
        "rationale":
            "boot tip-guard: lastChk probe failed; node NOT blocked (offline-first); guard re-runs on next boot",
    });
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        "TIP_GUARD_PROBE_DEFERRED",
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// W11 PR-2b — SENT crash-recovery orchestrator.  Allocates a fresh
/// `transport_trace` row, runs `last_chk_probe::probe` (network,
/// OUTSIDE any `with_immediate`), then dispatches on `ProbeOutcome`:
///
/// - **Match**: `advance_sent_to_kvt1_from_probe` → state Sent → Kvt1
///   + KVT1_RAW persisted from ack.data_sign + trace completion.
/// - **Mismatch**: `cas_sent_to_manual_reconciliation_from_probe` →
///   state Sent → RequiresManualReconciliation (operator handoff per
///   W0-3 §6.4-b; whitelist edge from prep PR #35) + trace completion
///   with `Rejected` outcome.  Only when the returned check is not ours: one
///   of our NEWER taken documents supersedes, one of our OLDER ones is an
///   answer that is behind — both leave the doc in SENT.
/// - **NotFound**: `cas_sent_not_found_to_manual_from_probe` → state
///   Sent → RequiresManualReconciliation + node STOP + trace completion
///   with `RetryableServer` (`retry_class = NULL`).  CS-3 S7-1 F2: a Sent
///   doc DPS reports NotFound is issuance-AMBIGUOUS → escalate, NOT the
///   retired two-tick Sent → ErrorRetryable redrive (R6 killed blind re-drive).
/// - **TransportRetry / DecodeEscalate / Unexpected**:
///   `complete_probe_trace_no_state_change` → trace completion +
///   `BOOT_SENT_PROBE_DEFERRED` audit; doc stays in SENT for next
///   boot tick.
///
/// Doc with `server_fiscal_no = None` is a structural breach (SENT
/// requires the transport_request_id to have been recorded); we emit
/// `BOOT_DISPATCH_ERROR` + return without further dispatch.
///
/// **B1 reuse (audit pass-2, 2026-06-11):** visibility raised
/// `private → pub(crate)` so the runtime online-convergence tick
/// (`services::reconciliation::online_convergence`) re-drives a *resting*
/// online `SENT` doc through THE SAME arm — same probe → {Match→Kvt1 /
/// Mismatch→Manual / NotFound→ER / TransportRetry/DecodeEscalate→hold}
/// dispatch, not a copy.  No behaviour change; the tick simply invokes the
/// identical recovery arm outside the boot path (mirrors spec §2).
pub(crate) async fn dispatch_sent_via_probe(
    pool: &SqlitePool,
    deps: &super::RuntimeView<'_>,
    doc: &crate::db::repositories::fiscal_documents::DocumentRow,
    histogram: &mut DispatchHistogram,
) -> anyhow::Result<()> {
    use super::last_chk_probe::{self, ProbeOutcome};
    let doc_id = doc.document_id;

    // Read expected wire id from the persisted SENT marker.
    let expected_id = match doc.server_fiscal_no.clone() {
        Some(s) => s,
        None => {
            emit_dispatch_error(
                pool,
                doc_id,
                "c-sent-no-server-fiscal-no",
                &anyhow::anyhow!(
                    "doc {doc_id:?} in SENT lacks server_fiscal_no — cannot probe last_chk"
                ),
                histogram,
            )
            .await?;
            return Ok(());
        }
    };

    // Allocate transport_trace recovery row inside a dedicated tx —
    // BEGIN IMMEDIATE serialises the `MAX(attempt_no)+1` read.
    // `request_envelope_sha256` is zero-bytes because a probe is a
    // query, not a wire submit; there is no envelope payload.
    //
    // M1-08 (architect ruling item 8, 2026-06-11): this alloc is Envelope 1 of
    // the only multi-envelope boot window with durable PRE-CAS state — a crash
    // after this commits but before the CAS below leaves an ORPHAN probe row,
    // and the next boot re-runs this arm and allocates ANOTHER probe row
    // (double-allocation).  That is accepted as BENIGN with NO resume mechanics:
    // the orphan is an inert audit row, the probe never resends, and since
    // M1-04 `attempts_used` counts `is_probe = 0` rows ONLY the orphaned probes
    // no longer pollute the ER-redrive budget (the double-alloc's sole prior
    // harm).  Pinned by `tests/kill_point_matrix.rs::k7_…`.
    let backend_id = doc.backend_profile_id.clone();
    let transport_id = doc.transport_profile_id.clone();
    let attempt_no = with_immediate(pool, move |tx| {
        Box::pin(async move {
            transport_trace::allocate_and_insert_tx(
                tx,
                doc_id,
                transport_trace::NewAttempt {
                    backend_profile_id: backend_id,
                    transport_profile_id: transport_id,
                    request_envelope_sha256: [0u8; 32],
                    // M1 item 4: a READ-ONLY last_chk probe — excluded from the
                    // ER-redrive send budget (`attempts_used`).
                    is_probe: true,
                },
            )
            .await
            .map_err(anyhow::Error::from)
        })
    })
    .await?;

    // Capture wire times around the probe (network call, no tx).
    let wire_started = iso8601_now();
    let outcome = last_chk_probe::probe(deps.dps, deps.fn_sign, &expected_id).await;
    let wire_finished = iso8601_now();

    // A `Mismatch` whose check is a NEWER element of our own chain proves the tax service holds this
    // document (a newer sale, or a granted T=112 code request, chained from it — or an ambiguous code
    // request whose `<MAC>` is our delivered tip): complete it.  Without
    // this the id-only arms below left it `SENT` for good ("superseded" — its own `lastChk` answer
    // can never come back) or sent it to manual reconciliation (a code request's id is none of our
    // documents) — either way blocking the shift's Z quiescence.  Read-only; decided before the
    // id-only arms, which keep every other `Mismatch` exactly as before.
    if held_by_newer_chain_check(pool, doc, &outcome).await? {
        if let ProbeOutcome::Mismatch {
            actual_id,
            data_sign,
        } = &outcome
        {
            match complete_sent_held_by_newer_chain_check(
                pool,
                doc,
                &expected_id,
                attempt_no,
                actual_id,
                data_sign,
                &wire_started,
                &wire_finished,
            )
            .await
            {
                Ok(()) => histogram.sent_held_by_newer_chain_check += 1,
                Err(e) => {
                    emit_dispatch_error(
                        pool,
                        doc_id,
                        "c-sent-mismatch-held-by-newer-chain-check",
                        &e,
                        histogram,
                    )
                    .await?
                }
            }
            return Ok(());
        }
    }

    match outcome {
        ProbeOutcome::Match { ack } => {
            match advance_sent_to_kvt1_from_probe(
                pool,
                doc_id,
                attempt_no,
                &ack,
                &wire_started,
                &wire_finished,
            )
            .await
            {
                Ok(_) => histogram.sent_match_to_kvt1 += 1,
                Err(e) => emit_dispatch_error(pool, doc_id, "c-sent-match", &e, histogram).await?,
            }
        }
        ProbeOutcome::Mismatch { actual_id, .. } => {
            // M1-02 fix (architect ruling item 2(b), 2026-06-11) + M2-N4
            // (architect ruling, 2026-06-13).  A SENT doc was provably DPS-acked
            // (SENT ⇒ WireDecision::Sent); a Mismatch means DPS's FN-scoped
            // last_chk tip is a DIFFERENT doc.  It is a benign SUPERSESSION
            // (hold SENT, TIP_SUPERSEDED, defer to doc-scoped confirmation)
            // ONLY if the DPS tip `actual_id` is the `server_fiscal_no` of one
            // of OUR newer submitted docs (lnd > this doc's).  A FOREIGN/garbage
            // tip (someone else fiscalised on the FN, or DPS-state divergence)
            // — even when a newer submitted doc of ours exists — is NOT benign:
            // it is genuine structural drift → terminalise to
            // RequiresManualReconciliation.  M2-N4 closes the prior gap where
            // superseded was decided on local `max_lnd` alone (actual_id only
            // forensic), which masked real drift.  Shared arm: boot SENT-recovery
            // AND the online-convergence tick both reach here (one fix point).
            let newer_submitted = crate::db::repositories::fiscal_documents::submitted_above_lnd(
                pool,
                &doc.fiscal_number,
                doc.lnd,
            )
            .await?;
            let tip_is_ours = newer_submitted.iter().any(|(_, sfn)| sfn == &actual_id);
            if tip_is_ours {
                // `m` = max lnd of our newer submitted set = max_submitted_lnd
                // (this doc's lnd is below all of them) — for the audit payload.
                let m = newer_submitted
                    .iter()
                    .map(|(lnd, _)| *lnd)
                    .max()
                    .expect("tip_is_ours implies newer_submitted is non-empty");
                match complete_probe_trace_tip_superseded(
                    pool,
                    doc_id,
                    attempt_no,
                    &wire_started,
                    &wire_finished,
                    &actual_id,
                    doc.lnd,
                    m,
                )
                .await
                {
                    Ok(_) => histogram.sent_mismatch_superseded += 1,
                    Err(e) => {
                        emit_dispatch_error(
                            pool,
                            doc_id,
                            "c-sent-mismatch-superseded",
                            &e,
                            histogram,
                        )
                        .await?
                    }
                }
            } else if let Some(returned_lnd) =
                crate::db::repositories::fiscal_documents::submitted_below_lnd_with_number(
                    pool,
                    &doc.fiscal_number,
                    doc.lnd,
                    &actual_id,
                )
                .await?
            {
                // The mirror of the test above: the returned check is OURS and OLDER than this
                // document, whose send the tax service answered with a number — the answer is
                // behind and settles nothing. As an unanswered probe (`sent_probe_failure_deferred`):
                // the document stays SENT, asked again on the next pass, no limit counted.
                match complete_probe_trace_last_chk_behind(
                    pool,
                    &doc.fiscal_number,
                    doc_id,
                    attempt_no,
                    &wire_started,
                    &wire_finished,
                    &actual_id,
                    doc.lnd,
                    returned_lnd,
                )
                .await
                {
                    Ok(_) => histogram.sent_probe_failure_deferred += 1,
                    Err(e) => {
                        emit_dispatch_error(pool, doc_id, "c-sent-mismatch-behind", &e, histogram)
                            .await?
                    }
                }
            } else {
                match cas_sent_to_manual_reconciliation_from_probe(
                    pool,
                    doc_id,
                    attempt_no,
                    &actual_id,
                    &wire_started,
                    &wire_finished,
                )
                .await
                {
                    Ok(_) => histogram.sent_mismatch_to_manual += 1,
                    Err(e) => {
                        emit_dispatch_error(pool, doc_id, "c-sent-mismatch", &e, histogram).await?
                    }
                }
            }
        }
        ProbeOutcome::NotFound => {
            match cas_sent_not_found_to_manual_from_probe(
                pool,
                doc_id,
                &doc.fiscal_number,
                attempt_no,
                &wire_started,
                &wire_finished,
            )
            .await
            {
                Ok(_) => histogram.sent_not_found_to_manual += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-sent-notfound", &e, histogram).await?
                }
            }
        }
        ProbeOutcome::TransportRetry { reason } => {
            match complete_probe_trace_no_state_change(
                pool,
                doc_id,
                attempt_no,
                &wire_started,
                &wire_finished,
                transport_trace::OutcomeKind::RetryableTransport,
                "LAST_CHK_TRANSPORT_RETRY",
                &reason,
            )
            .await
            {
                Ok(_) => histogram.sent_probe_failure_deferred += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-sent-probe-transport", &e, histogram)
                        .await?
                }
            }
        }
        ProbeOutcome::DecodeEscalate { reason } => {
            match complete_probe_trace_no_state_change(
                pool,
                doc_id,
                attempt_no,
                &wire_started,
                &wire_finished,
                transport_trace::OutcomeKind::RetryableServer,
                "LAST_CHK_DECODE_ESCALATE",
                &reason,
            )
            .await
            {
                Ok(_) => histogram.sent_probe_failure_deferred += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-sent-probe-decode", &e, histogram).await?
                }
            }
        }
        ProbeOutcome::Unexpected { dps_error, .. } => {
            match complete_probe_trace_no_state_change(
                pool,
                doc_id,
                attempt_no,
                &wire_started,
                &wire_finished,
                transport_trace::OutcomeKind::RetryableServer,
                "LAST_CHK_UNEXPECTED",
                &dps_error,
            )
            .await
            {
                Ok(_) => histogram.sent_probe_failure_deferred += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-sent-probe-unexpected", &e, histogram)
                        .await?
                }
            }
        }
    }
    Ok(())
}

/// M3a hardening pass 1 — CAS `ErrorRetryable → RequiresManualReconciliation`
/// for ER docs whose durable `retry_class` indicates the recovery
/// branch is NOT auto-retryable (FnConfigError, WrapperBug,
/// OperatorEscalation, MacRecovery, TerminalReject).
///
/// Single `with_immediate` envelope: CAS `ErrorRetryable →
/// RequiresManualReconciliation` (whitelisted at base — see
/// `fiscal_documents::allowed_transition` line 160) + audit
/// `BOOT_ER_ESCALATED_TO_MANUAL`.  No DPS call; no signing.
///
/// **Severity selection.**  Caller passes `severity` per class:
///   - `Severity::Error` for FnConfigError / WrapperBug /
///     OperatorEscalation / MacRecovery (durable evidence indicates
///     operator action needed; not retryable but expected).
///   - `Severity::Critical` for TerminalReject (a TerminalReject row
///     should have landed the doc directly in `Rejected`, never in
///     `ErrorRetryable` — observing it here is a structural breach).
///
/// CAS guard `WHERE state = 'ERROR_RETRYABLE'` makes a second
/// invocation a no-op (idempotent under boot replay).
pub async fn cas_error_retryable_to_manual_reconciliation(
    pool: &SqlitePool,
    doc_id: DocumentId,
    retry_class_str: &str,
    severity: crate::db::models::enums::Severity,
) -> anyhow::Result<bool> {
    let retry_class_owned = retry_class_str.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // M3b W1 — service-layer helper: whitelist gate + audit
            // only on Applied.
            let outcome = transition_with_audit(
                tx,
                doc_id,
                DocState::ErrorRetryable,
                DocState::RequiresManualReconciliation,
                "BOOT_ER_ESCALATED_TO_MANUAL",
                severity,
                || {
                    serde_json::json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "branch": "c-error-retryable-escalated",
                        "retry_class": retry_class_owned,
                        "rationale":
                            "ErrorRetryable + non-retryable durable retry_class — operator triage required; no auto-retry per stage_send §4.2",
                    })
                },
            )
            .await?;
            let applied = matches!(outcome, TransitionOutcome::Applied);
            if applied {
                stop_node_for_escalated_doc(tx, doc_id).await?;
            }
            Ok::<bool, anyhow::Error>(applied)
        })
    })
    .await
}

/// B4 re-audit (internal MAJOR — the '+STOP' half): halt the node in the SAME tx as an
/// `ErrorRetryable → RequiresManualReconciliation` escalation, so a PERSISTENT doc-level failure
/// (e.g. -13 FnConfigError) cannot mint an unbounded ER→RMR stream while the node stays `Online`
/// (the cashier would get 202s forever, node never halts). Before this, only the offline-drain path
/// set STOP; the online/boot ER→RMR sites escalated the doc but left the node `Online`.
async fn stop_node_for_escalated_doc(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    doc_id: DocumentId,
) -> anyhow::Result<()> {
    let fscl: String =
        sqlx::query_scalar("SELECT fiscal_number FROM fiscal_documents WHERE document_id = ?")
            .bind(doc_id.as_bytes().as_slice())
            .fetch_one(&mut **tx)
            .await?;
    let ok = crate::db::repositories::node_state::set_mode_stop_mode_tx(tx, &fscl).await?;
    if !ok {
        anyhow::bail!(
            "stop_node_for_escalated_doc: node_state row missing for escalated doc {doc_id:?} — \
             cannot set STOP_MODE"
        );
    }
    Ok(())
}

/// M3a hardening pass 1 — H2 closure: CAS `ErrorRetryable →
/// RequiresManualReconciliation` for ER/TransientRetry docs whose
/// boot-attempt budget (`attempts_used(doc_id) >=
/// MAX_BOOT_ATTEMPTS`) is exhausted.  Same single `with_immediate`
/// envelope as the per-class escalation helper, but with a
/// distinct audit type so operator dashboards can alert on the
/// "infinite TransientRetry stuck" signal separately from
/// per-class non-retryable escalations.
///
/// Payload carries `attempts_used`, `max_boot_attempts`, and
/// `retry_class` for forensics.  Severity::Error (operator triage
/// required, but not a structural breach).
async fn cas_error_retryable_budget_exhausted(
    pool: &SqlitePool,
    doc_id: DocumentId,
    attempts_used: i64,
    retry_class_str: &str,
) -> anyhow::Result<bool> {
    let retry_class_owned = retry_class_str.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // M3b W1 — service-layer helper composition.
            let outcome = transition_with_audit(
                tx,
                doc_id,
                DocState::ErrorRetryable,
                DocState::RequiresManualReconciliation,
                "BOOT_ER_BUDGET_EXHAUSTED",
                Severity::Error,
                || {
                    serde_json::json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "branch": "c-error-retryable-budget-exhausted",
                        "retry_class": retry_class_owned,
                        "attempts_used": attempts_used,
                        "max_boot_attempts": MAX_BOOT_ATTEMPTS,
                        "rationale":
                            "TransientRetry boot-attempt budget exhausted (attempts_used >= MAX_BOOT_ATTEMPTS); doc would re-burn DPS quota every boot tick without escalation; operator triage required per W9 freeze §4.0",
                    })
                },
            )
            .await?;
            let applied = matches!(outcome, TransitionOutcome::Applied);
            if applied {
                // B4 re-audit: halt the node atomically (budget-exhausted ER → RMR is the same
                // manual-triage escalation as the per-class one; the node must not stay Online).
                stop_node_for_escalated_doc(tx, doc_id).await?;
            }
            Ok::<bool, anyhow::Error>(applied)
        })
    })
    .await
}

/// M3a hardening pass 1 — emit a forensic audit for an ER doc held
/// without state change (ProbeRequired / indeterminate `retry_class`).
/// No CAS, no DPS — the doc stays in `ErrorRetryable` until M5's
/// generic SENDING reconciler (ProbeRequired) handles it OR an
/// operator manually resolves the indeterminate state.
async fn emit_error_retryable_hold_audit(
    pool: &SqlitePool,
    doc_id: DocumentId,
    event_type: &'static str,
    severity: crate::db::models::enums::Severity,
    retry_class_label: &str,
    rationale: &'static str,
) -> anyhow::Result<()> {
    let payload = serde_json::json!({
        "document_id": hex_lower(doc_id.as_bytes()),
        "branch": "c-error-retryable-hold",
        "retry_class": retry_class_label,
        "rationale": rationale,
    });
    audit_log::append(
        pool,
        "fiscal_document",
        &hex_lower(doc_id.as_bytes()),
        event_type,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// M3a hardening pass 1 — ER recovery orchestrator.  Reads the
/// doc's last-attempt `retry_class` from `transport_trace` and
/// dispatches by class:
///
///   - **`TransientRetry`** → `stage_send::run` (Pattern B
///     `ErrorRetryable → Sending → wire`).  Existing W11 PR-2a
///     wiring; histogram counter `error_retryable_dispatched`.
///   - **`FnConfigError` / `WrapperBug` / `OperatorEscalation` /
///     `MacRecovery`** → CAS `ErrorRetryable →
///     RequiresManualReconciliation` (Severity::Error).
///     `BOOT_ER_ESCALATED_TO_MANUAL`; counter
///     `error_retryable_escalated_to_manual`.
///   - **`TerminalReject`** → same CAS but `Severity::Critical`
///     (structurally inconsistent: TerminalReject should target
///     `Rejected` directly, never ER).
///   - **`ProbeRequired`** → hold; audit `BOOT_ER_PROBE_DEFERRED`
///     (Severity::Warning); counter `error_retryable_probe_deferred`.
///     Submit-time `last_chk` reconciliation is deferred to M5 per
///     PRRO_GATE-6bj M3a closure annotation.
///   - **`None` (missing / unknown / pre-migration-012 NULL)** →
///     hold; audit `BOOT_ER_RETRY_CLASS_INDETERMINATE`
///     (Severity::Error — durable evidence missing); counter
///     `error_retryable_indeterminate_deferred`.
///
/// **Why the filter is mandatory.**  `stage_send::run`'s module
/// docs (lines 33-40) explicitly call out that calling `run`
/// repeatedly on a non-`TransientRetry` ER doc produces an
/// unbounded crash-loop: same envelope, same server reply, same
/// `ErrorRetryable` landing.  This dispatcher implements the
/// "tests + ops scripts MUST manually filter" guidance the W7
/// design freeze flagged.
async fn dispatch_error_retryable_by_class(
    pool: &SqlitePool,
    // CS-3 S7-1 (R6): this dispatcher is escalation-only now — the transient re-wire arm was
    // deleted, so the DPS view is intentionally unused. Kept in the signature for stability with
    // the boot cohort loop's `Some(deps)` call-site; a full param drop is deferred to the R7 sweep.
    _deps: &super::RuntimeView<'_>,
    doc: &crate::db::repositories::fiscal_documents::DocumentRow,
    histogram: &mut DispatchHistogram,
) -> anyhow::Result<()> {
    use crate::services::reconciliation::er_redrive_policy::{
        evaluate_er_redrive, ErRedriveDecision,
    };
    use crate::services::write_path::error_routing::RetryClass;

    let doc_id = doc.document_id;

    // M3b W9b ER-class-guard: the redrive-vs-escalate decision is
    // shared with the W9b backlog drain.  Boot owns the BOOT_ER_* audit
    // taxonomy + DispatchHistogram counter projection below; drain owns
    // its OFFLINE_DRAIN_* projection separately
    // (`backlog_drain::process_via_er_class_guard`).
    let decision = evaluate_er_redrive(pool, doc_id).await?;

    match decision {
        // CS-3 S7-1 (R6): the `Redrive` arm is DELETED. A transient ErrorRetryable no longer
        // re-invokes `stage_send::run` at boot (that would be a SECOND wire for an already
        // CALL_STARTED doc — double-issue). `evaluate_er_redrive` now returns
        // `EscalateManual { TransientRetry }`, handled by the EscalateManual arm below → RMR.
        ErRedriveDecision::BudgetExhausted { attempts_used } => {
            // M3a hardening pass 1 — H2 closure: enforce the
            // boot-attempt budget cap.  `MAX_BOOT_ATTEMPTS = 5` is
            // declared in W9 freeze §4.0; without this gate an
            // infinitely-failing TransientRetry doc would re-burn DPS
            // quota on every boot tick.  `attempts_used` counts ALL
            // transport_trace rows for the doc (both completed and
            // in-flight), so the cap covers crash-mid-send attempts.
            match cas_error_retryable_budget_exhausted(
                pool,
                doc_id,
                attempts_used,
                RetryClass::TransientRetry.as_str(),
            )
            .await
            {
                Ok(_) => histogram.error_retryable_budget_exhausted += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-error-retryable-budget", &e, histogram)
                        .await?
                }
            }
        }
        ErRedriveDecision::EscalateManual { class: rc } => {
            match cas_error_retryable_to_manual_reconciliation(
                pool,
                doc_id,
                rc.as_str(),
                crate::db::models::enums::Severity::Error,
            )
            .await
            {
                Ok(_) => histogram.error_retryable_escalated_to_manual += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-error-retryable-escalate", &e, histogram)
                        .await?
                }
            }
        }
        ErRedriveDecision::EscalateInconsistent { class: rc } => {
            // Structurally inconsistent: TerminalReject targets `Rejected`
            // directly per `error_routing::route_dps_error`; an ER doc
            // tagged TerminalReject is durable evidence of a routing /
            // CAS skew.  Escalate with CRITICAL severity.
            match cas_error_retryable_to_manual_reconciliation(
                pool,
                doc_id,
                rc.as_str(),
                crate::db::models::enums::Severity::Critical,
            )
            .await
            {
                Ok(_) => histogram.error_retryable_escalated_to_manual += 1,
                Err(e) => {
                    emit_dispatch_error(
                        pool,
                        doc_id,
                        "c-error-retryable-terminal-inconsistent",
                        &e,
                        histogram,
                    )
                    .await?
                }
            }
        }
        ErRedriveDecision::HoldProbeRequired => {
            match emit_error_retryable_hold_audit(
                pool,
                doc_id,
                "BOOT_ER_PROBE_DEFERRED",
                crate::db::models::enums::Severity::Warning,
                RetryClass::ProbeRequired.as_str(),
                "ProbeRequired retry_class — submit-time last_chk reconciliation deferred to M5 generic SENDING reconciler (per PRRO_GATE-6bj M3a annotation); doc stays in ERROR_RETRYABLE",
            )
            .await
            {
                Ok(_) => histogram.error_retryable_probe_deferred += 1,
                Err(e) => {
                    emit_dispatch_error(pool, doc_id, "c-error-retryable-probe", &e, histogram)
                        .await?
                }
            }
        }
        ErRedriveDecision::HoldIndeterminate => {
            // Durable retry_class is missing / unknown / pre-migration-012
            // NULL — recovery has no evidence to choose a class.  Per
            // `RetryClass::from_wire_str` contract (`error_routing.rs:125-140`),
            // None is treated as "indeterminate from durable evidence",
            // forwarded to manual triage rather than auto-retried.
            match emit_error_retryable_hold_audit(
                pool,
                doc_id,
                "BOOT_ER_RETRY_CLASS_INDETERMINATE",
                crate::db::models::enums::Severity::Error,
                "<none>",
                "ER doc has no durable retry_class (transport_trace row missing OR retry_class NULL/unknown); operator triage required; doc stays in ERROR_RETRYABLE",
            )
            .await
            {
                Ok(_) => histogram.error_retryable_indeterminate_deferred += 1,
                Err(e) => {
                    emit_dispatch_error(
                        pool,
                        doc_id,
                        "c-error-retryable-indeterminate",
                        &e,
                        histogram,
                    )
                    .await?
                }
            }
        }
    }
    Ok(())
}

/// Tiny ISO-8601 helper for `last_chk` wire-time capture.  Uses
/// `chrono::Utc::now()` — same source the W7 stage_send wire-time
/// path uses.  Lives here (not in a shared module) because boot
/// recovery is the only ctx-needy reader.
fn iso8601_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// W11 PR-2b — PREPARED crash-recovery orchestrator.
///
/// W0-3 §6.1 mandates: a PREPARED doc crashed before sign / send.
/// Recovery drives forward through the canonical W6 + W7 chain:
/// `stage_sign::run` (Prepared → Signed) → `stage_send::run`
/// (Signed → Sending → Sent / routed target).  Both stages manage
/// their own `with_immediate` envelopes; `dispatch_prepared_via_chain`
/// itself does NO crypto / network IO inside any envelope (W3
/// invariant preserved structurally).
///
/// **WorkerContext reconstruction.**  `DocumentRow` does not carry
/// the payload columns stage_sign needs (`business_ts`,
/// `payload_json`, `total_sum_kop`, `payload_sha256_canonical`); the
/// inbox row, node_state, and active_shift also live outside the
/// dispatcher's signature.  A single short `with_immediate` envelope
/// reads all five in one atomic snapshot:
///   1. raw SELECT of fiscal_documents payload extras (no DocumentRow
///      extension to keep PR-2b minimal-diff);
///   2. raw SELECT of the matching inbox row (no `ingress_inbox`
///      pool/tx reader exists — this is the sole caller, so the read
///      lives inline);
///   3. `node_state::get_tx` (single source of truth — the live worker
///      reads node_state inside stage 1 the same way);
///   4. `shifts::get_tx` when `node_state.shift_state == Opened` AND
///      `current_shift_id IS Some`.
///
/// The envelope contains ONLY reads + struct decoding; foreign IO
/// (crypto, DPS) is invoked AFTER the envelope returns.
///
/// **histogram contract.**  `prepared_dispatched += 1` on the
/// stage_send happy path.  Both stage_sign and stage_send errors
/// route through `emit_dispatch_error` (M3 try-and-audit shim);
/// doc state stays in PREPARED (stage_sign error before CAS) or
/// SIGNED (stage_sign succeeded, stage_send error) depending on
/// where the chain failed — next boot tick re-dispatches via the
/// appropriate arm.
async fn dispatch_prepared_via_chain(
    pool: &SqlitePool,
    deps: &super::RuntimeView<'_>,
    doc: &crate::db::repositories::fiscal_documents::DocumentRow,
    histogram: &mut DispatchHistogram,
) -> anyhow::Result<()> {
    use crate::db::repositories::{
        ingress_inbox::InboxRow, node_state, shifts, signing_config_snapshots,
    };
    use crate::services::write_path::stage_sign;
    use crate::services::write_path::types::{CanonicalFiscalCommand, WorkerContext};
    use sqlx::Row as _;

    let doc_id = doc.document_id;
    let fn_id_for_read = doc.fiscal_number.clone();
    // Capture doc.doc_type as owned `Copy` value BEFORE the
    // `with_immediate` closure — the closure must not borrow the
    // `&DocumentRow` parameter (its lifetime is non-`'static`, but
    // `Box::pin(async move {...})` futures returned by `with_immediate`
    // need to be `'static`).
    let doc_type_copy = doc.doc_type;

    // M3a hardening pass 1 — Patch 3 (PREPARED replay drift detection).
    // The snapshot envelope cross-checks `fiscal_documents` row against
    // its matching `ingress_inbox` row (per stage_acquire step 1b at
    // `stage_acquire.rs:58-89`).  On any mismatch, return the `Drift`
    // outcome WITHOUT proceeding to stage_sign; the caller emits a
    // CRITICAL audit + holds the doc in PREPARED.  Live `stage_acquire`
    // already fail-closes on drift at first ingress; recovery
    // re-asserts the same invariant on every boot tick.
    type PreparedInputs = (
        CanonicalFiscalCommand,
        InboxRow,
        node_state::NodeStateRow,
        Option<shifts::ShiftRow>,
    );

    enum SnapshotOutcome {
        // PreparedInputs is large (≈ 250 bytes — InboxRow + NodeStateRow +
        // optional ShiftRow); box the success variant to keep the enum
        // discriminant cheap (clippy::large_enum_variant).
        Ok(Box<PreparedInputs>),
        Drift {
            fd_fiscal_number: String,
            inbox_fiscal_number: String,
            fd_payload_sha_hex: String,
            inbox_payload_sha_hex: String,
            fd_doc_type: String,
            inbox_operation_type: String,
            /// M3a hardening pass 2 — Finding 4 closure: byte-equality
            /// check between `fd.payload_json` and `inbox.payload_json`
            /// catches drift the hash-only check would miss (DB
            /// corruption / hand-edit where one column was updated
            /// without the other; payload-level mutation between
            /// stage_acquire write and recovery read).  `true` when
            /// the two `payload_json` strings differ verbatim.
            payload_json_mismatch: bool,
        },
    }

    // (1) Atomic snapshot — fiscal_documents extras + inbox + node_state
    // + active_shift, all inside one short `with_immediate` envelope.
    // No foreign IO; W3 invariant preserved.
    let inputs_result: anyhow::Result<SnapshotOutcome> = with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (1a) Read payload columns + request_id + fiscal_number
            // from fiscal_documents (fiscal_number additionally needed
            // for the drift cross-check against inbox row).
            let fd_row = sqlx::query(
                "SELECT request_id, fiscal_number, business_ts, total_sum_kop, payload_json, \
                        payload_sha256_canonical, source_sha256 \
                 FROM fiscal_documents WHERE document_id = ?",
            )
            .bind(DbDocumentId(doc_id))
            .fetch_one(&mut **tx)
            .await?;
            let request_id_v: Vec<u8> = fd_row.try_get("request_id")?;
            let request_id: [u8; 16] = request_id_v.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!("fiscal_documents.request_id length != 16 for doc {doc_id:?}")
            })?;
            let fd_fiscal_number: String = fd_row.try_get("fiscal_number")?;
            let business_ts: String = fd_row.try_get("business_ts")?;
            let total_sum_kop: Option<i64> = fd_row.try_get("total_sum_kop")?;
            let payload_json: String = fd_row.try_get("payload_json")?;
            let sha_v: Vec<u8> = fd_row.try_get("payload_sha256_canonical")?;
            let payload_sha: [u8; 32] = sha_v.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!(
                    "fiscal_documents.payload_sha256_canonical length != 32 for doc {doc_id:?}"
                )
            })?;
            // RS-3 A1Z (migration 024): the SOURCE/wire hash, NULL on pre-024
            // legacy docs. `Some` → drift-check against the inbox wire hash;
            // `None` → fall back to the legacy payload-hash compare below.
            let fd_source_sha: Option<[u8; 32]> = {
                let v: Option<Vec<u8>> = fd_row.try_get("source_sha256")?;
                match v {
                    Some(b) => Some(b.as_slice().try_into().map_err(|_| {
                        anyhow::anyhow!(
                            "fiscal_documents.source_sha256 length != 32 for doc {doc_id:?}"
                        )
                    })?),
                    None => None,
                }
            };

            // (1b) Read the matching inbox row.  No `ingress_inbox`
            // pool/tx reader exists today; PR-2b is the sole caller,
            // so the read lives inline rather than adding a one-off
            // repo helper.
            let req_slice: &[u8] = &request_id;
            let inbox_row_db = sqlx::query(
                "SELECT request_id, fiscal_number, protocol, operation_type, \
                        idempotency_key, status, payload_json, \
                        payload_sha256_canonical, correlation_id, received_at, \
                        signed_by_cashier_id, driver_id, business_ts, total_sum_kop \
                 FROM ingress_inbox WHERE request_id = ?",
            )
            .bind(req_slice)
            .fetch_one(&mut **tx)
            .await?;
            let inbox_request_id_v: Vec<u8> = inbox_row_db.try_get("request_id")?;
            let inbox_request_id: [u8; 16] =
                inbox_request_id_v.as_slice().try_into().map_err(|_| {
                    anyhow::anyhow!("ingress_inbox.request_id length != 16 for doc {doc_id:?}")
                })?;
            let inbox_sha_v: Vec<u8> = inbox_row_db.try_get("payload_sha256_canonical")?;
            let inbox_sha: [u8; 32] = inbox_sha_v.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!(
                    "ingress_inbox.payload_sha256_canonical length != 32 for doc {doc_id:?}"
                )
            })?;
            let inbox_row = InboxRow {
                request_id: inbox_request_id,
                fiscal_number: inbox_row_db.try_get("fiscal_number")?,
                protocol: inbox_row_db.try_get::<DbProtocol, _>("protocol")?.0,
                operation_type: inbox_row_db.try_get("operation_type")?,
                idempotency_key: inbox_row_db.try_get("idempotency_key")?,
                status: inbox_row_db.try_get("status")?,
                payload_json: inbox_row_db.try_get("payload_json")?,
                payload_sha256_canonical: inbox_sha,
                correlation_id: inbox_row_db.try_get("correlation_id")?,
                received_at: inbox_row_db.try_get("received_at")?,
                signed_by_cashier_id: inbox_row_db.try_get("signed_by_cashier_id")?,
                driver_id: inbox_row_db.try_get("driver_id")?,
                business_ts: inbox_row_db.try_get("business_ts")?,
                total_sum_kop: inbox_row_db.try_get("total_sum_kop")?,
            };

            // M3a hardening pass 1 — Patch 3 (drift cross-check).
            // stage_acquire step 1b establishes the invariant at first
            // ingress: `(fd.fiscal_number, fd.payload_sha256_canonical,
            // fd.doc_type)` MUST equal `(inbox.fiscal_number,
            // inbox.payload_sha256_canonical, inbox.operation_type)`.
            //
            // M3a hardening pass 2 — Finding 4: extended with explicit
            // `payload_json` byte-equality between fd and inbox.  The
            // hash-only check from pass 1 left a defence-in-depth gap:
            // DB corruption / hand-edit could mutate one row's
            // `payload_json` without re-hashing the other's
            // `payload_sha256_canonical`, and the snapshot would have
            // built `WorkerContext.command` from `fd.payload_json` even
            // though that bytes no longer matched what inbox / hash
            // attested to.  Adding the byte-equality closes that gap
            // before stage_sign runs canonical-XML build on
            // `command.payload_json`.  Recompute of canonical hash is
            // intentionally deferred to follow-up (no Rust-side
            // canonicalization helper exists in M3a; ingress adapter
            // chain lands in M4).
            //
            // Recovery re-asserts the invariant on every boot tick.
            // Drift = DB corruption / hand-edit / migration artifact —
            // never a business-level reject.  Fail-closed hold:
            // return `Drift` (no state mutation, no sign/send); caller
            // emits CRITICAL audit.
            // RS-3 A1Z (D5): the source-aware RELAXATION (the doc payload may
            // differ from the inbox WIRE payload) is correct ONLY for Z-CLASS
            // docs, whose canonical body is an AGGREGATE of the shift ledger
            // and legitimately differs from the wire intent. For ANY non-Z doc
            // the canonical payload MUST equal the inbox payload (no
            // aggregation), so the full inbox-equality compare is retained —
            // else a consistently-corrupted non-Z payload (payload_json AND its
            // hash both rewritten) would pass and be signed (review HIGH).
            let is_z_class = matches!(doc_type_copy.as_str(), "Z_REPORT" | "SHIFT_CLOSE");
            let (drift, payload_json_mismatch) = match fd_source_sha {
                // Z-class (024+): source must match the inbox wire hash AND BOTH
                // payloads' self-integrity must hold — the doc's (canonical hash
                // == sha256(its payload_json), catches a tampered aggregated
                // body) AND the inbox WIRE payload's (sha256(inbox.payload_json)
                // == inbox hash; the inbox bytes are the crash-recovery anchor
                // `source` is tied to, and the dropped payload_json-vs-inbox
                // compare no longer guards them — wide-audit MEDIUM). The
                // payload_json-vs-inbox EQUALITY is dropped (Z divergence is
                // legitimate); the two self-integrity checks replace it.
                Some(src) if is_z_class => {
                    // Integrity is meaningful because each hash was computed over
                    // the EXACT bytes now persisted (build_z_canonical / ingest
                    // store the literal hashed bytes, not a re-serialized struct).
                    let recomputed: [u8; 32] = Sha256::digest(payload_json.as_bytes()).into();
                    let inbox_recomputed: [u8; 32] =
                        Sha256::digest(inbox_row.payload_json.as_bytes()).into();
                    let d = fd_fiscal_number != inbox_row.fiscal_number
                        || src != inbox_row.payload_sha256_canonical
                        || doc_type_copy.as_str() != inbox_row.operation_type
                        || recomputed != payload_sha
                        || inbox_recomputed != inbox_row.payload_sha256_canonical;
                    (d, false)
                }
                // Non-Z (any) OR legacy/pre-024: the ORIGINAL compare — the
                // doc's canonical hash + payload_json MUST equal the inbox. For
                // a post-024 non-Z doc source == canonical == inbox, so the
                // inbox-hash equality already catches drift; no separate source
                // compare needed.
                _ => {
                    let pjm = payload_json != inbox_row.payload_json;
                    let d = fd_fiscal_number != inbox_row.fiscal_number
                        || payload_sha != inbox_row.payload_sha256_canonical
                        || doc_type_copy.as_str() != inbox_row.operation_type
                        || pjm;
                    (d, pjm)
                }
            };
            if drift {
                return Ok::<SnapshotOutcome, anyhow::Error>(SnapshotOutcome::Drift {
                    fd_fiscal_number,
                    inbox_fiscal_number: inbox_row.fiscal_number.clone(),
                    fd_payload_sha_hex: hex_lower(&payload_sha),
                    inbox_payload_sha_hex: hex_lower(&inbox_row.payload_sha256_canonical),
                    fd_doc_type: doc_type_copy.as_str().to_string(),
                    inbox_operation_type: inbox_row.operation_type.clone(),
                    payload_json_mismatch,
                });
            }

            // (1c) Read node_state via the tx-bound repo helper.
            let ns = node_state::get_tx(tx, &fn_id_for_read)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "node_state missing for fn {fn_id_for_read} during PREPARED recovery"
                    )
                })?;

            // (1d) Resolve active_shift only when node_state advertises
            // an open shift.  Recovery deliberately uses a NARROWER
            // filter than stage_acquire step 5 (which post-W14a-2b
            // §3.6a widens to `Opened | OpenedLocalPendingDrain`):
            // boot recovery just passes None through and lets stage_sign
            // drive on the persisted doc — it does NOT escalate
            // ShiftInvariantViolation (the live worker does that on
            // first ingress).  Pre-W14a-2b mirror parity dropped on
            // purpose; offline-context boot uses the same `None`
            // fallback for both Opened and OpenedLocalPendingDrain.
            let active_shift = match (ns.shift_state, &ns.current_shift_id) {
                (ShiftState::Opened, Some(sid)) => shifts::get_tx(tx, *sid).await?,
                _ => None,
            };

            let command = CanonicalFiscalCommand {
                doc_type: doc_type_copy,
                business_ts,
                total_sum_kop,
                payload_json,
                payload_sha256_canonical: payload_sha,
                // RS-3 A1Z (D5): reconstruct the SOURCE hash from the doc's
                // persisted source_sha256 (the wire hash — differs from the
                // canonical hash for a Z doc). Pre-024 legacy docs have none;
                // there source == canonical (they are non-aggregated).
                source_sha256: fd_source_sha.unwrap_or(payload_sha),
                // W14a-2b Commit 2 (updated post-021): signer attribution
                // IS now persisted on the ingress_inbox row (migration 021),
                // but this is the PREPARED-doc REPLAY path — a
                // `fiscal_documents` row already exists and is the
                // AUTHORITATIVE signer surface: it carries the persisted
                // `signed_by_cashier_id` and `signer_guard` reads it from
                // `SendInputs` (Commits 3 + 5).  This boot snapshot command
                // is for resume-detect / canonical-hash verification only, so
                // it intentionally stays `None` here.  (The RS-3
                // stale-PROCESSING reaper — a row WITHOUT a doc yet — is the
                // path that rebuilds identity FROM the inbox; see seam.rs.)
                signed_by_cashier_id: None,
                // W4-Z0 piece 9: `driver_id` is likewise persisted on the
                // inbox now (021) but unused on this PREPARED-replay path
                // (system context; the doc is authoritative).
                driver_id: None,
            };

            Ok::<SnapshotOutcome, anyhow::Error>(SnapshotOutcome::Ok(Box::new((
                command,
                inbox_row,
                ns,
                active_shift,
            ))))
        })
    })
    .await;

    let (command, inbox, node_state, active_shift) = match inputs_result {
        Ok(SnapshotOutcome::Ok(boxed)) => *boxed,
        Ok(SnapshotOutcome::Drift {
            fd_fiscal_number,
            inbox_fiscal_number,
            fd_payload_sha_hex,
            inbox_payload_sha_hex,
            fd_doc_type,
            inbox_operation_type,
            payload_json_mismatch,
        }) => {
            // M3a hardening pass 1 — Patch 3 + pass 2 Finding 4.
            // Drift between fiscal_documents and ingress_inbox
            // detected; emit CRITICAL audit + counter += 1, doc
            // stays in PREPARED, no sign/send invoked.  Operator
            // manual intervention required (drift is corruption /
            // migration artifact; recovery cannot decide direction
            // safely).
            let payload = serde_json::json!({
                "document_id": hex_lower(doc_id.as_bytes()),
                "branch": "c-prepared-replay-drift",
                "fd_fiscal_number": fd_fiscal_number,
                "inbox_fiscal_number": inbox_fiscal_number,
                "fd_payload_sha256_canonical_hex": fd_payload_sha_hex,
                "inbox_payload_sha256_canonical_hex": inbox_payload_sha_hex,
                "fd_doc_type": fd_doc_type,
                "inbox_operation_type": inbox_operation_type,
                "payload_json_mismatch": payload_json_mismatch,
                "rationale":
                    "fiscal_documents ↔ ingress_inbox drift (mismatch on fiscal_number / payload_sha256_canonical / doc_type vs operation_type / payload_json byte-equality); recovery holds doc in PREPARED — operator triage required",
            });
            audit_log::append(
                pool,
                "fiscal_document",
                &hex_lower(doc_id.as_bytes()),
                "BOOT_PREPARED_REPLAY_DRIFT",
                crate::db::models::enums::Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            histogram.prepared_replay_drift_deferred += 1;
            return Ok(());
        }
        Err(e) => {
            // Snapshot read failed — emit dispatch_error and bail
            // without further state mutation; doc stays in PREPARED.
            emit_dispatch_error(pool, doc_id, "c-prepared-inputs", &e, histogram).await?;
            return Ok(());
        }
    };

    // W4-Z2a piece 13 (self-review IMP-1 close) — reload persisted
    // snapshot via doc FK BEFORE re-entry.  Locked rule #9: boot
    // recovery uses the snapshot the doc was originally pinned with,
    // NEVER current config.  Required to drive 3-NO-TX `<TX>` emit
    // for taxable items; without it, derive_check_tax_summaries fails
    // with TaxMappingNotWired and the doc loops PREPARED forever.
    //
    // None branch covers pre-W4-Z2a docs (FK NULL — migration window
    // back-compat); these docs by construction don't carry tax_group_1
    // items, so empty map = unchanged behaviour.
    let (tax_resolution_snapshot, tax_resolution_snapshot_id) = match doc.signing_config_snapshot_id
    {
        Some(id) => match signing_config_snapshots::get_by_id(pool, id).await {
            Ok(s) => (Some(s), Some(id)),
            Err(e) => {
                // Snapshot ledger drift / corruption / orphan FK —
                // catastrophic.  Surface via emit_dispatch_error
                // (same forensic class as the pre-existing recovery
                // errors above) and bail; doc stays in PREPARED for
                // operator inspection.  Audit log carries the typed
                // SigningConfigSnapshotsRepoError chain.
                emit_dispatch_error(
                    pool,
                    doc_id,
                    "c-prepared-snapshot-reload",
                    &anyhow::Error::new(e),
                    histogram,
                )
                .await?;
                return Ok(());
            }
        },
        None => (None, None),
    };

    let worker_ctx = WorkerContext {
        inbox,
        command,
        node_state,
        active_shift,
        document: doc.clone(),
        tax_resolution_snapshot,
        tax_resolution_snapshot_id,
    };

    // (2) stage_sign::run drives PREPARED → SIGNED via its own
    // envelopes (pin-then-persist).  Crypto invoked between the two
    // envelopes per W6 Pattern A; W3 scanner accepts.  On Err the
    // doc stays in PREPARED — next boot tick re-dispatches here.
    if let Err(sign_err) = stage_sign::run(pool, deps.signing_ctx, worker_ctx).await {
        emit_dispatch_error(
            pool,
            doc_id,
            "c-prepared-sign",
            &anyhow::Error::new(sign_err),
            histogram,
        )
        .await?;
        return Ok(());
    }

    // (3) M3b W7b post-sign dispatcher: route based on current
    // node mode.  Online → stage_send::run (unchanged M3a happy
    // path).  Offline / GoingOffline → stage_offline_ack::run;
    // pipeline TERMINATES here for this doc — no stage_send call.
    // 4 non-routable modes (Blocked / StopMode / CryptoDegraded /
    // GoingOnline) → typed dispatcher refusal + audit; doc stays
    // in SIGNED.  See `services::write_path::dispatch`.
    use crate::services::write_path::dispatch::{self, PostSignRoute};
    use crate::services::write_path::stage_offline_ack::{OfflineAckOutcome, RefusalReason};
    match dispatch::dispatch_post_sign(pool, doc_id, &doc.fiscal_number).await {
        Ok(PostSignRoute::Online { .. }) => {
            // Existing M3a online ladder.  stage_send::run drives
            // SIGNED → SENT (or routed target) via Pattern B.
            match stage_send::run(pool, deps.dps, doc_id, Some(deps.signing_ctx)).await {
                // M1-01 fix: exhaustive classification (no `Ok(_)`).  This also
                // corrects a latent lump — the prepared site previously folded
                // SignerRefused into prepared_dispatched (a pre-wire refusal
                // counted as an answered exchange); it now routes to the
                // signer_refused_* buckets like the SIGNED/ER sites.
                Ok(outcome) => match classify_send_dispatch(&outcome) {
                    SendDispatchClass::Dispatched => histogram.prepared_dispatched += 1,
                    SendDispatchClass::StateConflict => histogram.dispatch_state_conflict += 1,
                    SendDispatchClass::DocumentMissing => histogram.dispatch_document_missing += 1,
                    SendDispatchClass::SignerRefusedMismatch => {
                        histogram.signer_refused_mismatch += 1
                    }
                    SendDispatchClass::SignerRefusedStructural => {
                        histogram.signer_refused_structural_bug += 1
                    }
                },
                Err(send_err) => {
                    emit_dispatch_error(
                        pool,
                        doc_id,
                        "c-prepared-send",
                        &anyhow::Error::new(send_err),
                        histogram,
                    )
                    .await?;
                }
            }
        }
        Ok(PostSignRoute::Offline { outcome, .. }) => {
            // Pipeline terminates here — no stage_send / stage_finalize.
            match outcome {
                OfflineAckOutcome::Applied { .. } => {
                    histogram.offline_local_ack_emitted += 1;
                }
                OfflineAckOutcome::Refused(reason) => {
                    // stage_offline_ack already emitted the
                    // OFFLINE_ACK_REFUSED (WARN) audit; histogram bumps
                    // the same bucket as dispatcher-level refusal
                    // (both represent "doc not advanced").
                    histogram.write_path_dispatch_refused += 1;
                    // P1 (boot twin of #192): a TERMINAL CodePoolExhausted
                    // refusal must Abort the doc the chain just signed
                    // (PREPARED→SIGNED, so from == SIGNED), else a later
                    // online resurrection would wrongly ISSUE a check that was
                    // refused at offline-ack time (ledger-only pin + Frozen
                    // Invariant #8).  Other RefusalReasons (ShiftNotOpened /
                    // NoActiveSession / …) are precondition-not-yet-met /
                    // transient → left deferred (still SIGNED, audited above).
                    if matches!(reason, RefusalReason::CodePoolExhausted) {
                        if let Err(e) = abort_signed_on_offline_code_exhaustion(pool, doc_id).await
                        {
                            emit_dispatch_error(
                                pool,
                                doc_id,
                                "c-prepared-offline-abort",
                                &e,
                                histogram,
                            )
                            .await?;
                        }
                    }
                }
            }
        }
        Ok(PostSignRoute::Refused(_)) => {
            // Dispatcher-level refusal.  This arm is intentionally NOT given
            // the P1 abort: on boot the node-wide modes that produce it are
            // short-circuited BEFORE the per-doc loop — Blocked / StopMode /
            // CryptoDegraded at branch_f, GoingOnline at branch_d.  The only
            // cause that can surface here mid-pass is NodeBlocked (a sibling
            // online doc tripping stage_send's W10.3 set_mode_blocked flip),
            // which is operator-recoverable → defer (aborting would lose a
            // legitimate in-flight doc).  WRITE_PATH_DISPATCH_REFUSED audit
            // already emitted by dispatch_post_sign.
            histogram.write_path_dispatch_refused += 1;
        }
        Err(e) => {
            emit_dispatch_error(pool, doc_id, "c-prepared-dispatch", &e, histogram).await?;
        }
    }
    Ok(())
}

/// Per-DocState dispatch inside branch (c)/(e1) iteration.  Ctx-free
/// states get fully driven; ctx-needy states emit a
/// `BOOT_DISPATCH_DEFERRED` WARN audit (W11+ wires the rest).
///
/// **Shifts.state side-effects** of W6/W7/W8 transitions are NOT
/// re-applied here — they fire inside the stage workers' own
/// envelopes when those workers run (live or in a future ctx-wired
/// boot dispatch).  W9.3's ctx-free dispatches (SENDING / KVT1 /
/// ENCRYPTED / KVT2 via stage_finalize) preserve invariant I8.
///
/// **W9.4 M3 fix — per-doc failure containment.**  Each helper call
/// is wrapped in `match`; helper-level Err is caught, audited as
/// `BOOT_DISPATCH_ERROR` WARN, and counted in
/// `histogram.dispatch_errors`.  Only infrastructure-level errors
/// (audit insert itself failing) propagate — those are unrecoverable
/// per-FN failures.  Net: one stuck doc cannot abort sibling
/// reconciliation in branch (c)/(e1).
async fn dispatch_pending_doc(
    pool: &SqlitePool,
    doc: &crate::db::repositories::fiscal_documents::DocumentRow,
    deps: Option<&super::RuntimeView<'_>>,
    histogram: &mut DispatchHistogram,
) -> anyhow::Result<()> {
    use crate::db::models::enums::DocState;
    // PR-1a plumbing — `deps` is threaded through the dispatch tree so
    // PR-2 can wire ctx-needy branches (PREPARED / SIGNED / SENT /
    // ERROR_RETRYABLE) without re-touching the function signature.
    // PR-1a's SENDING / KVT1 / ENCRYPTED / KVT2 branches do NOT
    // consult `deps`; per ADR-M3-A10 + W0-3 §6.3 / §6.5 / §6.6, those
    // recovery paths are structurally ctx-free.  The DEFERRED branch
    // surfaces `deps_available` in the audit payload so operators can
    // see at which boot tick the runtime composition arrived.
    let deps_available = deps.is_some();
    let doc_id = doc.document_id;
    match doc.state {
        DocState::Sending => match resume_sending_to_error_retryable(pool, doc_id).await {
            Ok(_) => histogram.sending_resumed += 1,
            Err(e) => emit_dispatch_error(pool, doc_id, "c-sending", &e, histogram).await?,
        },
        DocState::Kvt1 => match passive_hold_kvt1(pool, doc_id).await {
            Ok(_) => histogram.kvt1_held += 1,
            Err(e) => emit_dispatch_error(pool, doc_id, "c-kvt1", &e, histogram).await?,
        },
        DocState::Encrypted => {
            // 1-tick deferral per freeze §4.3 MED 6 fix.
            // M3b W1 — service-layer helper: whitelist gate via
            // repository `transition_state` + audit only on Applied.
            // Pre-W1 the audit fired unconditionally even on CAS
            // no-op (e.g. parallel writer raced); W1 tightens this
            // per operator review criterion ("RowsAffected = 0 path
            // должен не создавать audit row").  Under ADR-M3-A10
            // single-writer-per-FN the race cannot occur in
            // practice, so this is a strict invariant tightening, not
            // a behavioural change in production.
            let result = with_immediate(pool, move |tx| {
                Box::pin(async move {
                    transition_with_audit(
                        tx,
                        doc_id,
                        DocState::Encrypted,
                        DocState::ErrorRetryable,
                        "BOOT_ENCRYPTED_REROUTED",
                        Severity::Warning,
                        || {
                            serde_json::json!({
                                "document_id": hex_lower(doc_id.as_bytes()),
                                "branch": "c-encrypted",
                                "rationale":
                                    "M3a is Pattern B + ONLINE; ENCRYPTED is Checkbox-only contour",
                            })
                        },
                    )
                    .await?;
                    Ok::<(), anyhow::Error>(())
                })
            })
            .await;
            match result {
                Ok(_) => histogram.encrypted_rerouted += 1,
                Err(e) => emit_dispatch_error(pool, doc_id, "c-encrypted", &e, histogram).await?,
            }
        }
        DocState::Kvt2 => {
            // W8 stage_finalize::run — pool + doc_id only, no ctx.
            // Per HIGH 1 fix: distinguish kvt2_finalized (success)
            // from kvt2_failed (stuck-Kvt2 surfaced via
            // BOOT_KVT2_DISPATCH_FAILED audit).
            match crate::services::write_path::stage_finalize::run(pool, doc_id).await {
                Ok(_) => histogram.kvt2_finalized += 1,
                // **AUD-L2-1b**: a typed ChainSeedMismatch (chain-integrity breach)
                // gets a manual-reconciliation operator surface, instead of the
                // generic Warning-only BOOT_KVT2_DISPATCH_FAILED.  ChainSeedMismatch
                // is produced ONLY for online-origin docs (stage_finalize's seed
                // guard is gated `offline_fiscal_no.is_none()`), so reaching it here
                // implies an online-origin Kvt2.  escalate_fn_to_manual_recon owns
                // the shift / no-shift split internally — incl. a STALE
                // current_shift_id dangling on a Closed/Created/Error shift (a
                // non-whitelisted RMR source).  It NEVER attempts a Forbidden CAS,
                // so it cannot abort the boot doc-loop (W9.4 per-doc isolation).
                // `e` is used by the guard; the body delegates fully to the helper.
                Err(e)
                    if matches!(
                        &e,
                        crate::services::write_path::stage_finalize::StageFinalizeError::ChainSeedMismatch { .. }
                    ) =>
                {
                    let ns = crate::db::repositories::node_state::get(pool, &doc.fiscal_number)
                        .await?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "boot-KVT2 ChainSeedMismatch escalation: node_state row \
                                 missing for {}",
                                doc.fiscal_number
                            )
                        })?;
                    // sweep SW-3: both EscalationOutcome arms proceed here —
                    // Escalated emitted the ESCALATE_MANUAL audit; NoEscalatableShift
                    // (a stray Kvt2 on a closed / non-active shift) emitted the
                    // NO_SHIFT audit.  Either way the doc stays Kvt2 + boot continues.
                    let _ = crate::services::offline_sync::backlog_drain::escalate_fn_to_manual_recon(
                        pool,
                        &doc.fiscal_number,
                        &ns,
                        doc_id,
                        "chain_seed_mismatch",
                        0,
                        "BOOT_KVT2_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL",
                        "BOOT_KVT2_CHAIN_SEED_MISMATCH_NO_SHIFT",
                    )
                    .await?;
                    histogram.kvt2_failed += 1;
                }
                Err(e) => {
                    let payload = serde_json::json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "branch": "c-kvt2",
                        "stage_finalize_error": format!("{e}"),
                        "rationale":
                            "Kvt2 → Ack advance failed; doc remains in Kvt2 \
                             pending operator inspection / next-boot retry",
                    });
                    audit_log::append(
                        pool,
                        "fiscal_document",
                        &hex_lower(doc_id.as_bytes()),
                        "BOOT_KVT2_DISPATCH_FAILED",
                        crate::db::models::enums::Severity::Warning,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    histogram.kvt2_failed += 1;
                }
            }
        }
        // Ctx-needy states: per-state dispatch.  W11 PR-2 wires
        // SIGNED + ERROR_RETRYABLE through `stage_send::run`; SENT
        // + PREPARED are wired in the same PR's subsequent commits.
        //
        // None-path (`reconcile_pending` legacy entry) preserves the
        // W9 BOOT_DISPATCH_DEFERRED behaviour for ALL four states —
        // doc stays in source state, deps_available=false in audit.
        DocState::Signed => match deps {
            // M3b W7b: a doc resumed in SIGNED at boot may have
            // been crashed-recovered with a node mode that has
            // since flipped to Offline / GoingOffline.  Route
            // through the post-sign dispatcher so the offline
            // branch is reachable here too (criterion 1: wiring
            // happens after any path that produces a SIGNED doc).
            Some(d) => {
                use crate::services::write_path::dispatch::{
                    self, DispatcherRefusalReason, PostSignRoute,
                };
                use crate::services::write_path::stage_offline_ack::{OfflineAckOutcome, RefusalReason};
                match dispatch::dispatch_post_sign(pool, doc_id, &doc.fiscal_number).await {
                    Ok(PostSignRoute::Online { .. }) => {
                        match stage_send::run(pool, d.dps, doc_id, Some(d.signing_ctx)).await {
                            // W14a-2b Commit 5 NIT-C5-2 + NIT-C5-5:
                            // split SignerRefused off the generic
                            // signed_dispatched counter; Mismatch =
                            // operator-actionable bucket; structural
                            // bug bucket otherwise.
                            // M1-01 fix: exhaustive classification (no `Ok(_)`)
                            // so zero-wire StateConflict/DocumentMissing don't
                            // count as an answered exchange (tip-guard suppress).
                            Ok(outcome) => match classify_send_dispatch(&outcome) {
                                SendDispatchClass::Dispatched => histogram.signed_dispatched += 1,
                                SendDispatchClass::StateConflict => {
                                    histogram.dispatch_state_conflict += 1
                                }
                                SendDispatchClass::DocumentMissing => {
                                    histogram.dispatch_document_missing += 1
                                }
                                SendDispatchClass::SignerRefusedMismatch => {
                                    histogram.signer_refused_mismatch += 1
                                }
                                SendDispatchClass::SignerRefusedStructural => {
                                    histogram.signer_refused_structural_bug += 1
                                }
                            },
                            Err(e) => {
                                emit_dispatch_error(
                                    pool,
                                    doc_id,
                                    "c-signed",
                                    &anyhow::Error::new(e),
                                    histogram,
                                )
                                .await?
                            }
                        }
                    }
                    Ok(PostSignRoute::Offline { outcome, .. }) => match outcome {
                        OfflineAckOutcome::Applied { .. } => {
                            histogram.offline_local_ack_emitted += 1;
                        }
                        OfflineAckOutcome::Refused(reason) => {
                            // stage_offline_ack already emitted the
                            // OFFLINE_ACK_REFUSED (WARN) audit.
                            histogram.write_path_dispatch_refused += 1;
                            // P1 (boot twin of #192): a TERMINAL
                            // CodePoolExhausted refusal must Abort the dangling
                            // SIGNED doc, else a later online resurrection
                            // would wrongly ISSUE a check refused at offline-ack
                            // time (ledger-only pin + Frozen Invariant #8).
                            // Other RefusalReasons (ShiftNotOpened /
                            // NoActiveSession / …) are precondition-not-yet-met
                            // / transient → left deferred (still SIGNED, audited
                            // above).
                            if matches!(reason, RefusalReason::CodePoolExhausted) {
                                if let Err(e) =
                                    abort_signed_on_offline_code_exhaustion(pool, doc_id).await
                                {
                                    emit_dispatch_error(
                                        pool,
                                        doc_id,
                                        "c-signed-offline-abort",
                                        &e,
                                        histogram,
                                    )
                                    .await?;
                                }
                            }
                        }
                    },
                    Ok(PostSignRoute::Refused(reason)) => {
                        // Dispatcher-level refusal.  On boot the node-wide modes that
                        // produce it are short-circuited BEFORE the per-doc loop
                        // (Blocked / StopMode / CryptoDegraded at branch_f, GoingOnline
                        // at branch_d), so here it comes from an EARLIER doc of this
                        // pass flipping the mode:
                        //  - NodeStopMode (the SENT probe's NotFound, a held send) →
                        //    abort: the doc was never sent and could never be sent
                        //    once the register trades on (see
                        //    `abort_signed_on_mid_pass_stop`);
                        //  - NodeBlocked (stage_send's W10.3 set_mode_blocked flip) →
                        //    operator-recoverable, defer.
                        // WRITE_PATH_DISPATCH_REFUSED audit already emitted by
                        // dispatch_post_sign.
                        histogram.write_path_dispatch_refused += 1;
                        if matches!(reason, DispatcherRefusalReason::NodeStopMode) {
                            if let Err(e) = abort_signed_on_mid_pass_stop(pool, doc_id).await {
                                emit_dispatch_error(
                                    pool,
                                    doc_id,
                                    "c-signed-stop-abort",
                                    &e,
                                    histogram,
                                )
                                .await?;
                            }
                        }
                    }
                    Err(e) => {
                        emit_dispatch_error(pool, doc_id, "c-signed-dispatch", &e, histogram)
                            .await?;
                    }
                }
            }
            None => {
                emit_ctx_needy_deferred(pool, doc_id, doc.state, deps_available).await?;
                histogram.signed_deferred += 1;
            }
        },
        DocState::ErrorRetryable => match deps {
            Some(d) => dispatch_error_retryable_by_class(pool, d, doc, histogram).await?,
            None => {
                emit_ctx_needy_deferred(pool, doc_id, doc.state, deps_available).await?;
                histogram.error_retryable_deferred += 1;
            }
        },
        DocState::Sent => match deps {
            Some(d) => dispatch_sent_via_probe(pool, d, doc, histogram).await?,
            None => {
                emit_ctx_needy_deferred(pool, doc_id, doc.state, deps_available).await?;
                histogram.sent_deferred += 1;
            }
        },
        DocState::Prepared => match deps {
            Some(d) => dispatch_prepared_via_chain(pool, d, doc, histogram).await?,
            None => {
                emit_ctx_needy_deferred(pool, doc_id, doc.state, deps_available).await?;
                histogram.prepared_deferred += 1;
            }
        },
        // Terminal states should NEVER appear in `list_pending_for_fn`
        // per its WHERE clause (excludes ACK/REJECTED/CANCELLED/
        // OFFLINE_LOCAL_ACK/REQUIRES_MANUAL_RECONCILIATION).  If we
        // observe one here, the SELECT contract is broken — surface
        // as anyhow error rather than silently dispatching.
        //
        // **W9.4 cycle-2 LOW-4 clarification:** this bail() is
        // INTENTIONALLY NOT wrapped in the M3 try-and-audit shim.
        // "Helper-level errors" that the shim absorbs are
        // recoverable: a single doc's state-validation failure,
        // CAS conflict, or transient SQL error.  Terminal-state
        // SELECT contract violation is INFRASTRUCTURE-level (schema
        // bug OR raw-SQL bypass) — wrapping it in audit + continuing
        // iteration would mask a real corruption signal.  Fail-fast
        // is correct here; the surrounding `BootError::ReconciliationFailed`
        // preserves `fiscal_number` attribution per MED-B fix.
        DocState::Ack
        | DocState::Rejected
        | DocState::Cancelled
        | DocState::OfflineLocalAck
        | DocState::RequiresManualReconciliation
        // Aborted is a non-issued TERMINAL — like the others it must never be
        // returned by list_pending_for_fn (its WHERE excludes terminals).
        | DocState::Aborted => {
            anyhow::bail!(
                "dispatch_pending_doc: terminal DocState {:?} returned by list_pending_for_fn — \
                 contract violation",
                doc.state
            );
        }
    }
    Ok(())
}

/// W9.4 M3 fix — try-and-audit shim: emit `BOOT_DISPATCH_ERROR` WARN
/// and increment the dispatch_errors histogram bucket.  Used inside
/// `dispatch_pending_doc` when a helper returns Err that's NOT a
/// fatal infrastructure failure (audit insert failure propagates
/// via `?`).
///
/// Operator-facing impact: one stuck doc surfaces as a single audit
/// row + histogram count; sibling pending docs continue dispatch.
async fn emit_dispatch_error(
    pool: &SqlitePool,
    doc_id: DocumentId,
    branch_tag: &str,
    error: &anyhow::Error,
    histogram: &mut DispatchHistogram,
) -> anyhow::Result<()> {
    let payload = serde_json::json!({
        "document_id": hex_lower(doc_id.as_bytes()),
        "branch": branch_tag,
        "dispatch_error": format!("{error}"),
        "rationale":
            "per-doc helper failure absorbed by try-and-audit shim; doc stays in source state",
    });
    audit_log::append(
        pool,
        "fiscal_document",
        &hex_lower(doc_id.as_bytes()),
        "BOOT_DISPATCH_ERROR",
        crate::db::models::enums::Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    histogram.dispatch_errors += 1;
    Ok(())
}

/// Emit a `BOOT_DISPATCH_DEFERRED` audit for a ctx-needy state whose
/// dispatch arm is not (yet) wired.  Centralises the W9 deferral
/// audit shape that PR-1a + PR-2 share across multiple match arms.
///
/// `deps_available = true` indicates the caller invoked
/// `App::reconcile_pending_with` (runtime composition is in place),
/// but the dispatch arm itself is still pending wire-up.
/// `deps_available = false` mirrors the pre-W11 legacy
/// `App::reconcile_pending` ctx-free entry.
async fn emit_ctx_needy_deferred(
    pool: &SqlitePool,
    doc_id: DocumentId,
    state: crate::db::models::enums::DocState,
    deps_available: bool,
) -> anyhow::Result<()> {
    let payload = serde_json::json!({
        "document_id": hex_lower(doc_id.as_bytes()),
        "observed_state": state.as_str(),
        "deps_available": deps_available,
        "rationale": if deps_available {
            "ctx-needy dispatch arm pending wire-up (W11 PR-2 subsequent commits); doc stays in source state"
        } else {
            "ctx-needy dispatch deferred to runtime composition (W11+); doc stays in source state"
        },
    });
    audit_log::append(
        pool,
        "fiscal_document",
        &hex_lower(doc_id.as_bytes()),
        "BOOT_DISPATCH_DEFERRED",
        crate::db::models::enums::Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! W9.4 cycle-2 MED-A fix: prove `emit_dispatch_error`'s contract
    //! in isolation.  The M3 try-and-audit shim is the most
    //! consequential piece of W9.4 — it changes failure mode from
    //! "one stuck doc aborts the whole FN" to "stuck doc surfaces as
    //! audit + counter".  Without this test the contract is
    //! regression-prone.
    //!
    //! **Why lib-unit not integration:** the M3 shim fires only on a
    //! helper returning Err.  Under SWFN + single-thread tokio, no
    //! parallel mutation can inject helper failure between
    //! `list_pending_for_fn` read and `dispatch_pending_doc` call.
    //! Injecting failure via deliberate seed corruption requires
    //! bypassing the schema CHECK / FK constraints we rely on.  The
    //! cleanest test seam is `emit_dispatch_error` directly — the
    //! function IS the M3 contract.

    use super::*;
    use crate::db::models::ids::DocumentId;
    use sqlx::SqlitePool;

    /// PR-B (architect trigger-scope ruling, 2026-06-11) — pin the per-bucket
    /// classification of [`DispatchHistogram::answered_wire_contact`], the gate
    /// the boot stale-tip guard is conditioned on.  Answered sends/probes count
    /// as wire contact (guard skipped); passive holds, local finalize, offline
    /// acks, and unanswered (Transport/Decode) probes do NOT (guard runs).
    #[test]
    fn answered_wire_contact_classifies_buckets() {
        // Answered sends → wire contact (guard skipped).
        assert!(DispatchHistogram {
            signed_dispatched: 1,
            ..Default::default()
        }
        .answered_wire_contact());
        assert!(DispatchHistogram {
            prepared_dispatched: 1,
            ..Default::default()
        }
        .answered_wire_contact());
        assert!(DispatchHistogram {
            error_retryable_dispatched: 1,
            ..Default::default()
        }
        .answered_wire_contact());
        // Answered probes (Match / Mismatch / NotFound) → wire contact.
        assert!(DispatchHistogram {
            sent_match_to_kvt1: 1,
            ..Default::default()
        }
        .answered_wire_contact());
        assert!(DispatchHistogram {
            sent_mismatch_to_manual: 1,
            ..Default::default()
        }
        .answered_wire_contact());
        assert!(DispatchHistogram {
            sent_not_found_to_manual: 1,
            ..Default::default()
        }
        .answered_wire_contact());

        // NOT an answered exchange → guard must still run.
        assert!(!DispatchHistogram::default().answered_wire_contact());
        assert!(
            !DispatchHistogram {
                kvt1_held: 1,
                ..Default::default()
            }
            .answered_wire_contact(),
            "passive KVT1 hold has no wire — restored in-flight (ruling 3) must run the guard"
        );
        assert!(
            !DispatchHistogram {
                kvt2_finalized: 1,
                ..Default::default()
            }
            .answered_wire_contact(),
            "local Kvt2 finalize does no DPS query"
        );
        assert!(
            !DispatchHistogram {
                sent_probe_failure_deferred: 1,
                ..Default::default()
            }
            .answered_wire_contact(),
            "Transport/Decode probe is NOT an answered exchange (ruling: guard runs)"
        );
        assert!(!DispatchHistogram {
            offline_local_ack_emitted: 1,
            ..Default::default()
        }
        .answered_wire_contact());
        // M1-01 fix (batch item 1): StateConflict / DocumentMissing are zero-wire
        // stage_send outcomes ("Stage 4 did NOT call send_chk") — they MUST NOT
        // count as an answered exchange, else the boot tip-guard is skipped for
        // an FN that never touched the wire (stale-tip missed).
        assert!(
            !DispatchHistogram {
                dispatch_state_conflict: 1,
                ..Default::default()
            }
            .answered_wire_contact(),
            "StateConflict is zero-wire — guard must still run (M1-01)"
        );
        assert!(
            !DispatchHistogram {
                dispatch_document_missing: 1,
                ..Default::default()
            }
            .answered_wire_contact(),
            "DocumentMissing is zero-wire — guard must still run (M1-01)"
        );

        // BranchOutcome delegation.
        assert!(
            !BranchOutcome::IdempotentNoop.answered_wire_contact(),
            "branch (b) all-ACK restore: no wire → guard runs"
        );
        assert!(!BranchOutcome::Bootstrapped.answered_wire_contact());
        assert!(BranchOutcome::Reconciled {
            histogram: DispatchHistogram {
                signed_dispatched: 1,
                ..Default::default()
            },
            sub_branch: SubBranch::C,
        }
        .answered_wire_contact());
        assert!(
            !BranchOutcome::Reconciled {
                histogram: DispatchHistogram {
                    kvt1_held: 1,
                    ..Default::default()
                },
                sub_branch: SubBranch::C,
            }
            .answered_wire_contact(),
            "passive KVT1 hold in branch c → guard runs (restored in-flight)"
        );
    }

    /// M1-01 fix (architect ruling batch item 1, 2026-06-11) — pin the FULL
    /// `StageSendOutcome → SendDispatchClass` mapping so a future variant cannot
    /// be silently absorbed into an answered-wire bucket again (the M1-01 /
    /// B1-Mismatch bug class).  `classify_send_dispatch` is `match`-exhaustive,
    /// so a new `StageSendOutcome` variant is a compile error there — this test
    /// pins the *semantic* mapping on top of that compile-time guarantee.
    #[test]
    fn classify_send_dispatch_maps_every_variant() {
        use crate::db::models::enums::DocType;
        use crate::db::models::ids::{CashierId, DocumentId, ShiftId};
        use crate::services::write_path::error_routing::route_dps_error;
        use crate::services::write_path::signer_guard::SignerCashierMismatch as Scm;
        use crate::services::write_path::stage_send::StageSendOutcome as O;
        use crate::transports::dps::error::DpsError;

        // Wire exchanges (ack OR DpsError-routed) → answered-wire bucket.
        assert_eq!(
            classify_send_dispatch(&O::Sent {
                server_fiscal_no: "x".into(),
                attempt_no: 1
            }),
            SendDispatchClass::Dispatched
        );
        let routed = O::Routed {
            decision: route_dps_error(&DpsError::Transport("t".into()), DocType::Sell, true),
            attempt_no: 1,
            wire_status_code: None,
            wire_error_message: None,
        };
        assert_eq!(
            classify_send_dispatch(&routed),
            SendDispatchClass::Dispatched
        );

        // Zero-wire outcomes → non-answered buckets (the M1-01 fix).
        assert_eq!(
            classify_send_dispatch(&O::StateConflict {
                observed: DocState::Sent
            }),
            SendDispatchClass::StateConflict
        );
        assert_eq!(
            classify_send_dispatch(&O::DocumentMissing),
            SendDispatchClass::DocumentMissing
        );

        // Pre-wire signer refusals → operator-actionable vs structural buckets.
        let mismatch = Scm::Mismatch {
            shift_id: ShiftId::new(),
            document_id: DocumentId::from_bytes([0x11; 16]),
            expected_cashier_id: CashierId::new("a").unwrap(),
            attempted_signer_id: CashierId::new("b").unwrap(),
            doc_type: DocType::Sell,
        };
        assert_eq!(
            classify_send_dispatch(&O::SignerRefused(mismatch)),
            SendDispatchClass::SignerRefusedMismatch
        );
        assert_eq!(
            classify_send_dispatch(&O::SignerRefused(Scm::SignerIdMissing {
                document_id: DocumentId::from_bytes([0x22; 16])
            })),
            SendDispatchClass::SignerRefusedStructural
        );
    }

    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .expect("open_pool");
        (dir, pool)
    }

    async fn seed_min_doc(pool: &SqlitePool, doc_byte: u8) -> DocumentId {
        sqlx::query(
            "INSERT OR IGNORE INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES ('1234567890', '12345678', 'test')",
        )
        .execute(pool)
        .await
        .unwrap();
        let bytes = vec![doc_byte; 16];
        let req = vec![doc_byte ^ 0xFF; 16];
        let sha = vec![0u8; 32];
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical) \
             VALUES (?, ?, '1234567890', ?, 'SELL', 'SIGNED', 'b1', 't1', 'ONLINE', \
                '2026-01-01T00:00:00Z', '{}', ?)",
        )
        .bind(&bytes)
        .bind(&req)
        .bind(doc_byte as i64)
        .bind(&sha)
        .execute(pool)
        .await
        .unwrap();
        DocumentId::from_bytes(<[u8; 16]>::try_from(bytes.as_slice()).unwrap())
    }

    /// Seed one OFFLINE-origin fiscal document (bd PRRO_GATE-2nk boot tests). Mod-level so the
    /// NotAcceptedOffline-rewind boot repros share it.
    #[allow(clippy::too_many_arguments)]
    async fn seed_off(
        pool: &SqlitePool,
        fscl: &str,
        b: u8,
        lnd: i64,
        state: &str,
        prev: Option<[u8; 32]>,
        unsigned: [u8; 32],
        session: &[u8; 16],
    ) {
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical, unsigned_xml_sha256, offline_fiscal_no, \
                offline_session_id, previous_hash) \
             VALUES (?, ?, ?, ?, 'SELL', ?, 'b1', 't1', 'OFFLINE', '2026-07-17T12:34:56Z', '{}', \
                ?, ?, ?, ?, ?)",
        )
        .bind(vec![b; 16])
        .bind(vec![b ^ 0xFF; 16])
        .bind(fscl)
        .bind(lnd)
        .bind(state)
        .bind(&[0u8; 32][..])
        .bind(&unsigned[..])
        .bind(lnd)
        .bind(&session[..])
        .bind(prev.map(|h| h.to_vec()))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn emit_dispatch_error_writes_audit_and_increments_counter() {
        let (_dir, pool) = fresh_pool().await;
        let doc = seed_min_doc(&pool, 0xE1).await;
        let mut histogram = DispatchHistogram::default();
        let err = anyhow::anyhow!("synthetic helper failure for test");

        emit_dispatch_error(&pool, doc, "c-test", &err, &mut histogram)
            .await
            .expect("emit_dispatch_error must not fail under healthy DB");

        assert_eq!(histogram.dispatch_errors, 1, "counter incremented");
        assert_eq!(histogram.total_visited(), 1, "total reflects single error");

        // Verify audit row exists with correct shape.
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'BOOT_DISPATCH_ERROR'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "single BOOT_DISPATCH_ERROR audit row");

        let payload: String = sqlx::query_scalar(
            "SELECT event_payload_json FROM audit_log \
             WHERE event_type = 'BOOT_DISPATCH_ERROR'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            payload.contains("\"branch\":\"c-test\""),
            "payload carries branch_tag: {payload}"
        );
        assert!(
            payload.contains("synthetic helper failure for test"),
            "payload carries error message: {payload}"
        );
    }

    #[tokio::test]
    async fn emit_dispatch_error_idempotent_under_repeated_calls() {
        // Each call emits its own audit row + bumps counter.  This
        // mirrors the real M3 shim behaviour: N failed dispatches in
        // one branch (c) iteration produce N audit rows + counter=N.
        let (_dir, pool) = fresh_pool().await;
        let doc = seed_min_doc(&pool, 0xE2).await;
        let mut histogram = DispatchHistogram::default();
        let err1 = anyhow::anyhow!("first failure");
        let err2 = anyhow::anyhow!("second failure");

        emit_dispatch_error(&pool, doc, "c-test1", &err1, &mut histogram)
            .await
            .unwrap();
        emit_dispatch_error(&pool, doc, "c-test2", &err2, &mut histogram)
            .await
            .unwrap();

        assert_eq!(histogram.dispatch_errors, 2);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'BOOT_DISPATCH_ERROR'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 2, "two distinct audit rows");
    }

    /// BLOCKER-1 repro (external audit of the invariant_scan cohort-cancel PR; bd PRRO_GATE-2nk):
    /// the durable `NotAcceptedOffline` seed REWIND is UNDONE by NC-03 boot recovery.
    /// `reconstruct_lost_node_state` projects the MAC seed via `last_issued_unsigned_xml_sha256`,
    /// which counts the RMR held predecessor as issued and picks ITS hash (H1) — resurrecting the
    /// rewound-away value instead of the rewind target (H0 = the held doc's own `previous_hash`).
    /// Runs the REAL completion (`complete_operator_pending`) + the REAL reconstruction; the step-3
    /// asserts guard that the completion produced the oc10/oc15-pinned durable state before probing
    /// recovery. Regression pin for the coordinated fix (migration 039 `chain_superseded_at` marker +
    /// `last_issued_unsigned_xml_sha256` exclusion, bd PRRO_GATE-2nk): boot reconstructs the durable
    /// rewind target H0 (the surviving prefix doc, lnd 9), NOT the RMR held doc's own hash H1.
    #[tokio::test]
    async fn nc03_boot_preserves_not_accepted_offline_rewind() {
        use crate::db::models::ids::DocumentId;
        use crate::db::repositories::delivery_reservation::{
            authorize_submission, complete_operator_pending, resume_crashed_reservation,
            NewReservation, OperatorResolution, ReservationId,
        };
        use crate::db::tx::with_immediate;

        async fn dstate(pool: &SqlitePool, b: u8) -> String {
            sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE document_id=?")
                .bind(vec![b; 16])
                .fetch_one(pool)
                .await
                .unwrap()
        }
        async fn seed(pool: &SqlitePool, fscl: &str) -> Option<Vec<u8>> {
            sqlx::query_scalar(
                "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number=?",
            )
            .bind(fscl)
            .fetch_one(pool)
            .await
            .unwrap()
        }

        let (_dir, pool) = fresh_pool().await;
        let fscl = "5100000099";
        let h0 = [0xB0u8; 32]; // rewind target = the held BEGIN's previous_hash
        let h1 = [0xB1u8; 32]; // the held doc's OWN unsigned hash (what last_issued wrongly picked pre-fix)
        let session = [0x5Eu8; 16];

        // (1) pre-completion cohort: fn_config + node_state (pre-rewind seed = TIP) + DRAINING session
        //     + held pred (SENDING, prev=H0, unsigned=H1) + two later OLA successors (real chain).
        sqlx::query("INSERT OR IGNORE INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) VALUES (?, '12345678', 'test')")
            .bind(fscl).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd, last_known_unsigned_xml_sha256) VALUES (?, 'ONLINE', 'CREATED', 1, ?)")
            .bind(fscl).bind(&[0xEEu8; 32][..]).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) VALUES (?, ?, 'DRAINING', '2026-07-24T00:00:00Z')")
            .bind(&session[..]).bind(fscl).execute(&pool).await.unwrap();
        // lnd 9: the prior active-chain tip the held BEGIN chained onto — an online SENT doc
        // (is_issued via server_fiscal_no), unsigned = H0.  The rewind target H0 == THIS surviving
        // doc's hash (single-writer chaining), so `last_issued(exclude superseded)` must return it.
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
                payload_sha256_canonical, server_fiscal_no, unsigned_xml_sha256, previous_hash) \
             VALUES (?, ?, ?, 9, 'SELL', 'SENT', 'b1', 't1', 'ONLINE', '2026-07-17T12:00:00Z', '{}', \
                ?, 'D-9', ?, NULL)",
        )
        .bind(vec![0x09u8; 16])
        .bind(vec![0x09u8 ^ 0xFF; 16])
        .bind(fscl)
        .bind(&[0u8; 32][..])
        .bind(&h0[..])
        .execute(&pool)
        .await
        .unwrap();
        seed_off(&pool, fscl, 0x10, 10, "SENDING", Some(h0), h1, &session).await;
        seed_off(
            &pool,
            fscl,
            0x11,
            11,
            "OFFLINE_LOCAL_ACK",
            None,
            [0xB2; 32],
            &session,
        )
        .await;
        seed_off(
            &pool,
            fscl,
            0x12,
            12,
            "OFFLINE_LOCAL_ACK",
            None,
            [0xB3; 32],
            &session,
        )
        .await;

        // Held reservation → PENDING_APPLY + STOP_MODE (mirrors operator_completion::held_pending).
        let res_id: ReservationId = [0x01u8; 16];
        let row = NewReservation {
            reservation_id: res_id,
            document_id: DocumentId::from_bytes([0x10u8; 16]),
            fiscal_number: fscl.to_string(),
            dps_protocol_id: "FSCO_ZZD".to_string(),
            protocol_contract_version: 1,
            capability_profile_version: None,
            endpoint_config_revision: None,
            envelope_hash: [0xAB; 32],
        };
        with_immediate(&pool, move |tx| {
            Box::pin(async move {
                authorize_submission(tx, row, "2026-07-20T00:00:00Z")
                    .await
                    .map_err(anyhow::Error::from)
            })
        })
        .await
        .expect("authorize");
        let fscl_o = fscl.to_string();
        with_immediate(&pool, move |tx| {
            Box::pin(async move {
                resume_crashed_reservation(tx, res_id, &fscl_o)
                    .await
                    .map_err(anyhow::Error::from)
            })
        })
        .await
        .expect("resume to PENDING_APPLY + STOP_MODE");

        // (2) the REAL NotAcceptedOffline completion.
        with_immediate(&pool, move |tx| {
            Box::pin(async move {
                complete_operator_pending(tx, res_id, OperatorResolution::NotAcceptedOffline)
                    .await
                    .map_err(anyhow::Error::from)
            })
        })
        .await
        .expect("offline not-accepted completes");

        // (3) durable post-state (oc10/oc15) — the completion did its job.
        assert_eq!(
            seed(&pool, fscl).await.as_deref(),
            Some(&h0[..]),
            "completion rewound the seed to H0 (the held doc's previous_hash)"
        );
        assert_eq!(dstate(&pool, 0x10).await, "REQUIRES_MANUAL_RECONCILIATION");
        assert_eq!(dstate(&pool, 0x11).await, "CANCELLED");
        assert_eq!(dstate(&pool, 0x12).await, "CANCELLED");

        // (4) NC-03: node_state row LOST while the ledger SURVIVES.
        sqlx::query("DELETE FROM node_state WHERE fiscal_number=?")
            .bind(fscl)
            .execute(&pool)
            .await
            .unwrap();

        // (5) the REAL reconstruction (the seam run_boot_reconciliation invokes for NC-03, :1871).
        let recovered = reconstruct_lost_node_state(&pool, fscl, None)
            .await
            .expect("reconstruct");
        assert!(
            recovered,
            "ledger survived → reconstruct returns true (BLOCKED branch)"
        );

        // (6) RED — the recovered seed MUST be the durable rewind target H0, NOT the RMR held doc's
        //     own resurrected hash H1.  Today `last_issued_unsigned_xml_sha256` picks the RMR doc → H1.
        assert_eq!(
            seed(&pool, fscl).await.as_deref(),
            Some(&h0[..]),
            "NC-03 boot MUST preserve the NotAcceptedOffline rewind (seed=H0), not resurrect the RMR \
             held doc's own hash (H1={h1:02x?})"
        );
    }

    /// Tooth 1 (audit BLOCKER, boot e2e) — the `NotAcceptedOffline` rewind target is a T=112
    /// code-replenish seed `Hs` with NO producing fiscal doc (offline_code_replenish sets the seed to
    /// sha256(request_xml) without minting a doc). NC-03 boot must recover `Hs` from the superseded
    /// held doc's `previous_hash` DIRECTLY — the exclusion approach returned the previous doc / None.
    /// No `node_state` row (NC-03 loss); the post-completion ledger is seeded directly.
    #[tokio::test]
    async fn nc03_boot_recovers_non_doc_t112_rewind_target() {
        let (_dir, pool) = fresh_pool().await;
        let fscl = "5100000098";
        let hs = [0xC0u8; 32]; // sha256(T=112 request xml) — NO fiscal doc produces it
        let session = [0x5Fu8; 16];
        sqlx::query("INSERT OR IGNORE INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) VALUES (?, '12345678', 'test')")
            .bind(fscl).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) VALUES (?, ?, 'DRAINING', '2026-07-25T00:00:00Z')")
            .bind(&session[..]).bind(fscl).execute(&pool).await.unwrap();
        // Post-completion ledger: held BEGIN superseded, previous_hash = Hs (the non-doc T=112 rewind
        // target); a cancelled cohort chained onto it. node_state is ABSENT (NC-03 loss).
        seed_off(
            &pool,
            fscl,
            0x10,
            10,
            "REQUIRES_MANUAL_RECONCILIATION",
            Some(hs),
            [0xD1; 32],
            &session,
        )
        .await;
        seed_off(
            &pool,
            fscl,
            0x11,
            11,
            "CANCELLED",
            Some([0xD1; 32]),
            [0xD2; 32],
            &session,
        )
        .await;
        sqlx::query("UPDATE fiscal_documents SET chain_superseded_at = '2026-07-25T00:00:01Z' WHERE fiscal_number = ? AND lnd = 10")
            .bind(fscl).execute(&pool).await.unwrap();
        let recovered = reconstruct_lost_node_state(&pool, fscl, None)
            .await
            .expect("reconstruct");
        assert!(recovered, "ledger survived → reconstruct returns true");
        let seed: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number=?",
        )
        .bind(fscl)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            seed.as_deref(),
            Some(&hs[..]),
            "NC-03 boot must recover the non-doc T=112 rewind target Hs from the superseded held doc's \
             previous_hash — the exclusion approach returned the previous doc / None (audit BLOCKER)"
        );
    }
}
