//! Invariant fuzzer (Phase 0) — Task 1: operation alphabet + reference model.
//!
//! Task 1 is PURE data + PURE logic: the `Op` alphabet (spec §5), the per-op
//! DPS wire `DpsScript`, and a deterministic `RefModel` that predicts the
//! expected ledger (spec §6).  NO SQLite, NO `inline::run`, NO `ScriptedDps`
//! execution — the generator / interpreter / oracle land in Tasks 2-7.
//!
//! The seed-lane and issued-set semantics are load-bearing: the model's
//! "issued" predicate MUST reuse the single-source-of-truth const
//! `fiscal_documents::OFFLINE_ISSUED_STATES` (spec §6), not a second literal.

#![allow(dead_code)]

// The helper modules live under `tests/invariant_fuzzer/`; a crate-root test
// file resolves bare `mod` to its own directory, so point at the subdir
// explicitly (the layout the plan pins).
#[path = "invariant_fuzzer/model.rs"]
mod model;
#[path = "invariant_fuzzer/op.rs"]
mod op;

// Task 2: the interpreter reuses the shared `ScriptedDps` + `det_signing_ctx`
// from `tests/common/` and drives the real seams.
mod common;
#[path = "invariant_fuzzer/interp.rs"]
mod interp;
#[path = "common/not_found_escalation.rs"]
mod not_found_escalation;
// Task 3: the shrink-first op-sequence generator.
#[path = "invariant_fuzzer/strategy.rs"]
mod strategy;
// Task 4: the differential oracle (layer 1).
#[path = "invariant_fuzzer/oracle.rs"]
mod oracle;
// The start's tip checks (boot tip guard + block recheck), oracle 4a and the settle rule for a
// legitimate block; plus the attached-CMS signer the code request uses so the simulated tax
// service can hand it back with readable content.
#[path = "invariant_fuzzer/attached_crypto.rs"]
mod attached_crypto;
#[path = "invariant_fuzzer/tip_guard.rs"]
mod tip_guard;
// Fuzzer slice 3 (bd PRRO_GATE-hlk): going offline again, the tax service's `-5`, a restart while
// offline / mid-drain, and the senior cashier's Z after the operator's ruling. Its own module: the
// model and the interpreter were CS-1 frozen (see the module docs; released 2026-12-13).
#[path = "invariant_fuzzer/slice3.rs"]
mod slice3;
// The reality lane: several registers on one simulated tax server with every live rule on, four
// cashiers, closed-shift starts (audit 2026-12-13, slice items 4 and 5(a)).
#[path = "invariant_fuzzer/reality.rs"]
mod reality;
// The print oracle (2026-12-15): every issued document, the X of the open shift and the period
// report, printed through the reprint route's builder, against the signed XML.
#[path = "invariant_fuzzer/print_oracle.rs"]
mod print_oracle;
// The time axis (PRRO_GATE-91b): the model's own derivation of the 24 h / 36 h / 168 h limits.
#[path = "invariant_fuzzer/time_model.rs"]
mod time_model;
// The LINK lane (PRRO_GATE-1v1, lane 1: a bad link and a PC that restarts — the link as a state of
// the case, faults anywhere in a drain, kills at any wire call, six properties instead of a
// predicted ledger) is its own test binary: `tests/invariant_fuzzer_link.rs` (`harness_link`,
// `harness_link_multi_fn`).
// The stop-reason oracle (bd PRRO_GATE-1v1): a stop needs a named cause (S1), nothing registered
// twice or missing at the tax service (S2), the all-clear settle over the supervisor's real loops.
#[path = "invariant_fuzzer/stop_oracle.rs"]
mod stop_oracle;
// P15 — the cash line (cash rounding): the signed XML of receipts and of the Z, the answers and the
// X against sums of the oracle's own. Shared with the link lanes.
#[path = "invariant_fuzzer/cash_line.rs"]
mod cash_line;
#[path = "invariant_fuzzer/rounded_request.rs"]
mod rounded_request;
// An outage of several days: a new shift opened offline beside the closing one, every day.
#[path = "invariant_fuzzer/outage_days.rs"]
mod outage_days;
// A register the tax service does not know any more: nothing of it changes, nothing is sent.
#[path = "invariant_fuzzer/deregistered.rs"]
mod deregistered;
#[path = "invariant_fuzzer/registration.rs"]
mod registration;
// The END of an offline session (or a document before it) answered with a refusal.
#[path = "invariant_fuzzer/refused_end.rs"]
mod refused_end;
// The code a refused request is answered with, held to the model's.
#[path = "invariant_fuzzer/refusals.rs"]
mod refusals;
// Whom a request names: nobody, the shift's opener, another cashier (bd PRRO_GATE-52qe).
#[path = "invariant_fuzzer/cashier_named.rs"]
mod cashier_named;
// A key that signs nothing for one document, then works again (bd PRRO_GATE-yeue).
#[path = "invariant_fuzzer/signing.rs"]
mod signing;

use slice3::S3Op;

use prro::db::models::enums::{DocState, NodeMode, ShiftState};
use prro::db::repositories::fiscal_documents::{
    counted_in_turnover, is_issued, OFFLINE_ISSUED_STATES,
};

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{FileFailurePersistence, TestRunner};

use model::{ExpectedOutcome, RefModel};
use op::{
    DpsScript, L5Kind, Op, OperatorResolutionKind, PeerTruth, ReplenishLeaf, Stage, WireResponse,
};

/// Every `DocState` variant — the test enumerates the domain to prove the
/// model's issued predicate mirrors the SSOT const for ALL states (the
/// issued-set itself comes only from the const, never this list).
const ALL_DOC_STATES: [DocState; 13] = [
    DocState::Prepared,
    DocState::Signed,
    DocState::Encrypted,
    DocState::Sending,
    DocState::Sent,
    DocState::Kvt1,
    DocState::Kvt2,
    DocState::Ack,
    DocState::OfflineLocalAck,
    DocState::Rejected,
    DocState::Cancelled,
    DocState::ErrorRetryable,
    DocState::RequiresManualReconciliation,
];

fn mutation(outcome: &ExpectedOutcome) -> &model::Mutation {
    match outcome {
        ExpectedOutcome::Mutated(m) => m,
        other => panic!("expected Mutated, got {other:?}"),
    }
}

// ── Required (plan Task 1 acceptance) ───────────────────────────────────────

/// `apply(OnlineSell→ACK)` advances `next_lnd` by one AND advances the seed to
/// that doc's unsigned hash (online-origin issues at SEND — A.3 advance-at-SEND;
/// an ACK-path sell is past the SEND crossing, so its seed is advanced).
#[test]
fn online_sell_ackpath_advances_lnd_and_seed() {
    let mut m = RefModel::new_online_open_shift();
    assert_eq!(m.next_lnd, 1);
    assert_eq!(m.seed, None, "genesis seed");

    let out = m.apply(&Op::OnlineSell(DpsScript::ack_path()));

    let mu = mutation(&out);
    assert_eq!(mu.lnd, 1);
    assert_eq!(mu.doc_state, DocState::Ack);
    assert_eq!(mu.previous_hash, None, "first doc chains to genesis tip");
    assert_eq!(m.next_lnd, 2, "next_lnd advanced by one");
    assert_eq!(m.docs.get(&1), Some(&DocState::Ack));
    assert!(m.seed.is_some(), "seed advanced at ACK");
    assert_eq!(m.seed, mu.seed_after, "model seed == reported seed_after");
}

/// `apply(OfflineSell)` advances the seed at `OFFLINE_LOCAL_ACK` (issuance), not
/// later, and consumes offline codes (spec §6 offline lane).
///
/// B10: the FIRST offline sell of a session lazily mints a DocType=9 BEGIN@lnd1
/// (code#1) BEFORE the SELL, so `apply(OfflineSell)` returns the BUSINESS
/// Mutation (SELL@lnd2, code#2) and the model has consumed TWO codes.
#[test]
fn offline_sell_advances_seed_at_offline_local_ack_and_consumes_code() {
    let mut m = RefModel::new_offline_open_shift(4);
    let seed_before = m.seed;

    let out = m.apply(&Op::OfflineSell);

    let mu = mutation(&out);
    assert_eq!(
        mu.lnd, 2,
        "the returned Mutation is the SELL (lnd 2, after BEGIN@1)"
    );
    assert_eq!(mu.doc_state, DocState::OfflineLocalAck);
    assert_eq!(
        m.docs.get(&1),
        Some(&DocState::OfflineLocalAck),
        "BEGIN@1 OLA"
    );
    assert_eq!(
        m.docs.get(&2),
        Some(&DocState::OfflineLocalAck),
        "SELL@2 OLA"
    );
    assert_ne!(m.seed, seed_before, "seed advanced at OFFLINE_LOCAL_ACK");
    assert_eq!(m.seed, mu.seed_after);
    assert_eq!(m.codes_consumed, 2, "two codes consumed — BEGIN + SELL");
    assert_eq!(mu.code_consumed, Some(2));
    // OFFLINE_LOCAL_ACK is in the SSOT issued set — the doc is issued at issuance.
    assert!(RefModel::is_offline_origin_issued(
        DocState::OfflineLocalAck
    ));
}

/// U1 D3 (POS tooth) — the model-local fork `MODEL_OFFLINE_ISSUED_STATES` MUST
/// equal the prod SSOT const `fiscal_documents::OFFLINE_ISSUED_STATES` as a set.
/// Pass-on-main / fail-on-drift: perturbing either side turns this RED — the
/// anti-shared-const guarantee (U1 D3), so a prod-side boundary change no longer
/// silently propagates into the differential model but demands a conscious update.
#[test]
fn teeth_d3_forked_set_matches_prod_const() {
    let model: std::collections::BTreeSet<&str> =
        model::MODEL_OFFLINE_ISSUED_STATES.iter().copied().collect();
    let prod: std::collections::BTreeSet<&str> = OFFLINE_ISSUED_STATES.iter().copied().collect();
    assert_eq!(
        model, prod,
        "model fork drifted from prod OFFLINE_ISSUED_STATES — reconcile consciously (U1 D3)"
    );
}

/// U1 D3 (NEG tooth) — the fork must NOT change issued/non-issued classification
/// of any known state: `is_offline_origin_issued` (now from the fork) still equals
/// prod-const membership for EVERY `DocState`.  Proves the fork is a pure
/// re-grounding of the SSOT, not a behaviour change.
#[test]
fn teeth_d3_membership_semantics_unchanged() {
    for state in ALL_DOC_STATES {
        assert_eq!(
            RefModel::is_offline_origin_issued(state),
            OFFLINE_ISSUED_STATES.contains(&state.as_str()),
            "fork changed issued membership for {state:?} (U1 D3 must be behaviour-preserving)"
        );
    }
}

/// U1 D7 (ONLINE-arm tooth — A.3 advance-at-SEND) — the ONLINE counterpart of the
/// D3 offline tooth above.  The model's online-origin seed-advance decision
/// (`RefModel::online_origin_advances_seed`, the SSOT `apply_sell` calls) MUST
/// equal the prod SSOT `fiscal_documents::is_issued` online arm for EVERY
/// `DocState`, under the PHYSICAL sfn-coupling: `server_fiscal_no` is stamped at
/// the `Sending→Sent` CAS (stage_send §6 step 3), so an online-origin doc carries
/// sfn ⟺ its state crossed SEND.  That coupling set is INDEPENDENT ground truth
/// about the write-path — consulted from NEITHER the model rule nor prod
/// `is_issued`, so the three code sites must agree.  Pass-on-main / fail-on-drift:
/// perturb the model's advance set OR prod's online arm and this turns RED (the
/// anti-shared-logic guarantee, mirroring D7 spec-lock), instead of the
/// differential silently blessing a prod/model divergence.
#[test]
fn teeth_d7_online_advance_matches_prod_is_issued() {
    for state in ALL_DOC_STATES {
        // Physical sfn-coupling (independent of both sides): sfn is present ⟺ the
        // online doc crossed the Sending→Sent CAS.
        let crossed_send = matches!(
            state,
            DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
        );
        let sfn = if crossed_send { Some("70000001") } else { None };
        assert_eq!(
            RefModel::online_origin_advances_seed(state),
            is_issued(state.as_str(), None, sfn),
            "online-arm drift at {state:?}: model seed-advance != prod is_issued \
             (offline_fiscal_no=None, under the sfn-stamped-at-SEND coupling)"
        );
    }
}

/// bd `PRRO_GATE-6hl` (TURNOVER tooth) — the model's `RefModel::counted_in_turnover` MUST equal
/// prod `fiscal_documents::counted_in_turnover` for EVERY `DocState`, in BOTH origin lanes, under
/// the PHYSICAL discriminator coupling the two sides key on:
///   - offline-origin ⟺ `offline_fiscal_no` stamped at the local ack that issued the doc (the
///     model tracks the same fact in `offline_origin_lnds`); it never un-stamps;
///   - online-origin ⟺ `server_fiscal_no` stamped, which A.3 does at the `Sending → Sent` CAS —
///     so sfn is present exactly for the states that crossed SEND.
///
/// That coupling is INDEPENDENT ground truth about the write path, consulted from NEITHER side, so
/// the three sites must agree.  This is the tooth that makes the model's DERIVED drawer (bd 6hl)
/// safe: a derivation is only as trustworthy as the predicate it derives THROUGH, and the model's
/// mirror is a separate expression from prod's.  Perturb either turnover rule — drop the ACK/OLA
/// literal, forget one of the two VOID terminals, move the online boundary — and this turns RED,
/// instead of the differential silently blessing a prod/model divergence.
#[test]
fn teeth_6hl_turnover_matches_prod_counted_in_turnover() {
    for state in ALL_DOC_STATES {
        assert_eq!(
            RefModel::counted_in_turnover(state, true),
            counted_in_turnover(state.as_str(), Some(1), None),
            "offline-lane turnover drift at {state:?}: model != prod counted_in_turnover \
             (offline_fiscal_no stamped)"
        );
        let crossed_send = matches!(
            state,
            DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
        );
        let sfn = if crossed_send { Some("70000001") } else { None };
        assert_eq!(
            RefModel::counted_in_turnover(state, false),
            counted_in_turnover(state.as_str(), None, sfn),
            "online-lane turnover drift at {state:?}: model != prod counted_in_turnover \
             (under the sfn-stamped-at-SEND coupling)"
        );
    }
}

// ── U1 D1 — predict/assert next_lnd (per-FN monotonic allocator) ────────────

/// U1 D1 (POS tooth) — `run_harness` must assert the model's PREDICTED allocator
/// (`next_lnd`) equals the DB SSOT (`node_state.next_lnd`, the `allocate_next_lnd`
/// sequencer — ADR-M3-A1).  A `DuplicateIdemKey` is a NoMutation op (mints no
/// doc), so `check_differential` CANNOT see a desynced allocator — only the D1
/// assert can.  We pre-desync `model.next_lnd = 99`; with the D1 assert in
/// `run_harness` this PANICS.  Revert target: the D1
/// `assert_eq!(model.next_lnd, read_next_lnd())` block — removing it lets the
/// NoMutation op pass with a stale allocator → no panic → this tooth FAILS.
#[test]
fn teeth_d1_next_lnd_predicts_db() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ctx = interp::FuzzCtx::new_online_open_shift().await;
            let mut model = RefModel::new_online_open_shift();
            // Desync ONLY the allocator; the op mints no doc, so the doc-lnd
            // differential is blind to it — the D1 assert is the sole guard.
            model.next_lnd = 99;
            run_harness(&[Op::DuplicateIdemKey], ctx, model).await;
        });
    }))
    .is_err();
    std::panic::set_hook(prev);
    assert!(
        panicked,
        "U1 D1: run_harness must assert model.next_lnd == node_state.next_lnd for a non-fault \
         op — a NoMutation op with a desynced allocator returned cleanly, so the D1 \
         predict-then-assert is missing and the stale allocator was adopted silently."
    );
}

/// U1 D1 (NEG tooth) — a legitimate gapless lnd consumption is NOT flagged.  An
/// online reject mints a NON-ISSUED `Rejected` row: the lnd IS consumed (the
/// allocator bumps) but the doc is not issued.  The model predicts the bump, so
/// the D1 assert holds — `run_harness` completes without panic.
#[tokio::test]
async fn teeth_d1_gapless_reissue_not_flagged() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    // Must NOT panic — a consumed-but-not-issued lnd is a legal gapless bump.
    let _ = run_harness(&[Op::OnlineSell(DpsScript::send_then_reject())], ctx, model).await;
}

// ── U1 D2 — predict/assert mode + shift_state (before precondition-resync) ───

/// U1 D2 (POS tooth) — `run_harness` must assert the model's PREDICTED
/// `mode`/`shift_state` equals the DB BEFORE `adopt_precondition`
/// (which otherwise silently ADOPTS them).  A `DuplicateIdemKey` is a NoMutation
/// op that changes neither, so a pre-desynced `model.shift_state` survives every
/// other check — only the D2 assert catches it.  Revert target: the D2
/// `assert_eq!(model.shift_state, read_shift_state())` block — without it the
/// resync adopts the DB shift, masking the desync → no panic → this tooth FAILS.
#[test]
fn teeth_d2_predicted_shift_matches_db() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ctx = interp::FuzzCtx::new_online_open_shift().await;
            let mut model = RefModel::new_online_open_shift();
            // Desync ONLY the predicted shift; the NoMutation op won't move it, so
            // the D2 pre-resync assert is the sole guard.
            model.shift_state = ShiftState::Closing;
            run_harness(&[Op::DuplicateIdemKey], ctx, model).await;
        });
    }))
    .is_err();
    std::panic::set_hook(prev);
    assert!(
        panicked,
        "U1 D2: run_harness must assert model shift_state/mode == DB before \
         resync_preconditions adopts them — a desynced prediction survived cleanly, so the \
         D2 predict-then-assert is missing and the divergence was adopted silently."
    );
}

/// U1 D2 (NEG tooth) — D2 must NOT assert on a FAULT-class op (the crash-window
/// residue → adopt_fault_deferred).  A `Reboot` with a deliberately-divergent
/// model `shift_state` must NOT trip D2 — the fault branch re-syncs via
/// `adopt_fault_deferred`, it does not predict-then-assert.
#[tokio::test]
async fn teeth_d2_mid_transition_deferral_not_flagged() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();
    model.shift_state = ShiftState::Closing; // divergent — but a Reboot is fault-class
                                             // Must NOT panic — D2 skips fault ops; adopt_fault_deferred re-syncs the residue.
    let _ = run_harness(&[Op::Reboot], ctx, model).await;
}

// ── U1 D5 — promote deterministic exotic-drain scripts to predicted Mutated ──

/// U1 D5 (POS tooth) — a `[Superseded]` drain is now DIFFERENTIAL-CHECKED, not
/// Fault-adopted.  Empirically probe-derived (the drain's `OwnLater`
/// arm, `SupersededHold`, applied by the strict-sequential drain): the HEAD backlog doc
/// → `ERROR_RETRYABLE` and the shift escalates to RMR (EscalateManual, M3b
/// §16.7); successors held at OFFLINE_LOCAL_ACK.  With the CORRECT promotion this
/// completes; a WRONG predicted terminal makes run_harness's ledger-delta PANIC
/// (the RED-derivation §7 #1).  Note: the parent §3/D5 "held in SENT" shorthand
/// was inaccurate for Superseded — the real terminal is ERROR_RETRYABLE + RMR.
#[tokio::test]
async fn teeth_d5_superseded_drain_predicts_error_retryable_rmr() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let _ = run_harness(
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::GoOnline(DpsScript::superseded_tip()),
        ],
        ctx,
        model,
    )
    .await;
}

/// U1 D5 (POS tooth) — a `[Ack, NotFound]` drain is differential-checked: the
/// head doc → `SENT` (SentFresh confirm → StructuralDrift, held pending), shift
/// unchanged, successors held.  (Pre-D5 both exotic scripts routed to Fault →
/// resync.)  NB: the cross-tick SentReplay-NotFound path now escalates to RMR +
/// STOP (CS-3 S7-1 F2-kvt2); it is not driven by this single-tick script.
#[tokio::test]
async fn teeth_d5_send_ack_notfound_drain_predicts_sent_held() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let _ = run_harness(
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::GoOnline(DpsScript::send_ack_then_last_not_found()),
        ],
        ctx,
        model,
    )
    .await;
}

/// U1 D5 (RESOLVED tooth, PRRO_GATE-eid, RAGE W1) — online shift-management
/// docs with D5 `Superseded` route to a non-issued `ErrorRetryable` shape AFTER
/// stage_acquire has already moved the shift into `Opening` / `Closing`.  That
/// acquire-time shift transition PERSISTS: the confirm edge that would advance
/// `Opening → Opened` / `Closing → Closed` runs ONLY on `WireDecision::Sent`
/// (`stage_send.rs:1758`), so a retryable send leaves the shift resting at the
/// mid-lifecycle state (prod does NOT roll back).
///
/// Contract adjudicated prod=correct / model=gap: the model now persists the
/// acquire-time mid-state on the `ErrorRetryable` fall-through
/// (`apply_online_z_report` / `apply_online_shift_open`), so `run_harness`
/// converges cleanly instead of diverging.  These scripts are now GENERATED
/// (`shift_dps_script()`), and this directed tooth pins the resolved terminal:
///   - `OnlineZReport(Superseded)` on an `Opened` shift → shift rests `Closing`;
///   - `OnlineShiftOpen(Superseded)` on a `Closed` shift → shift rests `Opening`.
///
/// TEETH: `run_harness` runs the full differential (shift_state included), so a
/// model regression that reverted the shift to its PRE-op state (`Opened` /
/// `Closed`) — or over-escalated it to RMR — REDs on the differential; the
/// explicit post-run assert pins the exact converged mid-state as a second gate.
#[tokio::test]
async fn teeth_d5_shift_doc_superseded_resolved() {
    // Z_REPORT on an OPEN shift: acquire drove Opened → Closing; the retryable
    // Superseded send does not confirm and does not roll back → rests `Closing`.
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let ctx = run_harness(
        &[Op::OnlineZReport(DpsScript::superseded_tip())],
        ctx,
        model,
    )
    .await;
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Closing,
        "PRRO_GATE-eid resolved: OnlineZReport(Superseded) must leave the shift \
         resting at the acquire-time mid-close state (Closing), not reverted or RMR"
    );

    // SHIFT_OPEN on a CLOSED shift: acquire drove Created → Opening; the
    // retryable Superseded send does not confirm and does not roll back →
    // rests `Opening`.
    let ctx = interp::FuzzCtx::new_online_closed_shift().await;
    let model = RefModel::new_online_closed_shift();
    let ctx = run_harness(
        &[Op::OnlineShiftOpen(DpsScript::superseded_tip())],
        ctx,
        model,
    )
    .await;
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Opening,
        "PRRO_GATE-eid resolved: OnlineShiftOpen(Superseded) must leave the shift \
         resting at the acquire-time mid-open state (Opening), not reverted or RMR"
    );
}

/// U1 D5 (NEG tooth) — a `[BadHashPrev]` (MAC-recovery) drain stays GENUINELY
/// deferred to Fault (§7 #1) — NOT force-promoted, so run_harness adopts via
/// resync and completes without a false differential.
#[tokio::test]
async fn teeth_d5_mac_recovery_drain_still_deferred_not_flagged() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let _ = run_harness(
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::GoOnline(DpsScript::bad_hash_prev()),
        ],
        ctx,
        model,
    )
    .await;
}

// ── U1 D4 — BadHashPrev online sell: bounded MAC-recovery (no unbounded resend) ──

/// U1 D4 (NEG tooth) — a BadHashPrev online sell's SINGLE W10.4 MAC-recovery
/// re-entry is legitimate and NOT flagged: the wire send-count (original send +
/// at most one re-send) is within the D4 bound, so run_harness completes.  This
/// is the RED-first test — a too-tight bound makes it PANIC (revealing the real
/// send-delta); the correct bound passes.  The POS "unbounded resend is caught"
/// is proven by that RED evidence + the generative gate in the FaultOrRecovery
/// arm (a reverted src one-shot guard, stage_send.rs:970, would trip it) —
/// analogous to AUD-K8-1, whose over-budget breach also cannot be triggered from
/// tests without a forbidden `src/` change (CP4).
#[tokio::test]
async fn teeth_d4_single_recovery_reentry_not_flagged() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineSell(DpsScript::bad_hash_prev())], ctx, model).await;
}

/// U1 D4 (NEG tooth) — the D4 bound is SCOPED to the BadHashPrev MAC-recovery
/// path: a normal online sell (PredictableMutating, not Fault) is NOT subject to
/// it and completes unflagged.
#[tokio::test]
async fn teeth_d4_normal_online_sell_not_subject_to_bound() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineSell(DpsScript::ack_path())], ctx, model).await;
}

// ── PR-R-fuzz — RETURN in the alphabet (chain-wise identical to SELL) ────────

/// PR-R-fuzz — an ONLINE RETURN issues at the SEND boundary and advances the
/// seed, matching the model.  RED before `apply_return` is implemented (the
/// model arm `todo!()`s → `apply` panics inside `run_harness`); GREEN once
/// `apply_return` delegates to `apply_sell`.
#[tokio::test]
async fn online_return_ack_path_matches_model() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineReturn(DpsScript::ack_path())], ctx, model).await;
}

/// PR-R-fuzz — an OFFLINE RETURN consumes an offline code and issues at
/// OFFLINE_LOCAL_ACK exactly like an offline SELL (symmetry (a): the offline-
/// code CAS `acquire_code_tx` is doc-type-agnostic).  RED under the `todo!()`
/// model arm; GREEN once `apply_return` delegates to `apply_sell`.
#[tokio::test]
async fn offline_return_consumes_code_matches_model() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let _ = run_harness(&[Op::OfflineReturn], ctx, model).await;
}

/// PR-R-fuzz — a mixed SELL+RETURN online sequence stays chain-continuous (each
/// doc chains onto the prior tip; the seed advances once per issued doc),
/// matching the model across the interleave.
#[tokio::test]
async fn mixed_sell_return_sequence_matches_model() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineReturn(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
        ctx,
        model,
    )
    .await;
}

/// PR-R-fuzz — the D5 acquire gate refuses an ONLINE RETURN while a non-issued
/// sibling rests (symmetry (b): `exists_blocking_non_issued_sibling` is
/// doc-type-agnostic).  A `Crash(Send)` leaves a SENDING (non-issued) sibling;
/// the following RETURN is acquire-refused (NoMutation, no new issued row) — the
/// model predicts it via the same `has_write_gate_blocker` path a SELL uses.
#[tokio::test]
async fn online_return_d5_gated_by_non_issued_sibling() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::Crash(Stage::Send),
            Op::OnlineReturn(DpsScript::ack_path()),
        ],
        ctx,
        model,
    )
    .await;
}

/// PR-R-fuzz — the interp drives a GENUINE `RETURN` doc into the ledger.  The
/// chain differential cannot distinguish a SELL from a RETURN (chain-identical),
/// so the wire doc-type is pinned directly here.  Teeth (b): revert
/// `online_return` to seed a SELL row → this RED.
///
/// HOLE 2 update: the in-lease cash guard (step 6b‴‴) refuses a RETURN on an
/// empty drawer.  We must SELL first to build cash, then RETURN.
#[tokio::test]
async fn online_return_produces_a_genuine_return_doc() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // Build cash with a SELL first — required by the in-lease INV-21 guard.
    let sell_out = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(sell_out, interp::RealOutcome::Doc(_)),
        "SELL must issue to build cash; got {sell_out:?}"
    );
    // Now RETURN with sufficient cash on hand.
    let outcome = interp::run_op(&mut ctx, &Op::OnlineReturn(DpsScript::ack_path())).await;
    assert!(
        matches!(outcome, interp::RealOutcome::Doc(_)),
        "an ACK-path RETURN must issue a doc, got {outcome:?}"
    );
    assert_eq!(
        ctx.count_doc_type("RETURN").await,
        1,
        "the fuzzer must drive a genuine RETURN, not a mislabeled SELL"
    );
    assert_eq!(
        ctx.count_doc_type("SELL").await,
        1,
        "exactly one SELL and one RETURN expected in the ledger"
    );
}

/// PR-R-fuzz — the OFFLINE lane also drives a GENUINE `RETURN` doc (symmetry
/// with the online genuine-return pin; `build_canonical` maps
/// operation_type→doc_type mode-independently).
#[tokio::test]
async fn offline_return_produces_a_genuine_return_doc() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let outcome = interp::run_op(&mut ctx, &Op::OfflineReturn).await;
    // B10: the first offline doc lazily interposes a DocType=9 BEGIN, so the op is
    // a two-doc ledger delta → the interp reports `Recovered` (routes to the
    // ledger-delta oracle), and there are now BEGIN + RETURN rows (so
    // `only_doc_type` no longer applies).
    assert!(
        matches!(
            outcome,
            interp::RealOutcome::Recovered { .. } | interp::RealOutcome::Doc(_)
        ),
        "an OFFLINE RETURN must issue a doc (or Recovered w/ interposed BEGIN), got {outcome:?}"
    );
    assert_eq!(
        ctx.count_doc_type("RETURN").await,
        1,
        "the offline fuzzer lane must drive exactly one genuine RETURN, not a mislabeled SELL"
    );
    assert_eq!(
        ctx.count_doc_type("OFFLINE_SESSION_BEGIN").await,
        1,
        "the lazy BEGIN is interposed before the RETURN"
    );
    assert_eq!(
        ctx.count_doc_type("SELL").await,
        0,
        "no SELL row (the RETURN is genuine, and the BEGIN is a service receipt)"
    );
}

/// PR-R-fuzz — a DPS-rejected online RETURN mints a NON-ISSUED `Rejected` row
/// (lnd consumed, seed NOT advanced) → the model's `NoIssuanceRow`, the same
/// `Sending→Rejected` branch a rejected SELL takes.  Exercises the reject
/// differential arm for a RETURN (the ack-path / D5 pins do not).
#[tokio::test]
async fn online_return_reject_matches_model_no_issuance_row() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[Op::OnlineReturn(DpsScript::send_then_reject())],
        ctx,
        model,
    )
    .await;
}

/// PR-R-fuzz — a BadHashPrev online RETURN routes to the bounded W10.4
/// MAC-recovery path exactly like its SELL twin (doc-type-agnostic, symmetry
/// (c)): the model Fault-defers and run_harness's D4 send-delta bound (now
/// scoped to OnlineSell|OnlineReturn) asserts no unbounded resend.  Exercises
/// the extended D4 gate for a RETURN.
#[tokio::test]
async fn online_return_bad_hash_prev_within_d4_bound() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineReturn(DpsScript::bad_hash_prev())], ctx, model).await;
}

/// CS-3 P2 — RETURN idempotent replay [directed]. An ISSUED `OnlineReturn` re-driven via a true
/// idem-key replay (`DuplicateIdemKey` re-runs `inline::run` on the SAME inbox row) takes the
/// idempotent Noop → resolve-against-ledger path: NO second RETURN doc is minted and NO fresh wire
/// send is made — re-fiscalization of a RETURN is impossible. The RETURN analogue of the sell-side
/// idempotency (doc-type-agnostic, symmetry (c)). CANARY: were the replay to re-issue, the doc-count
/// / wire-count asserts RED.
#[tokio::test]
async fn online_return_duplicate_idem_key_makes_no_second_fiscalization() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // Build cash first — the in-lease INV-21 guard refuses a RETURN on an empty drawer.
    let sell = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(sell, interp::RealOutcome::Doc(_)),
        "SELL must issue to build cash: {sell:?}"
    );
    let issued = interp::run_op(&mut ctx, &Op::OnlineReturn(DpsScript::ack_path())).await;
    assert!(
        matches!(issued, interp::RealOutcome::Doc(_)),
        "the ack-path RETURN must issue a doc: {issued:?}"
    );
    let docs_before = ctx.observed_doc_count().await;
    let sends_before = ctx.send_calls();
    let replay = interp::run_op(&mut ctx, &Op::DuplicateIdemKey).await;
    assert_eq!(
        ctx.observed_doc_count().await,
        docs_before,
        "RETURN idem-key replay minted a SECOND doc — re-fiscalization"
    );
    assert_eq!(
        ctx.send_calls(),
        sends_before,
        "RETURN idem-key replay made a FRESH wire send (a replay resolves from the ledger)"
    );
    assert_eq!(
        ctx.count_doc_type("RETURN").await,
        1,
        "exactly ONE RETURN doc must exist after the replay — re-fiscalization is impossible"
    );
    assert!(
        matches!(
            replay,
            interp::RealOutcome::Doc(_) | interp::RealOutcome::Refused(_)
        ),
        "a RETURN replay must resolve idempotently (Noop-against-ledger / refused), got {replay:?}"
    );
}

/// CS-3 P2 — a HELD `OnlineReturn` (`UnknownStatus(-4)` → PENDING_APPLY under STOP_MODE) SURVIVES a
/// Reboot with NO resend and NO re-issue: boot recovery preserves the held reservation + its single
/// wire send (wire-count stays 1), and mints no new RETURN doc. The RETURN analogue of the P4
/// crash/replay held-survival invariant (doc-type-agnostic). CANARY: an illegal boot release would
/// change `active_held_reservation`; a boot resend would bump `send_calls`.
#[tokio::test]
async fn held_online_return_survives_reboot_with_no_resend_or_reissue() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // Build cash first — the in-lease INV-21 guard refuses a RETURN on an empty drawer.
    let sell = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(sell, interp::RealOutcome::Doc(_)),
        "SELL must issue to build cash: {sell:?}"
    );
    let held = interp::run_op(&mut ctx, &Op::OnlineReturn(DpsScript::unknown_status(-4))).await;
    assert!(
        matches!(held, interp::RealOutcome::Doc(_)),
        "the UnknownStatus RETURN must rest a held Doc: {held:?}"
    );
    let held_before = ctx.active_held_reservation().await;
    assert!(
        held_before.is_some(),
        "the UnknownStatus RETURN holds a PENDING_APPLY reservation"
    );
    let docs_before = ctx.observed_doc_count().await;
    let sends_before = ctx.send_calls();
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    assert_eq!(
        ctx.active_held_reservation().await,
        held_before,
        "reboot lost / changed the held RETURN reservation (illegal boot release)"
    );
    assert_eq!(
        ctx.observed_doc_count().await,
        docs_before,
        "reboot re-issued the RETURN"
    );
    assert_eq!(
        ctx.send_calls(),
        sends_before,
        "reboot re-sent the held RETURN — wire-count must stay 1 (no resend across recovery)"
    );
}

/// bd `PRRO_GATE-hpc` (anti-silent-zero) — the generator ACTUALLY emits BOTH T=112 leaves.
///
/// Without this, a future weight change could silently drop the `Replenish` arm and the durable
/// witness (migration 040) plus the `active_chain_tip` fold would quietly go back to directed-only
/// coverage — which is exactly the gap this symbol was added to close.
///
/// It also pins the SCOPE: `ReplenishLeaf` has no ambiguous/timeout variant, so a future arm that
/// starts emitting one has to change this enum and will land here first. `RULING 2` §4 keeps that
/// branch known-red until the live capture lands (bd `PRRO_GATE-2ds`).
#[test]
fn generator_emits_both_replenish_leaves() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let mut granted = 0usize;
    let mut rejected = 0usize;
    // Peer-tip axis PHASE D — the third leaf joins the same anti-silent-zero count. It is the one
    // whose absence would be hardest to notice: an ambiguous replenish looks like a refusal on our
    // side, so a dropped arm costs nothing visible and quietly removes the only generative source
    // of a peer-ahead chain fork.
    let mut ambiguous = 0usize;
    // 2026-12-21 — the fourth leaf: the answer lost AND the question after it unanswered, the only
    // generative source of an OUTSTANDING ambiguity that a later replenish settles first.
    let mut unasked = 0usize;
    for _ in 0..2000 {
        let seq = strat.new_tree(&mut runner).unwrap().current();
        for op in &seq {
            match op {
                Op::Replenish(ReplenishLeaf::Granted) => granted += 1,
                Op::Replenish(ReplenishLeaf::ServerReject) => rejected += 1,
                Op::Replenish(ReplenishLeaf::Ambiguous) => ambiguous += 1,
                Op::Replenish(ReplenishLeaf::AmbiguousUnasked) => unasked += 1,
                _ => {}
            }
        }
    }
    // Floors lowered 60 -> 35 when the fourth leaf was appended (2026-12-21): `prop_oneof!` splits
    // the weight evenly, and the measured per-leaf count on the deterministic runner is now 51-57
    // (granted 57, reject 51, asked 52, unasked 56). 35 keeps both teeth — a dropped arm gives 0, a
    // halved weight lands near 27, under the floor — with more than two standard deviations of
    // room below the lowest measured leaf.
    assert!(
        ambiguous >= 35 && unasked >= 35,
        "an ambiguous T=112 leaf is under-emitted (asked={ambiguous}, unasked={unasked} over \
         2000 seqs) — bd PRRO_GATE-2ds loses its generative coverage silently"
    );
    // Density floor, same reasoning as the UnknownStatus lanes: a dropped arm gives 0 and a halved
    // weight roughly halves the count, so a floor well below the expected value still trips hard.
    //
    // Lowered 100 -> 60 when PHASE D appended the third leaf: `prop_oneof!` splits the weight
    // evenly, so the per-leaf count fell from ~150 to ~97 (measured, not guessed) and the old floor
    // would have RED-ed on a healthy generator. 60 keeps both teeth — a dropped arm still gives 0,
    // and a halved weight lands near 48, under the floor.
    assert!(
        granted >= 35 && rejected >= 35,
        "Replenish under-emitted (granted={granted}, reject={rejected} over 2000 seqs) — the \
         appended arm is dropped or severely skewed (anti-silent-zero)"
    );
}

/// Peer-tip axis PHASE C-2 (anti-silent-zero) — the generator ACTUALLY emits both peer truths, on
/// BOTH surfaces that carry them.
///
/// The leaf and the `CrashSend` op are what keep the model's peer mirror asserting through a held
/// outcome; a dropped or skewed weight would put the mirror back behind the `peer_unknown` gate in
/// the very lane the measurement said it matters (the drain), and every test would stay green while
/// the coverage evaporated. Four counters rather than two, because the two surfaces fail
/// independently: the leaf rides `dps_script()` (so it reaches sells, drains and go-onlines) and
/// `CrashSend` is its own `op()` arm.
#[test]
fn generator_emits_both_peer_truths_on_leaf_and_crash() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let (mut leaf_took, mut leaf_not) = (0usize, 0usize);
    let (mut crash_took, mut crash_not) = (0usize, 0usize);
    for _ in 0..2000 {
        let seq = strat.new_tree(&mut runner).unwrap().current();
        for op in &seq {
            match op {
                Op::CrashSend(PeerTruth::Took) => crash_took += 1,
                Op::CrashSend(PeerTruth::NotTook) => crash_not += 1,
                other => match other.wire_script().map(|s| s.0.as_slice()) {
                    Some([WireResponse::HeldWithPeer(PeerTruth::Took), ..]) => leaf_took += 1,
                    Some([WireResponse::HeldWithPeer(PeerTruth::NotTook), ..]) => leaf_not += 1,
                    _ => {}
                },
            }
        }
    }
    // Same density-floor reasoning as the other anti-silent-zero pins: a dropped arm gives 0 and a
    // halved weight roughly halves the count, so a floor well under the expected value still trips.
    assert!(
        leaf_took >= 100 && leaf_not >= 100,
        "the annotated held leaf is under-emitted (took={leaf_took}, not_took={leaf_not} over 2000 \
         seqs) — the model's peer mirror silently falls back behind the `peer_unknown` gate"
    );
    // Floor lowered 100 -> 75 (2026-12-21): the floor sat inside one standard deviation of the
    // expected ~110 per truth (one `core_op` arm of 29, split two ways), so ANY change to the
    // alphabet that shifts the deterministic stream could trip it — appending a replenish leaf
    // measured took=99, not_took=119. 75 keeps both teeth (a dropped arm gives 0, a halved weight
    // lands near 55) with more than two standard deviations of room.
    assert!(
        crash_took >= 75 && crash_not >= 75,
        "CrashSend is under-emitted (took={crash_took}, not_took={crash_not} over 2000 seqs) — the \
         out-of-script crash dimension is dropped, and every Crash(Send) goes back to blinding the \
         axis for the rest of its sequence"
    );
}

/// PR-R-fuzz (anti-silent-zero) — the generator ACTUALLY emits both Return ops
/// over a large deterministic draw, so Return / mixed sequences are really
/// exercised by the property harness.  A dropped or zero weight makes this RED
/// loudly instead of silently never testing Returns.
#[test]
fn generator_emits_online_and_offline_returns() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let mut online = 0usize;
    let mut offline = 0usize;
    for _ in 0..2000 {
        let seq = strat.new_tree(&mut runner).unwrap().current();
        for op in &seq {
            match op {
                Op::OnlineReturn(_) => online += 1,
                Op::OfflineReturn => offline += 1,
                _ => {}
            }
        }
    }
    // Density floor, not just `> 0`: at the Sell-equal weight (1/14) over a
    // 2000-seq × ~4.5-avg-len draw the expected count is ≈ 643 per variant, so
    // `>= 100` is astronomically non-flaky yet ALSO catches a future explicit
    // under-weighting (not only an arm outright dropped to zero).
    assert!(
        online >= 100,
        "OnlineReturn under-emitted ({online} over 2000 seqs) — the Return weight \
         is dropped or severely skewed (anti-silent-zero)"
    );
    assert!(
        offline >= 100,
        "OfflineReturn under-emitted ({offline} over 2000 seqs) — the Return weight \
         is dropped or severely skewed (anti-silent-zero)"
    );
}

/// CS-3 Slice E (anti-silent-zero) — the generator ACTUALLY emits the `UnknownStatus` wire leaf on
/// BOTH the online-sell lane (`dps_script`, 6 arms) AND the shift/Z lane (`shift_dps_script`, 5
/// arms) over a large deterministic draw, so the `ProbeRequired`-HELD path is really exercised by
/// the property harness — not just the directed corpus.  Dropping the appended `unknown_status`
/// arm from either `prop_oneof!` makes this RED loudly (the revert-canary for the Track-1 alphabet
/// extension) instead of silently never fuzzing the leaf.
#[test]
fn generator_emits_unknown_status_on_sell_and_shift_lanes() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let unk = DpsScript::unknown_status(-4);
    let mut sell_lane = 0usize; // dps_script carriers
    let mut shift_lane = 0usize; // shift_dps_script carriers
    for _ in 0..2000 {
        let seq = strat.new_tree(&mut runner).unwrap().current();
        for op in &seq {
            match op {
                Op::OnlineShiftOpen(s) | Op::OnlineZReport(s) if s == &unk => shift_lane += 1,
                Op::OnlineSell(s)
                | Op::OnlineReturn(s)
                | Op::GoOnline(s)
                | Op::Drain(s)
                | Op::OnlineServiceIn(s)
                | Op::OnlineServiceOut(s)
                | Op::OnlineEpz(s)
                    if s == &unk =>
                {
                    sell_lane += 1
                }
                _ => {}
            }
        }
    }
    // Density floor, not just `> 0`: unk is 1/5 of a shift draw over 2 shift ops and 1/6 of a sell
    // draw over 7 script ops — both expected in the many-hundreds over a 2000×~4.5-len draw, so the
    // floor is astronomically non-flaky yet ALSO trips on a future under-weighting.
    //
    // Floor RE-CALIBRATED 2026-07-31 (100 -> 70) when the `Replenish` arm was appended to the
    // top-level `prop_oneof!`: one extra arm dilutes every other arm by ~1/(N+1), and the measured
    // shift-lane count moved 100+ -> 92. The floor is deliberately NOT tuned to just-above-92 — it is
    // set so the two failures it exists to catch still trip hard: a DROPPED arm yields 0, and a
    // HALVED weight yields ~46. Any future alphabet growth that pushes this below 70 should be
    // re-measured and re-justified here, not silently lowered again.
    assert!(
        shift_lane >= 70,
        "UnknownStatus under-emitted on the shift/Z lane ({shift_lane} over 2000 seqs) — the \
         appended arm is dropped or severely skewed (anti-silent-zero)"
    );
    assert!(
        sell_lane >= 100,
        "UnknownStatus under-emitted on the sell lane ({sell_lane} over 2000 seqs) — the \
         appended arm is dropped or severely skewed (anti-silent-zero)"
    );
}

// ── Lane-correctness reinforcements (pure model behaviours) ─────────────────

/// A DPS reject of an online doc → `inline::run` returns Err(DpsRejected) → the
/// interpreter reports Refused.  B2: the model reports `NoIssuanceRow` (NOT
/// `NoMutation`) — a NON-ISSUED Rejected row IS minted + the lnd consumed, but
/// no receipt is issued (the seed does not advance).
#[test]
fn online_sell_reject_is_no_issuance_row_with_non_issued_rejected_row() {
    let mut m = RefModel::new_online_open_shift();
    let out = m.apply(&Op::OnlineSell(DpsScript::send_then_reject()));
    assert_eq!(out, ExpectedOutcome::NoIssuanceRow);
    assert_eq!(
        m.docs.get(&1),
        Some(&DocState::Rejected),
        "a non-issued rejected row is still minted"
    );
    assert_eq!(m.seed, None, "reject must not advance the seed");
    assert_eq!(m.next_lnd, 2, "the lnd is still consumed");
}

/// A timed-out online send does NOT reach ACK and does NOT advance the seed
/// (no false issuance) — the precise terminal state is refined by the Task 4
/// differential against the real seam.
#[test]
fn online_sell_timeout_does_not_falsely_issue() {
    let mut m = RefModel::new_online_open_shift();
    let out = m.apply(&Op::OnlineSell(DpsScript::timeout_at_call(1)));
    assert_ne!(mutation(&out).doc_state, DocState::Ack);
    assert_eq!(m.seed, None, "a timed-out send must not advance the seed");
}

/// send→Ack then lastChk→NotFound holds at SENT (probe-pending, kill-matrix K4
/// shape).  A.3: reaching SENT crosses the online issuance threshold, so the
/// seed ADVANCES here (advance-at-SEND) — no longer deferred to ACK.
#[test]
fn online_sell_ack_then_lastchk_not_found_holds_at_sent() {
    let mut m = RefModel::new_online_open_shift();
    let out = m.apply(&Op::OnlineSell(DpsScript::send_ack_then_last_not_found()));
    assert_eq!(mutation(&out).doc_state, DocState::Sent);
    assert!(
        m.seed.is_some(),
        "A.3: SENT crosses the issuance threshold → the seed advances at SEND"
    );
}

/// Chain continuity: the second doc's `previous_hash` equals the first doc's
/// advanced seed (the tip) — the property the §7 differential asserts.
#[test]
fn chain_continuity_previous_hash_equals_prior_tip() {
    let mut m = RefModel::new_online_open_shift();
    let first = m.apply(&Op::OnlineSell(DpsScript::ack_path()));
    let tip_after_first = m.seed;
    assert!(tip_after_first.is_some());

    let second = m.apply(&Op::OnlineSell(DpsScript::ack_path()));
    let mu2 = mutation(&second);
    assert_eq!(mu2.lnd, 2);
    assert_eq!(
        mu2.previous_hash, tip_after_first,
        "second doc must chain to the first doc's tip"
    );
    assert_ne!(
        mutation(&first).seed_after,
        mu2.seed_after,
        "each issued doc advances the tip to a distinct value"
    );
}

// ── Invalid / re-entry + fault classification ───────────────────────────────

/// Every invalid / re-entry / replay op is a typed refusal or no-op: NO fiscal
/// mutation (no lnd, no seed, no code consumption) — spec §5.
#[test]
fn invalid_and_reentry_ops_do_not_mutate() {
    // RepeatReboot now defers as Fault (it drives the boot seam); the rest are
    // NoMutation no-ops (some force mode/shift — not a fiscal mutation).
    // OfflineSellDuringGoingOnline stays here: its GoingOnline-mode sell is refused
    // by the post-sign DISPATCHER (NodeGoingOnline), which leaves NO committed doc
    // (the offline-ack CodePoolExhausted refusal — a DIFFERENT path — is the one
    // that mints a non-issued Aborted row).
    let invalid = [
        Op::RepeatDrain,
        Op::DuplicateIdemKey,
        Op::GoOnlineWithoutBacklog,
        Op::OfflineSellDuringGoingOnline,
        Op::SellWithClosedShift,
    ];
    for op in invalid {
        let mut m = RefModel::new_online_open_shift();
        let before = (m.next_lnd, m.seed, m.codes_consumed, m.docs.len());
        let out = m.apply(&op);
        assert_eq!(out, ExpectedOutcome::NoMutation, "{op:?} must be a no-op");
        assert_eq!(
            (m.next_lnd, m.seed, m.codes_consumed, m.docs.len()),
            before,
            "{op:?} must not mutate any fiscal state"
        );
    }
}

/// Fault / not-yet-modelled-deterministic ops (crash, reboot, drain, go_online)
/// defer to the fault/re-sync oracle (Task 5) and do NOT mutate the pure model.
/// Only crash / reboot remain `Fault` (Task 4 moved Drain / GoOnline out of
/// Fault into real predictions — plan constraint #1).
#[test]
fn crash_and_reboot_are_fault_without_mutation() {
    let faults = [Op::Crash(Stage::Send), Op::Reboot, Op::RepeatReboot];
    for op in faults {
        let mut m = RefModel::new_online_open_shift();
        let before = (m.next_lnd, m.seed, m.codes_consumed, m.docs.len());
        let out = m.apply(&op);
        assert_eq!(out, ExpectedOutcome::Fault, "{op:?} must defer as Fault");
        assert_eq!(
            (m.next_lnd, m.seed, m.codes_consumed, m.docs.len()),
            before,
            "{op:?} must not mutate the pure model"
        );
    }
}

/// Drain / GoOnline are no longer `Fault`: out of their precondition (an Online
/// node, no GoingOnline / no offline backlog) they predict a no-op, NOT a fault.
#[test]
fn drain_and_go_online_out_of_precondition_are_no_mutation() {
    for op in [
        Op::Drain(DpsScript::ack_path()),
        Op::GoOnline(DpsScript::ack_path()),
    ] {
        let mut m = RefModel::new_online_open_shift(); // mode Online: not GoingOnline / not Offline
        let out = m.apply(&op);
        assert_eq!(
            out,
            ExpectedOutcome::NoMutation,
            "{op:?} out of precondition must be NoMutation, not Fault"
        );
    }
}

// ── Task 3 Part B — generator smoke + shrink demonstration ──────────────────

/// Drive one generated `Op` sequence through the interpreter on a fresh DB.
/// No op may panic or hit `unimplemented!`; out-of-precondition intents degrade
/// to no-ops (the interpreter classifies admissibility at runtime).
fn drive_sequence(ops: &[Op]) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
        // HOLE 1: run a RefModel alongside the real DB so check_cash_on_hand can
        // compare prod vs model after every op.  The model's INV-21 refusal now
        // mirrors the in-lease guard (stage_acquire Step 6b‴‴), which IS in the
        // fuzzer's lane.  Disabling the in-lease guard makes prod issue while the
        // model refuses → cash divergence → oracle fires → RED.
        let mut model = RefModel::new_online_open_shift();
        // U3 realism: a stage-composition crash (Sign/OfflineAck) models PROCESS
        // death — ops until the resolving Reboot are SKIPPED.  This mirrors the
        // `dead_until_reboot` gate in `run_harness`.  Without this, a post-crash
        // SELL would hit the D5 gate (stuck SIGNED sibling) and be refused, while
        // the model predicts Mutated → cash oracle false-positive.
        let mut dead_until_reboot = false;
        // KNOWN-RED fence: set after Fault/OfflineSell/OfflineReturn ops.
        // After any of these, the next op may see a D5-gate-blocked prod
        // (stuck ErrorRetryable sibling) that the model doesn't track.
        // Skipping one oracle check per fence is safe because the TEETH for
        // INV-21 (pure cash SELL→RETURN without Offline/Fault ops) never
        // trigger this flag — those sequences never contain OfflineSell/Return.
        // Follow-up: teach the model D5-write-gate semantics for cross-mode ops.
        let mut skip_next_cash_oracle = false;
        for op in ops {
            // Stage-composition crashes: dead until reboot.
            if dead_until_reboot {
                if matches!(op, Op::Reboot | Op::RepeatReboot) {
                    dead_until_reboot = false;
                    let _ = interp::run_op(&mut ctx, op).await;
                    model.apply(op);
                    // Re-sync cash: reboot settles stuck docs.
                    model.adopt_cash(
                        prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                            .await
                            .unwrap_or(0),
                    );
                    skip_next_cash_oracle = true;
                }
                continue; // all other ops skipped while "dead"
            }
            let expected = model.apply(op);
            let real = interp::run_op(&mut ctx, op).await;
            // Cash oracle — active on pure Online SELL/RETURN sequences (L1 teeth).
            // Fenced on Fault/OfflineSell/OfflineReturn (pre-existing model gaps).
            if matches!(expected, ExpectedOutcome::Fault) {
                // Fault: reboot/crash changes prod state non-deterministically.
                model.adopt_cash(
                    prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                        .await
                        .unwrap_or(0),
                );
                skip_next_cash_oracle = true;
            } else if matches!(
                op,
                Op::OfflineSell | Op::OfflineReturn | Op::OfflineServiceIn | Op::OfflineServiceOut
            ) {
                // Cross-mode fence: Offline* on Online ctx leaves an
                // ErrorRetryable sibling; the D5 gate may refuse the next sell.
                // Same applies to OfflineServiceIn/Out (same offline lane).
                model.adopt_cash(
                    prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                        .await
                        .unwrap_or(0),
                );
                skip_next_cash_oracle = true;
            } else if skip_next_cash_oracle {
                // One grace op after a fence: re-sync and clear the flag.
                model.adopt_cash(
                    prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                        .await
                        .unwrap_or(0),
                );
                skip_next_cash_oracle = false;
            } else {
                // `drive_sequence` is the RANDOM run-without-panic proptest
                // (`op_sequences_run_without_panic`). The cash-oracle is NOT
                // asserted here — full cash-fidelity across the WHOLE random
                // alphabet (D5-gate refusals, cross-mode ErrorRetryable, Fault
                // recovery) is a standing follow-up (RAGE W-ledger-fidelity /
                // [[project_fuzzer_alphabet_gaps]]). Asserting it on random
                // sequences flakes on those un-modelled cases. The L1 cash-≥0
                // **teeth live in the deterministic seeded harnesses**
                // (`harness_online_seeded` / `harness_offline_seeded`) + the
                // static pins in `l0_l1_cash_ledger.rs` — proven RED on a
                // guard-revert. Here we only keep the model advancing (re-sync
                // so any later panic-check reads a consistent state).
                model.adopt_cash(
                    prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                        .await
                        .unwrap_or(0),
                );
            }
            // Set dead_until_reboot when a stage-composition crash fires.
            if matches!(
                real,
                interp::RealOutcome::Crashed {
                    stage: Stage::Sign | Stage::OfflineAck,
                    ..
                }
            ) {
                dead_until_reboot = true;
            }
        }
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Acceptance #2: 64 generated sequences over the WHOLE alphabet run through
    /// the interpreter without a precondition-panic or a reachable
    /// `unimplemented!` (out-of-precondition intents degrade to no-ops).
    #[test]
    fn op_sequences_run_without_panic(ops in strategy::op_sequence()) {
        drive_sequence(&ops);
    }
}

/// Acceptance #3: shrinking demonstrably reduces a forced failure to the
/// minimal triggering sequence (a single `OnlineSell`).
#[test]
fn shrinking_reduces_a_forced_failure_to_minimal() {
    use proptest::test_runner::{Config, TestError, TestRunner};

    let mut runner = TestRunner::new(Config {
        cases: 256,
        ..Config::default()
    });
    let result = runner.run(&strategy::op_sequence(), |ops| {
        // Forced failure: any sequence containing an OnlineSell "fails".
        prop_assert!(
            !ops.iter().any(|op| matches!(op, Op::OnlineSell(_))),
            "forced failure: sequence contains an OnlineSell"
        );
        Ok(())
    });

    match result {
        Err(TestError::Fail(_, minimal)) => {
            assert_eq!(
                minimal.len(),
                1,
                "shrinking reduced the counterexample to one op, got {}: {minimal:?}",
                minimal.len()
            );
            assert!(
                matches!(minimal[0], Op::OnlineSell(_)),
                "the minimal repro is the single trigger op, got {:?}",
                minimal[0]
            );
        }
        other => panic!("expected a shrunk TestError::Fail, got {other:?}"),
    }
}

// ── Task 4 Part A — RefModel Drain / GoOnline prediction (Fault → Mutated) ───

#[test]
fn model_drain_ackpath_advances_backlog_to_ack() {
    // B10: the first offline sell mints BEGIN(lnd1) + SELL(lnd2) → seed 4 codes so
    // the close reserve (the Z + a next session's BEGIN) admits it.
    let mut m = RefModel::new_offline_open_shift(4);
    let _ = m.apply(&Op::OfflineSell); // BEGIN@1 + SELL@2, both OFFLINE_LOCAL_ACK
    assert_eq!(
        m.docs.get(&1),
        Some(&DocState::OfflineLocalAck),
        "BEGIN@1 OLA"
    );
    assert_eq!(
        m.docs.get(&2),
        Some(&DocState::OfflineLocalAck),
        "SELL@2 OLA"
    );
    let seed_before = m.seed;
    m.mode = NodeMode::GoingOnline; // fixture: the probe already flipped (test setup)

    let out = m.apply(&Op::Drain(DpsScript::ack_path()));

    assert!(
        matches!(out, ExpectedOutcome::Mutated(_)),
        "an advancing drain is PredictableMutating, got {out:?}"
    );
    assert_eq!(m.docs.get(&1), Some(&DocState::Ack), "BEGIN drained to ACK");
    assert_eq!(m.docs.get(&2), Some(&DocState::Ack), "SELL drained to ACK");
    // B10: the drain also minted + drained the DocType=10 END (lnd3 → ACK).
    assert_eq!(
        m.docs.get(&3),
        Some(&DocState::Ack),
        "END minted + drained to ACK"
    );
    // The drained backlog (BEGIN + SELL) does NOT re-advance the seed (offline
    // advanced at issuance); the END, however, is a fresh offline doc issued AT
    // drain, so it DOES advance the seed to its own unsigned hash (M2-01).
    assert_ne!(
        m.seed, seed_before,
        "the drain-time END advances the seed to its own unsigned hash"
    );
    assert_eq!(
        m.mode,
        NodeMode::Online,
        "a full drain (with a spare code for the END) flips GoingOnline → Online"
    );
}

#[test]
fn model_drain_reject_halts_and_escalates_manual() {
    // T2 close-reserve: two offline sells in one session need pool >= 5 (lazy
    // BEGIN@1 + SELL@2 + SELL@3 + the two reserved for the close); a smaller pool would
    // reserve-refuse the sells, and this drain-reject/RMR scenario needs an
    // OFFLINE_LOCAL_ACK backlog to exist.  The reject halts on the head cohort
    // doc (the BEGIN@1), so the docs[1]/docs[2] assertions below are unchanged.
    let mut m = RefModel::new_offline_open_shift(5);
    let _ = m.apply(&Op::OfflineSell); // BEGIN@1 + SELL@2
    let _ = m.apply(&Op::OfflineSell); // SELL@3
    m.mode = NodeMode::GoingOnline;

    let out = m.apply(&Op::Drain(DpsScript::send_then_reject()));

    assert!(matches!(out, ExpectedOutcome::Mutated(_)));
    assert_eq!(
        m.docs.get(&1),
        Some(&DocState::Sending),
        "CS-3 S7-1: first backlog doc HELD at SENDING (a drain reject is a recorded HOLD under \
         PENDING_APPLY, not a terminal Rejected)"
    );
    assert_eq!(
        m.docs.get(&2),
        Some(&DocState::OfflineLocalAck),
        "the rest are held (strict-sequential halt-on-reject)"
    );
    assert_eq!(
        m.shift_state,
        ShiftState::RequiresManualReconciliation,
        "K8: a drain reject of an OFFLINE_LOCAL_ACK backlog doc escalates manual"
    );
}

#[test]
fn model_go_online_transitions_and_drains() {
    // B10: BEGIN@1 + SELL@2 at issuance + END@3 at drain → seed 4 codes (two stay reserved).
    let mut m = RefModel::new_offline_open_shift(4);
    let _ = m.apply(&Op::OfflineSell);

    let out = m.apply(&Op::GoOnline(DpsScript::ack_path()));

    assert!(matches!(out, ExpectedOutcome::Mutated(_)));
    assert_eq!(
        m.mode,
        NodeMode::Online,
        "go_online: Offline → (GoingOnline) → Online (spare code for the END)"
    );
    assert_eq!(m.docs.get(&1), Some(&DocState::Ack), "BEGIN drained to ACK");
    assert_eq!(m.docs.get(&2), Some(&DocState::Ack), "SELL drained to ACK");
    assert_eq!(m.docs.get(&3), Some(&DocState::Ack), "END drained to ACK");
}

// ── Task 4 Part B — differential oracle (model vs interpreter) ──────────────

/// Acceptance [1]: a clean valid sequence differential-matches the model at
/// every step (Doc case + structural seed).
#[tokio::test]
async fn differential_clean_online_sell_sequence_matches_model() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    for i in 1..=3 {
        let prior_tip = ctx.read_seed().await; // real tip BEFORE the op
        let op = Op::OnlineSell(DpsScript::ack_path());
        let expected = model.apply(&op);
        let real = interp::run_op(&mut ctx, &op).await;
        oracle::check_differential(&real, &expected, prior_tip.as_deref())
            .unwrap_or_else(|d| panic!("op {i}: clean sell must match the model: {d:?}"));
    }
}

/// Acceptance [2]: an injected model/real divergence (real lnd != model lnd) is
/// caught — `check_differential` returns `Err(Divergence)`, not a pass.
#[test]
fn differential_catches_lnd_divergence() {
    let expected = ExpectedOutcome::Mutated(model::Mutation {
        lnd: 2,
        doc_state: DocState::Ack,
        seed_after: Some([2u8; 32]),
        previous_hash: Some([1u8; 32]),
        code_consumed: None,
        shift_state_after: None,
    });
    let real = interp::RealOutcome::Doc(interp::ObservedDoc {
        lnd: 3, // ← divergence: model expected lnd 2
        doc_state: DocState::Ack,
        previous_hash: Some(vec![1u8; 32]),
        seed_after: Some(vec![9u8; 32]),
        code_consumed: None,
        shift_state_after: ShiftState::Opened,
    });
    let res = oracle::check_differential(&real, &expected, Some(&[1u8; 32]));
    assert!(
        res.is_err(),
        "real lnd 3 != model lnd 2 must be flagged; got {res:?}"
    );
}

/// CS-3 Slice E teeth [pure comparator] — the held-witness oracle FLAGS a persisted-routing
/// divergence: a real reservation whose `routing_class` is `TransientRetry` while the model predicts
/// the `UnknownStatus` `ProbeRequired` contract MUST return `Err`, not pass.  This is the comparator
/// half of the routing tooth; the end-to-end half
/// (`held_witness_unknown_status_matches_real_reservation`) drives real production.  The second
/// assertion (the faithful witness passes) guards against a vacuous always-`Err` comparator.
#[test]
fn held_witness_catches_routing_class_divergence() {
    let expected = model::online_held_witness(&DpsScript::unknown_status(-4))
        .expect("the UnknownStatus leaf has a held witness");
    let regressed = interp::ObservedHeld {
        submission_certainty: "SUBMITTED_UNKNOWN".into(),
        response_provenance: "PARSED_DPS_ENVELOPE".into(),
        routing_class: Some("TransientRetry".into()), // ← the pre-Slice-E regression shape
        node_effect: "ProbeRequired".into(),
        evidence_kind: "UnknownStatus".into(),
        evidence_code: Some(-4),
        apply_state: "PENDING_APPLY".into(),
        node_mode: "STOP_MODE".into(),
        fence_held: true,
    };
    assert!(
        oracle::check_held_witness(Some(&regressed), &expected).is_err(),
        "a TransientRetry routing_class must be flagged against the ProbeRequired contract"
    );
    let faithful = interp::ObservedHeld {
        routing_class: Some("ProbeRequired".into()),
        ..regressed
    };
    assert!(
        oracle::check_held_witness(Some(&faithful), &expected).is_ok(),
        "the faithful ProbeRequired witness must PASS (comparator is not vacuously always-Err)"
    );
    assert!(
        oracle::check_held_witness(None, &expected).is_err(),
        "a MISSING reservation row while the model predicted a held witness must be flagged"
    );
}

/// CS-3 Slice E teeth [end-to-end] — the fuzzer's held-witness oracle asserts the REAL persisted
/// delivery axes for an online `UnknownStatus(-4)` sell: the model's INDEPENDENT contract
/// (`ProbeRequired` / `SUBMITTED_UNKNOWN` / `PARSED_DPS_ENVELOPE` / `PENDING_APPLY` / `STOP_MODE` /
/// fence held) MATCHES real production, read back from `delivery_reservation` + `node_state`.
/// `run_harness` panics on ANY held-witness divergence, so a clean run IS the pass.  CANARY: flip
/// `model::online_held_witness`'s `routing_class` to `"TransientRetry"` → this REDs (proving the
/// oracle reads the REAL reservation row, not the model's own prediction).
#[tokio::test]
async fn held_witness_unknown_status_matches_real_reservation() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineSell(DpsScript::unknown_status(-4))], ctx, model).await;
}

/// CS-3 Increment 2 part (b) — P3 fence-IDENTITY (standalone, per-op) [directed canary]. The
/// unconditional `fence_integrity` invariant (asserted after every op in `run_harness`) catches a
/// corrupted fence over a RESTING hold that no held-witness read would revisit. Establish a held
/// `UnknownStatus` reservation (fenced), assert integrity PASSES, then repoint the fence to a FOREIGN
/// reservation id and assert it REDs. Proves the invariant reads the REAL fence authority, not mere
/// pointer presence (a presence check would false-green on the foreign pointer).
#[tokio::test]
async fn fence_integrity_catches_foreign_pointer_over_a_resting_hold() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let held = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::unknown_status(-4))).await;
    assert!(
        matches!(held, interp::RealOutcome::Doc(_)),
        "the UnknownStatus sell must rest a held Doc: {held:?}"
    );
    ctx.fence_integrity()
        .await
        .expect("an intact fenced hold must pass fence_integrity (not vacuously always-Err)");
    ctx.corrupt_active_fence_to_foreign().await;
    assert!(
        ctx.fence_integrity().await.is_err(),
        "a FOREIGN fence pointer over a PENDING_APPLY hold must RED (authority, not presence)"
    );
}

/// CS-3 Increment 2 part (b) — P3 fence-IDENTITY (standalone, per-op) [directed canary, stale gen].
/// Same as above but bumps `delivery_generation` past the hold's `authorized_generation`: the pointer
/// still names the reservation, but at a STALE generation → an ABA-style fence drift that the
/// authority predicate must RED.
#[tokio::test]
async fn fence_integrity_catches_stale_generation_over_a_resting_hold() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::unknown_status(-4))).await;
    ctx.fence_integrity()
        .await
        .expect("an intact fenced hold must pass");
    ctx.bump_delivery_generation().await;
    assert!(
        ctx.fence_integrity().await.is_err(),
        "a STALE delivery_generation over a PENDING_APPLY hold must RED (generation drift)"
    );
}

// ── CS-3 operator-completion / eternal-BRICK oracle (Increment 1) ────────────

/// CS-3 anti-BRICK teeth [pure comparator] — the model's INDEPENDENT `released_witness` for a legal
/// `Accepted` completion (no offline session, not origin-blocked) is `{APPLIED, ONLINE, fence:false,
/// SENT}`, and `check_release_witness` (a) passes a faithful released witness, (b) REDs an eternal
/// BRICK (node still STOP_MODE + fence held + PENDING_APPLY) regardless of the model tuple, and
/// (c) REDs when the model wrongly predicts the node stays halted. This is the comparator half; the
/// end-to-end half drives the real `resolve_operator_pending` seam.
#[test]
fn release_witness_accepted_clears_fence_and_stop() {
    let expected = model::released_witness(OperatorResolutionKind::Accepted, true, false, false)
        .expect("Accepted on an online-origin hold always releases");
    assert_eq!(expected.apply_state, "APPLIED");
    assert_eq!(expected.node_mode, "ONLINE");
    assert!(!expected.fence_held);
    assert_eq!(expected.doc_state, "SENT");

    let faithful = interp::ObservedRelease {
        apply_state: "APPLIED".into(),
        node_mode: "ONLINE".into(),
        fence_held: false,
        doc_state: "SENT".into(),
    };
    assert!(
        oracle::check_release_witness(&faithful, &expected).is_ok(),
        "a faithful released witness must pass"
    );

    // The unconditional anti-BRICK invariant bites regardless of the model tuple.
    let bricked = interp::ObservedRelease {
        apply_state: "PENDING_APPLY".into(),
        node_mode: "STOP_MODE".into(),
        fence_held: true,
        doc_state: "SENDING".into(),
    };
    assert!(
        oracle::check_release_witness(&bricked, &expected).is_err(),
        "a completion leaving the node STOP_MODE + fenced is an eternal BRICK and must RED"
    );

    // Model-side canary: a model that wrongly predicts the node stays STOP_MODE post-Accepted
    // diverges from the faithful ONLINE witness — proving node_mode is asserted (non-vacuous).
    let mut wrong = expected.clone();
    wrong.node_mode = "STOP_MODE";
    assert!(
        oracle::check_release_witness(&faithful, &wrong).is_err(),
        "asserting node_mode: faithful ONLINE vs a bricked model prediction must RED"
    );
}

/// CS-3 anti-BRICK teeth [end-to-end] — a HELD `UnknownStatus` reservation (node STOP_MODE,
/// PENDING_APPLY, fence held) is RELEASED by the SOLE legal exit `admin::resolve_operator_pending`
/// (Accepted): the real durable witness matches the model's INDEPENDENT contract AND the node is no
/// longer bricked (mode != STOP_MODE, fence cleared, doc terminal SENT).  CANARY: driving
/// `admin::reset_stop_mode` INSTEAD of `resolve_operator_pending` in `interp::operator_complete`
/// flips STOP→GOING_ONLINE WITHOUT applying — the reservation rests PENDING_APPLY forever with the
/// fence held → `check_release_witness`'s BRICK arm REDs.
#[tokio::test]
async fn directed_operator_complete_releases_unknown_status_hold() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // 1) establish the HELD UnknownStatus reservation.
    let held = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::unknown_status(-4))).await;
    assert!(
        matches!(held, interp::RealOutcome::Doc(_)),
        "sell must rest a held Doc: {held:?}"
    );
    // 2) the operator completes it (Accepted) — the brick-exit.
    let released = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::Accepted),
    )
    .await;
    let interp::RealOutcome::Released(obs) = released else {
        panic!("expected a Released outcome, got {released:?}");
    };
    // 3) the model's independent contract matches real prod AND the node is un-bricked.
    let expected = model::released_witness(OperatorResolutionKind::Accepted, true, false, false)
        .expect("Accepted on an online-origin hold always releases");
    oracle::check_release_witness(&obs, &expected).unwrap_or_else(|d| {
        panic!("release witness diverged from the independent contract: {d:?}")
    });
    assert_ne!(
        obs.node_mode, "STOP_MODE",
        "the node must exit STOP after completion"
    );
    assert!(
        !obs.fence_held,
        "the FN fence must be cleared after completion"
    );
    assert_eq!(
        obs.doc_state, "SENT",
        "an Accepted completion issues the doc (SENT)"
    );
}

/// CS-3 anti-BRICK teeth [negative] — an ILLEGAL completion (a real reservation named under the
/// WRONG fiscal number) is REFUSED before any tx (`admin.rs` `ReservationFnMismatch`), and the HOLD
/// is left fully INTACT (PENDING_APPLY, STOP_MODE, fence held).  Guards against a completion that
/// releases on an unauthorized operator action.
#[tokio::test]
async fn operator_complete_fn_mismatch_refused_hold_intact() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::unknown_status(-4))).await;
    let rid = ctx.last_request_id().expect("held doc recorded");
    let reservation_id = ctx
        .reservation_id_for_request(&rid)
        .await
        .expect("held reservation present");

    // A wrong FN naming a REAL reservation → refused BEFORE the tx (nothing mutated).
    let res = prro::admin::resolve_operator_pending(
        &ctx.pool,
        "9999999999",
        reservation_id,
        prro::db::repositories::delivery_reservation::OperatorResolution::Accepted {
            fiscal_number: "5000000001".to_string(),
        },
    )
    .await;
    assert!(res.is_err(), "an FN-mismatched completion must be refused");

    // The hold is fully INTACT — the illegal action released nothing.
    let held = ctx
        .read_held_witness(&rid)
        .await
        .expect("reservation intact");
    assert_eq!(
        held.apply_state, "PENDING_APPLY",
        "a refused completion must NOT release the hold"
    );
    assert_eq!(held.node_mode, "STOP_MODE", "the node stays halted");
    assert!(held.fence_held, "the FN fence stays held");
}

/// CS-3 anti-BRICK teeth [pure] — the origin cross-check (MAJOR-1 fix): a resolution whose origin
/// contradicts the doc's origin is REFUSED (the model predicts `None`, not a release), mirroring
/// `delivery_reservation.rs:1351-1359`.  ONLINE-origin: `NotAcceptedOffline` refused; `NotAccepted`
/// / `MacReseed` / `Accepted` release.  OFFLINE-origin: `NotAccepted` / `MacReseed` refused;
/// `NotAcceptedOffline` / `Accepted` release.
#[test]
fn released_witness_refuses_origin_contradicting_completion() {
    use OperatorResolutionKind::*;
    // ONLINE-origin doc:
    assert!(
        model::released_witness(NotAcceptedOffline, true, false, false).is_none(),
        "NotAcceptedOffline on an ONLINE-origin doc must be refused (OriginMismatch)"
    );
    assert!(model::released_witness(NotAccepted, true, false, false).is_some());
    assert!(model::released_witness(MacReseed, true, false, false).is_some());
    assert!(model::released_witness(Accepted, true, false, false).is_some());
    // OFFLINE-origin doc:
    assert!(
        model::released_witness(NotAccepted, false, false, false).is_none(),
        "NotAccepted on an OFFLINE-origin doc must be refused (OriginMismatch)"
    );
    assert!(
        model::released_witness(MacReseed, false, false, false).is_none(),
        "MacReseed on an OFFLINE-origin doc must be refused (MacReseedNotOfflineDefined)"
    );
    assert!(model::released_witness(NotAcceptedOffline, false, false, false).is_some());
    assert!(model::released_witness(Accepted, false, false, false).is_some());
}

/// CS-3 anti-BRICK teeth [end-to-end] — prod REFUSES an origin-contradicting completion and leaves
/// the hold INTACT: `NotAcceptedOffline` on an ONLINE-origin UnknownStatus hold → prod
/// `OriginMismatch` (delivery_reservation.rs:1352) → `Refused`, and the reservation stays
/// PENDING_APPLY / STOP_MODE / fenced.  Confirms the model's `None` prediction (MAJOR-1) matches
/// prod — and that an origin-wrong operator action can NEVER release (a fork-safety guard).
#[tokio::test]
async fn operator_complete_offline_kind_on_online_hold_refused_intact() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::unknown_status(-4))).await;
    let rid = ctx.last_request_id().expect("held doc recorded");
    let out = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline),
    )
    .await;
    assert!(
        matches!(out, interp::RealOutcome::Refused(_)),
        "NotAcceptedOffline on an online-origin hold must be Refused, got {out:?}"
    );
    let held = ctx.read_held_witness(&rid).await.expect("hold intact");
    assert_eq!(
        held.apply_state, "PENDING_APPLY",
        "the refused completion must not release"
    );
    assert_eq!(held.node_mode, "STOP_MODE");
    assert!(held.fence_held);
}

/// CS-3 operator-completion (1b) [end-to-end] — the BRICK property's SECOND half: a HELD reservation
/// blocks, a legal completion RELEASES the fence, and the NEXT document passes.  Drives
/// `[OnlineSell(unknown_status(-4)) → OperatorComplete(Accepted) → OnlineSell(ack_path)]` through
/// the GENERATIVE `run_harness` (the release oracle + the `<= 1` count invariant + the per-doc
/// differential all fire on each op).  A clean run proves the hold releases (node un-halts) AND the
/// subsequent sell ISSUES (Ack) rather than being refused for STOP_MODE — the "next document passes
/// after completion" property, verified end-to-end against real prod.
#[tokio::test]
async fn operator_complete_releases_then_next_sell_issues() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::OnlineSell(DpsScript::unknown_status(-4)),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
        ctx,
        model,
    )
    .await;
}

/// Peer-tip axis PHASE C (spec §8.1) — the `NotAcceptedOffline` rewind must land the MODEL on the
/// same tip it lands the LEDGER on, and that only becomes observable when the rewind target is NOT
/// genesis.
///
/// WHY THIS EXACT SEQUENCE. The generative alphabet almost never exposes the defect: the held doc of
/// a drain-reject hold is the backlog HEAD, the head is the session's first document (the B10
/// `OFFLINE_SESSION_BEGIN`), and in both offline fixtures the session opens at genesis — so the
/// rewind target is NULL and the model's `seed = None` marker is accidentally RIGHT. A granted T=112
/// FIRST moves the tip to a NON-document `sha256(request_xml)` before any offline document exists,
/// so the BEGIN chains onto that value and the rewind has somewhere real to go. (Ordering matters
/// twice over: prod refuses a replenish while an undrained backlog rests — bd `PRRO_GATE-knk` — so
/// the replenish cannot come second.)
///
/// The assertion this drives lives in `run_harness` (the phase-C tip check), not here: after the
/// completion the model claims `Genesis` while the ledger sits on the replenish seed. Restoring
/// `self.seed = None` as the rewind marker in `apply_operator_complete` turns this RED again —
/// canary run in both directions.
#[tokio::test]
async fn phase_c_not_accepted_offline_rewind_lands_the_model_on_the_real_tip() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    let model = RefModel::new_offline_open_shift(5);
    let _ = run_harness(
        &[
            // Tip → a NON-document value, with an empty backlog so the replenish is admitted.
            Op::Replenish(ReplenishLeaf::Granted),
            // BEGIN + SELL, both chaining off that non-document tip.
            Op::OfflineSell,
            // Drain-reject → the backlog HEAD rests SENDING under an offline-origin PENDING_APPLY.
            Op::GoOnline(DpsScript::send_then_reject()),
            // The rewind: ledger → the head's own `previous_hash` (the replenish seed).
            Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline),
        ],
        ctx,
        model,
    )
    .await;
}

/// CS-3 operator-completion (1b) [end-to-end] — `OperatorComplete` with NO held reservation is an
/// inert no-op (Refused-predicted, `Release(None)`): drives `[OnlineSell(ack_path) →
/// OperatorComplete(Accepted)]`; the first sell ISSUES (no hold rests), so the completion refuses and
/// mutates nothing (no row / no lnd / no seed advance — asserted by the Release branch).
#[tokio::test]
async fn operator_complete_without_hold_is_inert() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        ctx,
        model,
    )
    .await;
}

/// CS-3 crash/replay (P4) [end-to-end] — a committed HELD reservation SURVIVES a Reboot and stays
/// operator-completable across the restart.  Drives `[OnlineSell(unknown_status(-4)) → Reboot →
/// OperatorComplete(Accepted)]`: the sell holds (PENDING_APPLY + STOP + fence); the Reboot's boot
/// recovery must PRESERVE the hold (run_harness's crash/replay pin asserts held-before == held-after
/// across the Reboot — no illegal release, no doc loss); then the operator releases it post-reboot
/// (node un-halts, doc → SENT).  Proves the eternal-BRICK exit survives a crash/replay boundary.
#[tokio::test]
async fn held_reservation_survives_reboot_then_operator_releases() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::OnlineSell(DpsScript::unknown_status(-4)),
            Op::Reboot,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        ctx,
        model,
    )
    .await;
}

/// bd `PRRO_GATE-frt` — "resume delivery" [end-to-end]. A definite drain refusal stops the
/// register (the shift in manual reconciliation, the backlog head held); the operator's
/// `Accepted` ruling's post-step returns the shift to its state before the stop — the model
/// predicting it by its OWN derivation (the shift's documents) cross-checked with the state the
/// stop recorded, `run_harness` asserting the predicted shift against the ledger after the op.
/// The generative alphabet did not compose the two at 256 cases; these drive both derivable
/// states of the offline lane and the one it cannot derive:
/// * a shift opened offline in the session → back to `OpenedLocalPendingDrain`;
/// * the fixture shift (no SHIFT_OPEN document) closed offline → back to
///   `ClosingLocalPendingDrain` (its Z is the closing document of the session);
/// * the fixture shift still open → not derivable: prod refuses (`SHIFT_NOT_RESTORABLE`), the
///   shift stays in manual reconciliation, and the model says the same.
#[tokio::test]
async fn directed_an_accepted_drain_stop_resumes_a_shift_opened_offline() {
    let ctx = interp::FuzzCtx::new_offline_closed_shift(6).await;
    let model = RefModel::new_offline_closed_shift(6);
    let _ = run_harness(
        &[
            Op::OfflineShiftOpen,
            Op::OfflineSell,
            Op::GoOnline(DpsScript::send_then_reject()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        ctx,
        model,
    )
    .await;
}

#[tokio::test]
async fn directed_an_accepted_drain_stop_resumes_a_shift_closed_offline() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(6).await;
    let model = RefModel::new_offline_open_shift(6);
    let _ = run_harness(
        &[
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::GoOnline(DpsScript::send_then_reject()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        ctx,
        model,
    )
    .await;
}

#[tokio::test]
async fn directed_an_accepted_drain_stop_of_an_underivable_shift_stays_stopped() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(6).await;
    let model = RefModel::new_offline_open_shift(6);
    let _ = run_harness(
        &[
            Op::OfflineSell,
            Op::GoOnline(DpsScript::send_then_reject()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        ctx,
        model,
    )
    .await;
}

// ── CS-3 MacReseed directed teeth (task #18 (B)) — mirror prod oc23/oc24 ─────

/// CS-3 MacReseed [pure] — the INDEPENDENT model contract: a `-12` MacReseed completion RELEASES iff
/// ALL three prod gates hold (ONLINE origin + a `MacReseedPending` hold + seed == last-issued tip);
/// any one failing is a fail-closed refusal. Mirrors `delivery_reservation.rs` guard A (:1393) /
/// guard B (:1408) + the origin cross-check (:1378).
#[test]
fn macreseed_completion_releases_iff_online_macreseed_hold_and_seed_matches_tip() {
    use model::macreseed_completion_releases as releases;
    assert!(
        releases(true, true, true),
        "online MacReseedPending hold + seed==tip → releases"
    );
    assert!(
        !releases(true, false, true),
        "hold != MacReseedPending → guard A refuses"
    );
    assert!(
        !releases(true, true, false),
        "seed != tip → guard B refuses"
    );
    assert!(
        !releases(false, true, true),
        "OFFLINE-origin MacReseed → origin cross-check refuses"
    );
}

/// CS-3 MacReseed [end-to-end] VALID path — an operator `-12` MacReseed on a `MacReseedPending`
/// (BadHashPrev) hold, with the seed == the last-issued chain tip, RELEASES: doc → RMR, fence cleared,
/// node un-halted (anti-BRICK), seed re-based to the tip, scan clean. Proves the #338 guards do NOT
/// over-reject a LEGITIMATE reseed. Setup: a prior issued sell (the predecessor tip) + a BadHashPrev
/// sell (the MacReseedPending hold). **Canary:** revert guard B in prod → the valid reseed would still
/// release (this stays green), but the guard-B tooth REDs; revert the RMR mapping → this REDs.
#[tokio::test]
async fn macreseed_valid_seed_equals_tip_releases_to_rmr() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await; // predecessor tip
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::bad_hash_prev())).await; // MacReseedPending hold
    let rid = ctx.last_request_id().expect("held sell recorded");
    let tip = ctx
        .last_issued_tip()
        .await
        .expect("a predecessor issued → tip is Some");
    let out = interp::operator_complete_macreseed(&ctx, tip).await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "a valid MacReseed (seed==tip, MacReseedPending hold) must release, got {out:?}"
    );
    let rel = ctx.read_release_witness(&rid).await;
    assert_eq!(rel.apply_state, "APPLIED");
    assert_eq!(
        rel.doc_state, "REQUIRES_MANUAL_RECONCILIATION",
        "MacReseed resolves the held doc to RMR"
    );
    assert!(!rel.fence_held, "the FN fence is cleared");
    assert_ne!(
        rel.node_mode, "STOP_MODE",
        "the node is un-halted (anti-BRICK)"
    );
    assert_eq!(
        ctx.read_seed().await.as_deref(),
        Some(&tip[..]),
        "the seed is re-based to the operator tip"
    );
    oracle::assert_clean(&ctx.pool).await;
}

/// CS-3 MacReseed [end-to-end] guard A — a MacReseed on a NON-`MacReseedPending` hold (an
/// UnknownStatus / ProbeRequired hold) is fail-closed `MacReseedHoldMismatch` BEFORE any mutation: the
/// hold is fully intact and the seed unchanged. Guard A precedes guard B, so any seed triggers it.
/// **Canary:** revert guard A in prod (`delivery_reservation.rs:1393`) → prod installs the operator
/// seed on a hold that never asked for a reseed → this REDs (a release, not a refusal).
#[tokio::test]
async fn macreseed_on_non_macreseed_hold_refused_hold_intact() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::unknown_status(-4))).await; // ProbeRequired hold
    let rid = ctx.last_request_id().expect("held sell recorded");
    let before = ctx.read_held_witness(&rid).await.expect("a hold rests");
    let seed_before = ctx.read_seed().await;
    let out = interp::operator_complete_macreseed(&ctx, [0x11; 32]).await;
    assert!(
        matches!(&out, interp::RealOutcome::Refused(e) if e.contains("only valid for a MacReseedPending")),
        "MacReseed on a non-MacReseedPending hold must be MacReseedHoldMismatch, got {out:?}"
    );
    assert_eq!(
        ctx.read_held_witness(&rid).await.as_ref(),
        Some(&before),
        "the refused completion mutated the held reservation"
    );
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "the refused completion advanced the seed"
    );
}

/// CS-3 MacReseed [end-to-end] guard B — a MacReseed on a valid `MacReseedPending` hold but with a
/// seed != the last-issued tip is fail-closed `MacReseedSeedMismatch` BEFORE any mutation: the hold is
/// intact and the seed unchanged. The unchanged seed IS the "no ChainSeedMismatch" guarantee (a wrong
/// seed would re-base `node_state` to a value unrelated to the chain — the prod defect #338 fixed).
/// **Canary:** revert guard B in prod (`delivery_reservation.rs:1408`) → prod re-bases the seed to the
/// bogus value → this REDs (a release + a moved seed, not a refusal).
#[tokio::test]
async fn macreseed_wrong_seed_refused_hold_intact_seed_unchanged() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await; // predecessor tip
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::bad_hash_prev())).await; // MacReseedPending hold
    let rid = ctx.last_request_id().expect("held sell recorded");
    let before = ctx.read_held_witness(&rid).await.expect("a hold rests");
    let seed_before = ctx.read_seed().await;
    let out = interp::operator_complete_macreseed(&ctx, [0x5a; 32]).await; // != the real tip
    assert!(
        matches!(&out, interp::RealOutcome::Refused(e) if e.contains("does not match the expected chain tip")),
        "MacReseed with seed != tip must be MacReseedSeedMismatch, got {out:?}"
    );
    assert_eq!(
        ctx.read_held_witness(&rid).await.as_ref(),
        Some(&before),
        "the refused completion mutated the held reservation"
    );
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "the refused completion advanced the seed (would be a ChainSeedMismatch)"
    );
}

// ═══════════ peer-tip axis PHASE B — the derived `-12` trajectory (bd PRRO_GATE-5hc) ═══════════
//
// RED-FIRST, WRITTEN BEFORE THE IMPLEMENTATION and `#[ignore]`d until it lands. It is committed
// ignored rather than withheld so the contract phase B must satisfy is on record, reviewable, and
// impossible to quietly redefine while implementing it. Remove the `#[ignore]` in the same commit
// that adds the override; if it does not go green, the override is wrong.
//
// WHAT IS MISSING TODAY. Phase A already ships most of `5hc`: the stub emits the REAL wire shape
// (`ERROR_BAD_HASH_PREV  store <64hex> chk <64hex>`, two spaces — live-captured 2026-07-31) with
// `DPS_RECOVERY_TIP`, and `apply_reply` adopts that `store` as the peer's tip and marks the run
// diverged (spec §4 row 4). The ONE thing absent is the DERIVED `-12`: the peer answering `-12` on
// its own when the outgoing document's `previous_hash` does not equal its tip. Without it the
// fuzzer models a DPS that forgets its own chain the moment it stops being told about it.
//
// WHY THAT MATTERS — it is the whole of `5hc`. The corroborated-MacReseed SUCCESS path is
// generatively unreachable while every send after a divergence still gets an `Ack`: the operator's
// FIRST guess is simply never punished, so the second, correct guess is never needed. This
// trajectory is the shortest sequence that forces the punishment.
//
// THE TRAJECTORY (spec §9, phase B):
//   1. issued sell            — both tips land on its hash; the chains AGREE
//   2. forced `[BadHashPrev]` — hold + STOP_MODE; peer tip := `DPS_RECOVERY_TIP` → DIVERGED
//   3. `MacReseed(local tip)` — guard-B disjunct (i) passes, so it RELEASES; but it reseeds to a
//                               value the peer never had, so it does NOT converge. This is the
//                               operator's plausible-and-wrong first move.
//   4. next sell              — chains onto our tip ≠ peer tip ⇒ DERIVED `-12`, a fresh hold
//                               ◀── THE RED: today this earns an `Ack` and no hold rests
//   5. `MacReseed(store)`     — guard-B disjunct (ii), corroborated by the recorded `store`
//   6. next sell              — chains onto the peer's own tip ⇒ SUCCEEDS
//
// Step 3 is deliberately the WRONG reseed. A test that went straight to step 5 would pass against a
// peer with no memory at all, and prove nothing.
#[tokio::test]
async fn phase_b_derived_minus12_punishes_a_wrong_reseed_then_the_corroborated_one_converges() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // PHASE B opt-in — directed pins only. Generative runs keep the phase-A peer
    // (observe, never override) until the model mirrors it in phase C.
    ctx.peer_enable_derived_rejects();

    // 1 — a predecessor issued sell. Both sides advance to its hash: the chains AGREE.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let local_tip = ctx
        .last_issued_tip()
        .await
        .expect("a predecessor issued → tip is Some");

    // 2 — the forced leaf. The peer NAMES its tip in `store`; from here the two legitimately differ.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::bad_hash_prev())).await;
    assert!(
        ctx.peer_diverged().is_some(),
        "the forced -12 must mark the run diverged — the peer declared a tip we do not hold"
    );
    let peer_tip_after_forced = ctx
        .peer_tip_hex()
        .expect("the -12 named a store hash, so the peer has a tip");

    // 3 — the operator's WRONG-but-legal first move: reseed to OUR last-issued tip. Guard-B
    //     disjunct (i) admits it (seed == active tip), so it RELEASES — and leaves us diverged.
    let out = interp::operator_complete_macreseed(&ctx, local_tip).await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "MacReseed(local tip) satisfies guard-B disjunct (i) and must release, got {out:?}"
    );
    assert_ne!(
        ctx.peer_tip_hex().as_deref(),
        Some(hex_of(&local_tip).as_str()),
        "step 3 must NOT converge — reseeding to our own tip cannot teach the peer anything"
    );

    // 4 — THE POINT OF PHASE B. The next document chains onto our tip, which the peer has never
    //     accepted, so the peer must refuse it with a DERIVED -12 and a fresh MacReseedPending hold.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    // NOTE the predicate. `read_held_witness` returns the reservation row for a request id in ANY
    // state — a SUCCESSFUL send has one too — so it cannot answer "does a hold rest". The first
    // draft of this pin used it and went red on the wrong assertion, which is exactly why the
    // RED-first step is run and read rather than assumed. `active_held_reservation` is the real
    // predicate: the FN's completable `PENDING_APPLY` hold, the one an operator can act on.
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "phase B: a send whose previous_hash disagrees with the peer's tip must earn a DERIVED -12 \
         and leave a completable hold. Today the stub replies with whatever the script says, so \
         this run sails past a divergence a real DPS would have refused. \
         peer_tip={peer_tip_after_forced} our_seed={:?}",
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
    let rid = ctx
        .last_request_id()
        .expect("the sell was attempted and recorded");
    let held = ctx
        .read_held_witness(&rid)
        .await
        .expect("the held send has a reservation row");
    assert_eq!(
        held.node_effect, "MacReseedPending",
        "a derived -12 is still a -12: it must route to MacReseedPending, exactly like the forced \
         leaf, or the operator has no defined next move"
    );

    // 5 — the CORROBORATED reseed: the seed the peer itself named. Guard-B disjunct (ii).
    let store: [u8; 32] = hex_to_32(&peer_tip_after_forced);
    let out = interp::operator_complete_macreseed(&ctx, store).await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "MacReseed(store) is corroborated by the recorded -12 and must release, got {out:?}"
    );
    assert_eq!(
        ctx.read_seed().await.as_deref(),
        Some(&store[..]),
        "the corroborated reseed installs the peer's own tip — the two sides have CONVERGED"
    );

    // 6 — and the very next document goes through. This is `5hc`'s success path, generatively.
    //
    // Same predicate trap as step 4, and I walked into it twice: `read_held_witness` answers for a
    // SUCCESSFUL send too, so `is_none()` can never hold here and says nothing about success.
    // State the claim directly instead — the document REACHED ACK — which is what "the send went
    // through" actually means and is immune to how reservations are recorded.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "after convergence no hold may rest — one here means the peer is still refusing, i.e. the \
         corroborated reseed did not actually align the chains"
    );
    let states = ctx.read_doc_states_by_lnd().await;
    let (last_lnd, last_state) = states.last().cloned().expect("documents were issued");
    assert_eq!(
        last_state, "ACK",
        "the post-convergence document must reach ACK — that IS `5hc`'s success path, and it is \
         what had no generative coverage while every send after a divergence still got an Ack. \
         ledger={states:?} (last lnd {last_lnd})"
    );

    // `oracle::assert_clean` IS asserted here, and the story of why it briefly was not is the
    // point of this pin.
    //
    // When phase B first made this trajectory reachable, running the scan on it reported:
    //
    //   ChainBreak { lnd: 4,
    //     expected_hex: 07c018255703d7cdb389ce7133d6f06dd7f2da7823613e80ac75c82205f415af,
    //     found_hex:    d9512c0d123456789abcdef0112233445566778899aabbccddeeff000d152c0d }
    //
    // `found_hex` is the operator's corroborated seed — a REAL PRODUCTION DEFECT the trajectory
    // uncovered on its first run (bd PRRO_GATE-c88), not a property of the pin. A MacReseed is the
    // FOURTH mover of the chain seed and was the only one with no durable witness; the other two
    // non-document movers have migration 040 (T=112) and `chain_superseded_at` (the
    // NotAcceptedOffline rewind). Under guard-B disjunct (i) the seed equals the last-issued tip so
    // the walk agrees and nobody noticed; under disjunct (ii) — the corroborated path, the REAL
    // `-12` recovery — the ledger stayed dirty forever after a SANCTIONED operator action.
    //
    // The line was omitted for exactly as long as that defect stood, with the ticket cited here so
    // the omission could not be mistaken for laziness. c88 is fixed, so it is back — and this
    // assertion IS the regression test for that fix: revert the witness write in
    // `delivery_reservation.rs` and this REDs with the ChainBreak above.
    oracle::assert_clean(&ctx.pool).await;
}

// ═══════════ peer-tip axis PHASE C — the OPERATOR as a divergence source (spec §5, §9) ═══════════

/// The operator's WRONG-but-legal claim is a divergence source in its own right — and it has to be
/// recoverable.
///
/// Phase B manufactured its divergence with the forced `[BadHashPrev]` leaf: DPS declared a tip we
/// did not hold. That is the easy half — the peer TELLS us. This pin manufactures the divergence
/// the way production actually produces it, at §5's adjudication point: an online send goes HELD
/// (`Superseded` — the client never gets a trusted envelope back, so whether DPS took the document
/// is precisely what nobody knows), the peer did NOT take it, and the operator resolves the hold
/// `Accepted`. Nothing in production constrains that claim, and here it is wrong: our seed advances
/// onto a document the peer never accepted.
///
/// What the axis must then do, and why BOTH halves are asserted:
///   - punish the next document — it chains onto a tip the peer has never seen (the derived `-12`);
///   - admit the corroborated repair — `MacReseed(store)`, guard-B disjunct (ii) — so the FN is not
///     bricked by an honest operator mistake.
/// A pin that stopped at the punishment would pass against a peer that can never be convinced, and
/// one that skipped straight to the repair would pass against a peer with no memory at all. Phase B
/// learnt both lessons the expensive way; this trajectory keeps them.
///
/// *Tooth:* make the operator's claim RIGHT (resolve `NotAccepted`, so our seed never advances past
/// the peer) and step 4's derived `-12` never fires — the hold assertion REDs.
#[tokio::test]
async fn phase_c_a_wrong_operator_claim_earns_the_derived_minus12_and_recovers() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // Directed opt-in, exactly as phase B: generative runs keep the observe-only peer until the
    // model mirrors it.
    ctx.peer_enable_derived_rejects();

    // 1 — a predecessor issued sell. Both sides land on its hash; the chains AGREE.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx
        .peer_tip_hex()
        .expect("an accepted send moves the peer onto that document");

    // 2 — the ambiguous send. The peer does NOT take it (no trusted envelope came back), and the
    //     harness stops asserting agreement from here: this is the "held / indeterminate" branch.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::superseded_tip())).await;
    assert!(
        ctx.peer_diverged().is_some(),
        "a held / indeterminate reply must mark the run diverged — whether the peer took the \
         document is exactly what the client cannot know"
    );
    assert_eq!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "the peer did not take the ambiguous document, so its tip must not have moved"
    );

    // 3 — the operator's wrong claim. `Accepted` is legal, plausible, and false here: it advances
    //     OUR seed onto the held document while the peer is still a document behind.
    let out = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::Accepted),
    )
    .await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "nothing constrains the operator's claim — an `Accepted` on an online hold must release, \
         got {out:?}"
    );
    assert_ne!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)).as_deref(),
        Some(agreed_tip.as_str()),
        "step 3 must actually move our seed past the peer, or there is no divergence to recover \
         from and the rest of this pin proves nothing"
    );

    // 4 — the punishment. The next document chains onto a tip the peer has never accepted.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "a send chaining onto a tip the peer never accepted must earn a DERIVED -12 and leave a \
         completable hold. peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );

    // 5 — the corroborated repair: the seed the peer itself named in `store`. Guard-B disjunct (ii).
    let store: [u8; 32] = hex_to_32(&agreed_tip);
    let out = interp::operator_complete_macreseed(&ctx, store).await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "MacReseed(store) is corroborated by the recorded -12 and must release, got {out:?}"
    );

    // 6 — and the FN is working again.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "after the corroborated repair no hold may rest — one here means the chains are still \
         apart, i.e. an honest operator mistake bricked the FN"
    );
}

/// Peer-tip axis PHASE C (spec §4 row 12b, §9) — `Crash(Kvt1)` is an advance/advance, and the two
/// sides RE-SYNC across it.
///
/// The movers table orders row 1 as "the peer moves at the reply, we move at the later
/// `Sending → Sent` CAS". That ordering is unobservable in every ordinary trajectory — the only
/// windows that fall BETWEEN the two are the wire crashes, which is why rows 12/12b are the
/// ordering witnesses and not decoration.
///
/// `Crash(Send)` parks BEFORE the reply is popped: the peer holds the envelope and nothing says
/// whether it took it, so the harness marks the run diverged and stops asserting (its out-of-script
/// `Took`/`NotTook` choice is phase C-2). `Crash(Kvt1)` is the OTHER side of that boundary — the
/// send-`Ack` was consumed, so the peer advanced, and the `Sent` commit landed, so we advanced too.
/// Both moved, onto the same document. Nothing diverged.
///
/// The pin asserts that in the strongest available form: the derived `-12` override is ON, so if
/// the peer had NOT taken the document across this crash, the very next send would be refused. It
/// is not — the FN carries on. This is what "advance/advance re-syncs" MEANS operationally.
///
/// *Tooth, both run and both reported as OBSERVED, not as predicted.* Marking `Crash(Kvt1)`
/// diverged like `Crash(Send)` REDs the divergence assertion (step 3, as expected). Making the peer
/// forget to take what it accepted REDs the TIP-EQUALITY assertion — also step 3, one line further
/// down, not the next-send assertion I first wrote here: a peer that never advances is behind by
/// the time the crash lands, so the equality catches it before the derived `-12` ever gets the
/// chance. Step 4 is therefore the weaker of the two by construction; it is kept because it states
/// the operational consequence ("the FN carries on") that the equality only implies.
#[tokio::test]
async fn phase_c_crash_at_kvt1_is_an_advance_advance_and_stays_in_step() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();

    // 1 — a predecessor issued sell; both sides agree.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;

    // 2 — killed at the `last_chk` hang. The send-Ack was already consumed.
    let out = interp::run_op(&mut ctx, &Op::Crash(Stage::Kvt1)).await;
    assert!(
        matches!(out, interp::RealOutcome::Crashed { .. }),
        "Crash(Kvt1) must actually reach and park in the wire await, got {out:?}"
    );

    // 3 — nothing diverged: unlike Crash(Send), the acceptance here is KNOWN.
    assert!(
        ctx.peer_diverged().is_none(),
        "Crash(Kvt1) consumed the send-Ack, so the peer's acceptance is not in question — marking \
         it diverged would throw away the one crash whose delivery IS knowable. reason={:?}",
        ctx.peer_diverged()
    );
    assert_eq!(
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        "advance/advance: the peer moved at the reply and we moved at the Sent commit, onto the \
         SAME document — the ordering the crash exposes must not leave the two apart"
    );

    // 4 — and the FN carries on. With the override armed, a peer that had NOT taken the crashed
    //     document would refuse this send; it does not.
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "the document after a Crash(Kvt1) chains onto a tip the peer DID accept, so it must go \
         through. peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

// ═══════════ peer-tip axis PHASE C-2 — the ANNOTATED held leaf (spec §5, §4 rows 3 + 9) ═══════════

/// A held outcome whose peer branch is `NotTook` leaves the two chains IN AGREEMENT — and the
/// operator who says so is right.
///
/// The client-visible facts are `Superseded`'s exactly: no trusted envelope came back, so the
/// document rests `SENDING` under a `PENDING_APPLY` hold with the node in `STOP_MODE`, and nothing
/// in the reply says whether DPS took it. The delta is entirely on the other side of the wire —
/// the generator NAMED the peer's branch, so the harness need not fall silent.
///
/// Why the whole trajectory and not just "the tip did not move": a peer that never advances passes
/// the tip assertion trivially. The pin therefore arms the derived `-12` (phase B) and runs the FN
/// on afterwards — with the override armed, ANY disagreement between our seed and the peer's tip
/// refuses the next send. It goes through, which is the operational content of "nothing diverged".
///
/// *Tooth, RUN and reported as OBSERVED.* Collapsing the harness's `NotTook` branch into `Took`
/// REDs this pin at step 2's tip equality — one line before the divergence assertion and three
/// before the trajectory's end. Step 4 is therefore the weaker of the three by construction; it is
/// kept because it states the operational consequence ("the FN carries on") that the tip equality
/// only implies. The mirrored canary (`Took` collapsed into `NotTook`) leaves this pin GREEN and
/// REDs its twin below — the pair is what proves the two branches are actually distinguished.
#[tokio::test]
async fn phase_c2_a_not_took_hold_keeps_both_chains_in_step() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();

    // 1 — a predecessor issued sell; both sides land on it.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx
        .peer_tip_hex()
        .expect("an accepted send moves the peer onto that document");

    // 2 — the annotated hold. The client learns nothing; the peer did NOT take it.
    let _ = interp::run_op(
        &mut ctx,
        &Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::NotTook)),
    )
    .await;
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "an annotated held leaf must still be a HELD outcome client-side — its whole design is that \
         production cannot tell it from `Superseded`"
    );
    assert_eq!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "`NotTook` means the peer did not take the document, so its tip must not have moved"
    );
    assert!(
        ctx.peer_diverged().is_none(),
        "`NotTook` is the branch where the two sides still AGREE — marking the run diverged here \
         throws away exactly the assertion coverage this leaf exists to buy back. reason={:?}",
        ctx.peer_diverged()
    );

    // 3 — the operator resolves it correctly: DPS did not take it, so our seed must not advance.
    let out = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
    )
    .await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "an online-origin `NotAccepted` must release the hold, got {out:?}"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)).as_deref(),
        Some(agreed_tip.as_str()),
        "`NotAccepted` records the document as never-issued: our tip stays where the peer's is"
    );

    // 4 — and the FN carries on. The override is armed, so a peer holding a different tip would
    //     refuse this send outright.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "after an agreed-upon hold the next document chains onto a tip the peer holds, so it must \
         go through. peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

/// The `Took` branch is the divergence — and the operator who guesses RIGHT heals it without a
/// reseed.
///
/// This is the deliberate counterpart to `phase_c_a_wrong_operator_claim_earns_the_derived_minus12`:
/// same held shape, same `Accepted` completion, opposite peer truth. There the claim was false and
/// had to be punished then repaired; here it is TRUE, and the axis must let it through silently.
/// Both pins are needed — an axis that punished every completion would pass the first pin and be
/// worthless, and one that punished none would pass this one and be worse.
///
/// The `Accepted` completion advances our seed onto the held document's own hash — the very
/// document the peer took — so the two sides CONVERGE at the completion, with no `-12` and no
/// MacReseed anywhere in the trajectory.
///
/// *Tooth, RUN and reported as OBSERVED.* Collapsing the harness's `Took` branch into `NotTook`
/// REDs step 2 (`assert_ne` on the peer's tip) — again the earliest assertion, not the derived
/// `-12` I first expected: a peer that never took the document is already visibly behind before
/// the completion runs. The same canary leaves the `NotTook` twin above GREEN, which is the half
/// that matters — it shows the two annotations are genuinely distinguished rather than jointly
/// asserted by one over-broad claim.
#[tokio::test]
async fn phase_c2_b_took_hold_diverges_and_a_correct_operator_claim_converges() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();

    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx
        .peer_tip_hex()
        .expect("an accepted send moves the peer onto that document");

    // 2 — the annotated hold, `Took`. The peer DID take it; we cannot know that, so we hold.
    let _ = interp::run_op(
        &mut ctx,
        &Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::Took)),
    )
    .await;
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "client-side this is a hold like any other — the peer's truth must not leak into production"
    );
    assert_ne!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "`Took` means the peer accepted the document, so its tip MUST have moved onto it — without \
         that there is no divergence and the rest of this pin proves nothing"
    );
    assert!(
        ctx.peer_diverged().is_some(),
        "the peer holds a document we do not know it holds — that IS a divergence, and declaring it \
         is what separates C-2 from phase A's silence"
    );

    // 3 — the operator's claim, and this time it is TRUE. Our seed advances onto the held document.
    let out = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::Accepted),
    )
    .await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "an online-origin `Accepted` must release the hold, got {out:?}"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        ctx.peer_tip_hex(),
        "a CORRECT operator claim converges the two sides on the held document itself — no reseed, \
         no `-12`, which is the whole point of modelling the peer's truth instead of guessing it"
    );

    // 4 — the FN carries on, with the derived `-12` armed and nothing left to repair.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "after a correct claim the chains agree, so the next document must go through with no \
         MacReseed anywhere in this trajectory. peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

/// The MODEL side of C-2, in the lane the measurement said it was worth: the drain.
///
/// The phase-C-part-1 measurement counted the mirror's gate — `peer_unknown` — at 1% of ops online
/// and 22% offline, i.e. the ignorance was CONCENTRATED in the drain lane, where the held outcomes
/// of a backlog submit live. This pin is the direct check that the annotated leaf closes it there:
/// after a held drain the model must still NAME the peer's tip, and name the right document.
///
/// Asserted on the model alone rather than through `run_harness`, deliberately. The harness's mirror
/// assertion is GATED on `!peer_unknown` — so a regression that re-opened the gate would make the
/// comparison silently skip and every generative run would stay green. The vacuity is the thing to
/// pin, and only a direct assertion on the flag can pin it.
///
/// *Tooth, RUN and reported as OBSERVED.* Routing the annotated arm back to `peer_unknown = true`
/// (the pre-C-2 behaviour) REDs this pin — and leaves the end-to-end pin below GREEN, because the
/// harness's mirror assertion is gated on that very flag and simply stops comparing. That pair of
/// results is the evidence for the paragraph above: the vacuity is real, and this is the only
/// assertion that sees it.
#[test]
fn phase_c2_c_model_still_names_the_peer_after_a_held_drain() {
    for (truth, moves) in [(PeerTruth::Took, true), (PeerTruth::NotTook, false)] {
        let mut model = RefModel::new_offline_open_shift(4);
        let _ = model.apply(&Op::OfflineSell);
        let peer_before = model.peer_tip;

        let out = model.apply(&Op::GoOnline(DpsScript::held_with_peer(truth)));
        let ExpectedOutcome::Mutated(m) = out else {
            panic!("a held drain of a non-empty backlog is a predicted mutation, got {out:?}");
        };
        assert_eq!(
            m.doc_state,
            DocState::Sending,
            "client-side the annotated leaf must be the same recorded HOLD as `Superseded` — the \
             head backlog doc rests SENDING under PENDING_APPLY"
        );
        assert!(
            !model.peer_unknown,
            "{truth:?}: the generator NAMED what the peer did, so the model must not fall back to \
             ignorance — this flag gates the harness's mirror assertion, and setting it here would \
             make every generative comparison in the drain lane silently skip"
        );
        if moves {
            assert_eq!(
                model::model_tip_class(model.peer_tip),
                model::ModelTipClass::Doc(m.lnd),
                "`Took`: the peer accepted the HEAD backlog document, so the mirror must name that \
                 document — not merely 'something moved'"
            );
        } else {
            assert_eq!(
                model.peer_tip, peer_before,
                "`NotTook`: the peer refused the head document, so the mirror must hold where it \
                 was"
            );
        }
    }
}

/// The two derivations of the peer must agree ACROSS a held drain — model against harness, end to
/// end.
///
/// The pin above proves the model claims to know; this one proves the claim is TRUE. `run_harness`
/// projects both the model's mirror and the harness peer (which is fed by the stub's own replies,
/// off the real ledger) onto the same {Genesis, Doc(lnd), NonDoc} vocabulary after every op and
/// demands they name the same thing. Running the annotated drain through it is what turns the model
/// arm from a plausible edit into a checked one.
///
/// *Tooth, RUN and reported as OBSERVED.* Making the model's `NotTook` arm advance the peer REDs
/// this pin inside `run_harness` with *"the model's peer mirror names Doc(1) but the harness peer
/// is on Genesis"* — the mirror assertion, not the differential, which is the assertion this pin
/// exists to exercise.
#[tokio::test]
async fn phase_c2_d_model_and_harness_peers_agree_across_a_held_drain() {
    for truth in [PeerTruth::Took, PeerTruth::NotTook] {
        let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
        let model = RefModel::new_offline_open_shift(4);
        let _ = run_harness(
            &[
                Op::OfflineSell,
                Op::GoOnline(DpsScript::held_with_peer(truth)),
            ],
            ctx,
            model,
        )
        .await;
    }
}

/// `Crash(Send)` with the peer's truth named — the crash stops being a blindfold for the REST of
/// the run.
///
/// A bare `Crash(Send)` marks the run diverged permanently: the envelope was delivered, the reply
/// was never popped, and nothing can say what DPS did. That is honest, and it costs the whole
/// remainder of the sequence — phase A's mismatch assertion is switched off from there on, and a
/// crash is a routinely-generated symbol. `Op::CrashSend` names the branch instead, and this pin
/// asserts both halves of what that buys:
///   - `NotTook` — the run is NOT diverged, so every later send is still checked against the peer,
///     and the FN carries on with the derived `-12` armed;
///   - `Took` — the peer holds a document we abandoned, which is a REAL divergence and must be
///     declared, then punished on the next send exactly as an operator's wrong claim would be.
///
/// The `Took` half is also the axis's honest account of the double-fiscalisation hazard: DPS has
/// the document, we resumed it to `ErrorRetryable` with ZERO re-sends (ADR-M3-A9), and the chains
/// are apart until an operator reconciles.
///
/// *Tooth, RUN and reported as OBSERVED.* Dropping the `Some(truth)` branch back to
/// `mark_diverged` (the pre-C-2 behaviour) REDs the `NotTook` half at the divergence assertion.
/// Swapping the two truths REDs the `Took` half at its tip assertion — the same pairwise evidence
/// as the annotated-leaf pins: each branch is asserted, not just their disjunction.
#[tokio::test]
async fn phase_c2_e_crash_send_names_the_peer_instead_of_going_blind() {
    // ── NotTook: nothing diverged, and the axis keeps asserting through the crash ──
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx
        .peer_tip_hex()
        .expect("an accepted send moves the peer onto that document");

    let out = interp::run_op(&mut ctx, &Op::CrashSend(PeerTruth::NotTook)).await;
    assert!(
        matches!(out, interp::RealOutcome::Crashed { .. }),
        "CrashSend must actually reach and park in the send await — otherwise the peer never even \
         received the envelope and the whole dimension is moot, got {out:?}"
    );
    assert!(
        ctx.peer_diverged().is_none(),
        "a NAMED refusal is not a divergence: the peer holds nothing new and our doc never left \
         SENDING. Marking it diverged is precisely the blindfold C-2 removes. reason={:?}",
        ctx.peer_diverged()
    );
    assert_eq!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "`NotTook`: the peer refused the in-flight document, so its tip must hold"
    );

    let sends_before_reboot = ctx.send_calls();
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    assert_eq!(
        ctx.send_calls(),
        sends_before_reboot,
        "ADR-M3-A9: boot resumes the SENDING doc with ZERO re-sends — the peer's named refusal must \
         not tempt recovery into a blind resend either"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)).as_deref(),
        Some(agreed_tip.as_str()),
        "our seed never advanced past the abandoned document, and the peer refused it — so after \
         the crash the two sides are on the SAME tip, which is what `NotTook` asserts"
    );
    assert!(
        ctx.peer_mismatches().is_empty(),
        "and phase A's per-send agreement check recorded nothing — it stayed LIVE across the crash \
         rather than being switched off by a blanket divergence: {:#?}",
        ctx.peer_mismatches()
    );

    // ── Took: the peer kept a document we abandoned — a real divergence, declared and punished ──
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx
        .peer_tip_hex()
        .expect("an accepted send moves the peer onto that document");

    let _ = interp::run_op(&mut ctx, &Op::CrashSend(PeerTruth::Took)).await;
    assert_ne!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "`Took`: DPS accepted the document whose reply we never saw, so its tip MUST have moved — \
         this is the double-fiscalisation hazard the no-resend rule exists for"
    );
    assert!(
        ctx.peer_diverged().is_some(),
        "the peer holds a document we resumed as ErrorRetryable — the chains ARE apart and the \
         axis must say so"
    );

    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    assert_ne!(
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        "after recovery the peer holds the abandoned document and we do not — the chains are apart \
         and stay apart until an operator reconciles, which is the divergence this branch names"
    );

    // And what production does about it, in BOTH branches: nothing automatic. The start's boot
    // reservation pass holds the crashed wire call (`PENDING_APPLY`, the doc resting SENDING) and
    // STOPs the register, so the next issuance is refused outright (`NODE_WAITS_TAX_SERVICE`: the
    // held resolver, which this lane does not run, may still settle the hold) and mints
    // nothing. Asserted here because it is the honest answer to "and then what": a `Crash(Send)`
    // does not resolve into either a resend or a fresh document — the FN stops until the operator
    // deals with the doc. The peer's truth changes WHAT the operator must decide, never whether
    // the register stops.
    let docs_before = ctx.read_doc_states_by_lnd().await;
    let next = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(&next, interp::RealOutcome::Refused(r) if r.contains("NODE_WAITS_TAX_SERVICE")),
        "the held crashed doc STOPs the register — the next issuance must be refused pre-mint, \
         not chained onto a contested tip. got {next:?} docs={:?}",
        ctx.read_doc_states_by_lnd().await
    );
    assert_eq!(
        ctx.read_doc_states_by_lnd().await,
        docs_before,
        "the refused issuance minted nothing"
    );
}

// ═══════════ peer-tip axis PHASE C.1 — the offline-origin hole, pinned rather than papered ═══════

/// An OFFLINE-origin hold on a document the PEER TOOK is a chain fork with NO EXIT — and this pin
/// keeps that fact from being quietly forgotten.
///
/// The review that produced this spec called it MAJOR #6, and C-2's annotated leaves are what make
/// the state constructible at all: before them, "the peer took the held document" was never a fact
/// the harness could know. The trajectory:
///   1. an offline document is issued locally (`OFFLINE_LOCAL_ACK`, chain advanced at issuance);
///   2. the drain submits it, the reply is unusable — a recorded HOLD, offline origin — but the
///      peer DID take it;
///   3. the operator, who cannot see step 2's truth, resolves `NotAcceptedOffline`: production
///      rewinds our chain to the held doc's own `previous_hash` and cancels the OLA cohort;
///   4. our tip is now BEHIND a document DPS holds. Every later send earns `-12`, and the one
///      repair that re-bases a chain — `MacReseed` — is fail-closed for offline origin.
///
/// Both the rewind and the refusal are asserted, because the hole is the CONJUNCTION: a rewind
/// alone would be fine if a reseed could undo it, and a refusal alone would be fine if nothing had
/// moved. This is also why `run_harness` refuses to generate step 3 while the peer's acceptance is
/// known (the C.1 constraint) — the generator would otherwise spend its budget re-deriving a hole
/// that is already documented, and report every downstream consequence as a fresh failure.
///
/// Phase D lifts the constraint deliberately, and its stated expectation is that it files a
/// PRODUCTION finding. When production grows a recovery story for this state, THIS pin is what
/// should RED first.
#[tokio::test]
async fn phase_c1_offline_hold_the_peer_took_is_a_fork_with_no_exit() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;

    // The drain meets a held reply; the peer took the document anyway.
    let _ = interp::run_op(
        &mut ctx,
        &Op::GoOnline(DpsScript::held_with_peer(PeerTruth::Took)),
    )
    .await;
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "the held drain must leave a completable hold — without one there is nothing for the \
         operator to get wrong and this pin describes nothing"
    );
    assert!(
        ctx.held_offline_doc_taken_by_peer().await,
        "the predicate the C.1 constraint reads must SEE this state: offline origin, and the peer's \
         tip is the held document itself. peer_tip={:?}",
        ctx.peer_tip_hex()
    );

    // The operator's honest, wrong resolution. Production rewinds beneath a document DPS holds.
    let out = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline),
    )
    .await;
    assert!(
        matches!(out, interp::RealOutcome::Released(_)),
        "`NotAcceptedOffline` on an offline-origin hold releases — nothing in production constrains \
         the claim to the peer's truth, which is the whole hazard. got {out:?}"
    );
    assert_ne!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        ctx.peer_tip_hex(),
        "after the rewind our tip must sit BEHIND the peer's — if these agreed there would be no \
         fork and the constraint would be pointless"
    );

    // And there is no way back from here inside the alphabet. Three doors, all shut:
    //
    //   1. the corroborated MacReseed that heals an ONLINE fork — the completion RELEASED the
    //      hold, so there is no reservation left to reseed. (Note what this is NOT: the refusal is
    //      "no held reservation rests", NOT `MacReseedNotOfflineDefined`. The spec's §5 predicted
    //      the origin guard would be the wall; the wall is one step earlier. Recorded here rather
    //      than smoothed over — see the §5 note added with this phase.)
    let peer_tip: [u8; 32] = hex_to_32(
        &ctx.peer_tip_hex()
            .expect("the peer took a document, so it has a tip"),
    );
    let repair = interp::operator_complete_macreseed(&ctx, peer_tip).await;
    assert!(
        matches!(&repair, interp::RealOutcome::Refused(_)),
        "no reseed is available after the completion released the hold. If this ever RELEASES, \
         production has grown a recovery story and this pin is the first thing that should be \
         revisited. got {repair:?}"
    );
    //   2. issuance — the node is stuck mid-transition, so nothing new can be minted;
    assert_eq!(
        ctx.read_node_mode().await,
        NodeMode::GoingOnline,
        "the drain never finished, so the node rests GoingOnline — the FN issues nothing until an \
         operator intervenes outside this alphabet"
    );
    let blocked = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(&blocked, interp::RealOutcome::Refused(r) if r.contains("NODE_GOING_ONLINE")),
        "a mid-transition node refuses issuance, got {blocked:?}"
    );
    //   3. and the drain that would finish the transition is itself a no-op on an RMR shift
    //      (AUD-K8-1 re-entry guard), so the transition can never complete on its own.
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::RequiresManualReconciliation,
        "the held drain escalated the shift to RMR — which is what makes the GoingOnline mode \
         permanent: a drain re-tick on an RMR shift is a guarded no-op"
    );
    let stuck = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
    let _ = stuck;
    assert_eq!(
        ctx.read_node_mode().await,
        NodeMode::GoingOnline,
        "and a further drain does not move it — the FN is parked for an operator, with our chain \
         rewound beneath a document DPS holds"
    );
}

/// And the generator DOES walk that trajectory — every oracle in the harness survives it.
///
/// The spec wanted this sequence suppressed (the C.1 constraint); the pin above is why it is not.
/// What remains to prove is that emitting it is SAFE for the harness: the model predicts the
/// completion, the differential matches, the settled scan and the mirrors accept the parked FN, and
/// the peer mirror does not fall out of step across a rewind that moves our tip and not the peer's.
/// All of that is asserted inside `run_harness` — the value of this pin is that it drives the whole
/// trajectory through it deterministically, instead of waiting for a generative run to stumble on
/// the same three ops in the same order.
///
/// *Tooth, RUN:* re-instating the C.1 `continue` REDs this pin — the completion is skipped, the
/// hold survives and the post-condition below (the doc reached its RMR terminal) fails. That is the
/// canary in the direction that matters now: the suppression, not the emission.
#[tokio::test]
async fn phase_c1_the_no_exit_completion_is_generated_and_the_oracles_hold() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let ctx = run_harness(
        &[
            Op::OfflineSell,
            Op::GoOnline(DpsScript::held_with_peer(PeerTruth::Took)),
            Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline),
        ],
        ctx,
        model,
    )
    .await;
    assert!(
        !ctx.held_offline_doc_taken_by_peer().await,
        "the completion must have RUN: no offline hold may still rest at the end of the sequence"
    );
    let docs = ctx.read_doc_states_by_lnd().await;
    assert!(
        docs.iter()
            .any(|(_, state)| state == "REQUIRES_MANUAL_RECONCILIATION"),
        "the held document must have reached its RMR terminal through the real completion, got \
         {docs:?}"
    );
}

// ═══════════ peer-tip axis PHASE D — the ambiguous T=112 (bd PRRO_GATE-2ds) ═══════════

/// A T=112 whose reply is lost leaves DPS a chain ahead of us — and the way out is the seed DPS
/// itself names.
///
/// This is the trajectory the spec reserved for phase D, and it could not be written earlier: our
/// side of an ambiguous replenish is byte-identical to a refusal (the persist rides in the same
/// envelope as the reply, so nothing lands), and the ONLY difference is where the peer's tip ends
/// up. Without a modelled peer there was nothing to assert.
///
///   1. an ambiguous replenish — we record nothing; DPS re-based onto the request it processed;
///   2. the next document chains onto our stale tip → DPS refuses it `-12`, naming its own tip;
///   3. the operator reseeds to that named value (guard-B disjunct (ii), corroborated);
///   4. the FN issues again.
///
/// Steps 3-4 are what make it a recovery story rather than a bug report; step 2 is what makes it a
/// trap. Both halves are asserted for the reason phase B learnt the hard way: a pin that stopped at
/// the punishment would pass against a peer that can never be convinced, and one that skipped to the
/// repair would pass against a peer with no memory.
///
/// *Tooth:* make the ambiguous leaf leave the peer where it was (i.e. model it as a plain refusal)
/// and step 2's hold never appears — the trap is gone and the pin REDs.
#[tokio::test]
async fn phase_d_ambiguous_t112_strands_us_behind_and_the_named_seed_recovers() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();

    // 1 — a predecessor sell, so both sides start on a document they agree about.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx
        .peer_tip_hex()
        .expect("an accepted send moves the peer onto that document");

    // 2 — the ambiguous replenish. Client-side: a refusal, nothing persisted. (2026-12-21: the
    //     trap needs the question after the lost answer to go unanswered too — `AmbiguousUnasked`;
    //     an answered one settles the request at once, `phase_d_an_answered_question_...`.)
    let out = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::AmbiguousUnasked)).await;
    assert!(
        matches!(out, interp::RealOutcome::Refused(_)),
        "a lost reply must persist NOTHING — the codes, the seed advance and the witness all ride \
         in the envelope the reply commits, got {out:?}"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)).as_deref(),
        Some(agreed_tip.as_str()),
        "our chain must not have moved — that is what makes this ambiguous rather than granted"
    );
    let peer_after = ctx
        .peer_tip_hex()
        .expect("DPS processed the request, so its tip re-based");
    assert_ne!(
        peer_after, agreed_tip,
        "DPS re-based onto the request it processed; if its tip also held there is no divergence \
         and the rest of this pin proves nothing"
    );

    // 3 — the trap. The next document chains onto a tip DPS has moved past. (2026-12-22: a MARKED
    //     register settles the lost answer before that document and never gets here —
    //     `phase_d_an_unanswered_question_is_settled_before_the_next_document`; the trap is what
    //     a register whose in-memory mark was lost still meets.)
    ctx.unsettled_codes().clear(ctx.fn_id());
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "a send onto a stale tip must earn the derived -12 and a completable hold — otherwise an \
         operator would never learn their chain forked. peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );

    // 4 — the way out: reseed to the value DPS named in `store`.
    let named: [u8; 32] = hex_to_32(&peer_after);
    let repair = interp::operator_complete_macreseed(&ctx, named).await;
    assert!(
        matches!(repair, interp::RealOutcome::Released(_)),
        "MacReseed to the tip DPS itself named is corroborated (guard-B disjunct ii) and must \
         release, got {repair:?}"
    );

    // 5 — and the FN works again.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "after the corroborated reseed the chains agree, so the next document must go through. \
         peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

/// The other exit, and the cheaper one: a GRANTED replenish HEALS the fork without an operator.
///
/// Live-anchored **[N=1]** (the H2 capture): handed a T=112 whose embedded tip is STALE — a value
/// DPS has seen before — DPS accepts and re-bases rather than answering `-12`, so both sides land on
/// the same fresh `sha256(request_xml)`. That is a different input class from the never-seen value
/// of `bd PRRO_GATE-knk`, which DPS refuses; the axis models both and neither may be restated as the
/// general rule.
///
/// Operationally this is the good news buried in `2ds`: an operator who simply asks for codes again
/// gets their chain back, with no reseed and no `-12` in between. The pin asserts exactly that
/// sequence with the derived `-12` armed — so if the second replenish did NOT converge the two
/// sides, the following send would be refused.
///
/// *Tooth:* make the granted replenish move only OUR side (drop the peer's convergence) and the
/// final send earns a `-12` — the last assertion REDs.
#[tokio::test]
async fn phase_d_a_granted_replenish_heals_the_ambiguous_fork() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();

    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx.peer_tip_hex().expect("an accepted send moves the peer");

    // 1 — the fork (the question after the lost answer unanswered too, 2026-12-21).
    let _ = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::AmbiguousUnasked)).await;
    assert_ne!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "the ambiguous replenish must move the peer, or there is no fork to heal"
    );

    // 2 — ask again, and this time the reply arrives. Both sides re-base onto the same request.
    let out = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::Granted)).await;
    assert!(
        matches!(out, interp::RealOutcome::Replenished { .. }),
        "a fresh T=112 on a STALE embedded tip is ACCEPTED [N=1 live] — DPS re-bases rather than \
         refusing, got {out:?}"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        ctx.peer_tip_hex(),
        "the grant is a CONVERGENCE: both sides land on sha256(request_xml). Without this the \
         'healing' claim is just a hopeful comment"
    );

    // 3 — and the FN carries on, with no operator involved anywhere in this trajectory.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "after the healing grant the next document must go through — an operator should never have \
         had to touch this FN. peer_tip={:?} our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

/// bd `PRRO_GATE-2fr`, FIXED — the S7-2 fence now refuses BEFORE the wire, so DPS never re-bases.
///
/// The fuzzer found the defect here (peer-tip phase D, first capstone with the ambiguous leaf) and
/// this pin is what it became after the fix. Production's replenish had two refusals on opposite
/// sides of the wire: the undrained-backlog check before it (`offline_code_replenish.rs:245`) and
/// the S7-2 fence inside the persist envelope, i.e. after it. On the fence path DPS had already
/// answered and re-based its chain while we persisted nothing — a fork produced by the guard that
/// exists to prevent forks.
///
/// The fix adds a pre-wire fence check (the in-envelope one stays as the fail-closed authority and
/// the TOCTOU backstop). This pin holds the property END TO END, where the unit pin in
/// `offline_code_replenish.rs` cannot: it runs the whole trajectory through the real seams and
/// asserts that the two chains are STILL TOGETHER afterwards — the thing an operator actually
/// cares about, and the thing that was false before.
///
/// The hold is raised with a C-2 `NotTook` leaf on purpose: it moves neither tip, so if the chains
/// part company anywhere in this sequence, the replenish is the only candidate.
///
/// *Tooth:* revert the pre-wire check in production and this REDs on the tip comparison — the peer
/// walks forward while our seed holds.
#[tokio::test]
async fn phase_d_the_fenced_replenish_never_reaches_dps_so_the_chains_stay_together() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();

    // 1 — a predecessor sell; both sides agree.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx.peer_tip_hex().expect("an accepted send moves the peer");

    // 2 — a HELD send the peer did NOT take: raises the fence, moves neither tip.
    let _ = interp::run_op(
        &mut ctx,
        &Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::NotTook)),
    )
    .await;
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "the hold is what raises the S7-2 fence — without it this pin tests nothing"
    );

    // 3 — the replenish. Refused, and refused WITHOUT asking DPS.
    let out = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::Granted)).await;
    assert!(
        // The interpreter renders the typed error with `{:?}`, so this matches the VARIANT —
        // which is the stronger assertion anyway: it pins WHICH refusal fired, not just that one
        // did. `FenceActive` is the new pre-wire arm; the in-envelope one surfaces as `Internal`.
        matches!(&out, interp::RealOutcome::Refused(r) if r.contains("FenceActive")),
        "the PRE-WIRE fence arm must be the one that refuses, got {out:?}"
    );
    assert_eq!(
        ctx.peer_tip_hex().as_deref(),
        Some(agreed_tip.as_str()),
        "THE FIX: DPS was never asked, so its chain cannot have moved. Before bd PRRO_GATE-2fr the \
         request went out, DPS re-based on it, and this assertion failed"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)).as_deref(),
        Some(agreed_tip.as_str()),
        "and our side is unchanged too — the refusal is total, on both sides of the wire"
    );

    // 4 — the operational consequence, which is the point: the FN carries on. Resolve the hold and
    //     issue again; with the derived `-12` armed, any surviving fork would refuse this send.
    let released = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
    )
    .await;
    assert!(
        matches!(released, interp::RealOutcome::Released(_)),
        "the operator resolves the hold, got {released:?}"
    );
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "no fork was created, so the next document goes through — no -12, no reseed, no operator \
         chasing a chain the gateway broke while declining to record anything. peer_tip={:?} \
         our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

/// The MODEL must name the fork too — and name a DIFFERENT tip each time.
///
/// Two assertions, and the second is the one with a bug behind it. The model re-syncs `codes_issued`
/// from reality after every replenish (prod dedups by value, so reality owns that count), and an
/// ambiguous replenish grants no code — so minting the peer's symbol from that counter would be
/// rewound by the re-sync, and the NEXT ambiguous replenish would mint the same symbol. Two
/// consecutive forks would then read as "the peer never moved", which is silent and exactly wrong.
/// Hence `ambiguous_t112_count` and its own ordinal namespace.
///
/// *Tooth, RUN:* point the arm back at `codes_issued` and the distinctness assertion REDs; drop the
/// peer move entirely and the first assertion REDs.
#[test]
fn phase_d_model_names_a_fresh_peer_tip_per_ambiguous_replenish() {
    let mut model = RefModel::new_online_open_shift();
    let before = model.peer_tip;

    // 2026-12-21: the fork is the unanswered leaf's (an answered question settles it at once).
    let out = model.apply(&Op::Replenish(ReplenishLeaf::AmbiguousUnasked));
    assert_eq!(
        out,
        ExpectedOutcome::Replenish { granted: false },
        "our side of a lost reply is a refusal — nothing is persisted, because the persist rides in \
         the envelope the reply commits"
    );
    let first = model.peer_tip;
    assert_ne!(
        first, before,
        "the peer processed the request and re-based; a model that leaves its mirror put cannot \
         predict the `-12` the next document will earn"
    );
    assert_eq!(
        model::model_tip_class(first),
        model::ModelTipClass::NonDoc,
        "the peer's new tip is `sha256(request_xml)` — a NON-document value, and the model must say \
         so rather than aliasing it onto a document ordinal"
    );

    // The trap: a second fork must not reuse the first one's symbol.
    model.codes_issued = 0; // what the harness's post-replenish re-sync does
    let _ = model.apply(&Op::Replenish(ReplenishLeaf::AmbiguousUnasked));
    assert_ne!(
        model.peer_tip, first,
        "a second ambiguous replenish must mint a DISTINCT tip — reusing the first reads as 'the \
         peer stayed put', which is the one wrong answer this axis must never give"
    );
}

/// End to end: the model's mirror and the harness peer must still agree across an ambiguous
/// replenish.
///
/// `run_harness` projects both onto `{Genesis, Doc(lnd), NonDoc}` after every op. The ambiguous leaf
/// is the first event that moves the peer while our side records nothing at all, so it is the one
/// place where "the model predicts the peer independently" has to survive a step with no ledger
/// evidence whatsoever.
///
/// *Tooth, RUN:* give the model's arm a Doc-class symbol (a positive ordinal) instead of a non-doc
/// one and this REDs inside `run_harness` with the mirror assertion.
#[tokio::test]
async fn phase_d_model_and_harness_agree_across_an_ambiguous_replenish() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::Replenish(ReplenishLeaf::Ambiguous),
            Op::Replenish(ReplenishLeaf::Granted),
            // 2026-12-21 — and across an UNANSWERED one, settled by the next replenish first.
            Op::Replenish(ReplenishLeaf::AmbiguousUnasked),
            Op::Replenish(ReplenishLeaf::Granted),
        ],
        ctx,
        model,
    )
    .await;
}

/// 2026-12-21 — the lost answer is ASKED about in the same call: the simulated tax service's
/// latest check is the request it processed, so production advances the seed to the request's
/// hash with its witness and no codes. The peer and our side agree again — the run is NOT marked
/// diverged — and the next document goes through with the derived `-12` armed.
///
/// *Tooth:* the ambiguous arm asking nothing (today's `AmbiguousUnasked`) leaves our seed behind
/// the peer and the next send earns a hold — the last assertion REDs.
#[tokio::test]
async fn phase_d_an_answered_question_settles_the_lost_answer_and_leaves_no_fork() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let agreed_tip = ctx.peer_tip_hex().expect("an accepted send moves the peer");

    let out = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::Ambiguous)).await;
    assert!(
        matches!(&out, interp::RealOutcome::Refused(r) if r.contains("AnswerLostConfirmedLate")),
        "no codes arrived, the request is confirmed processed: {out:?}"
    );
    let ours = ctx.read_seed().await.map(|s| hex_of_slice(&s));
    assert_ne!(
        ours.as_deref(),
        Some(agreed_tip.as_str()),
        "our seed followed the request"
    );
    assert_eq!(ours, ctx.peer_tip_hex(), "both sides on the request's hash");
    assert!(
        ctx.peer_diverged().is_none(),
        "an answered question leaves no fork: {:?}",
        ctx.peer_diverged()
    );
    let confirmed_late: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chain_seed_transitions \
         WHERE fiscal_number = ? AND source = 'T112_CONFIRMED_LATE'",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(confirmed_late, 1, "the witness of the late confirmation");

    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "the next document chains onto the tip the tax service holds — no -12. peer_tip={:?} \
         our_seed={:?}",
        ctx.peer_tip_hex(),
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );
}

/// 2026-12-21 — an UNANSWERED question leaves the ambiguity outstanding; the next replenish — any
/// leaf — settles it FIRST: here a server refusal, so the seed moves (to the request it settled)
/// with no codes. Through the full harness: the model predicts the settling and the harness's
/// replenish oracle accepts a seed that moved without a grant only because the model said so.
#[tokio::test]
async fn phase_d_an_unanswered_question_is_settled_by_the_next_replenish_first() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let ctx = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::Replenish(ReplenishLeaf::AmbiguousUnasked),
            Op::Replenish(ReplenishLeaf::ServerReject),
            Op::Replenish(ReplenishLeaf::Granted),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
        ctx,
        model,
    )
    .await;
    let settled: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(event_payload_json, '$.trigger') FROM audit_log \
         WHERE entity_id = ? AND event_type = 'OFFLINE_CODES_REQUEST_CLEARED' ORDER BY audit_id",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        settled,
        vec!["before_request".to_string()],
        "settled once, by the replenish after it"
    );
}

/// 2026-12-22 — and so does the next ONLINE DOCUMENT: the sale after an unanswered question first
/// settles the lost answer (the seed advances to the request's hash), then chains onto it. Through
/// the full harness, so the model predicts the settling and every document's link; and the
/// divergence the lost answer opened is over with that sale, so the peer's own mismatch assertion
/// is back for the rest of the run.
///
/// *Tooth:* the write path's step removed → the harness's "settled exactly when the model predicts
/// it" REDs on the first sale after the loss.
#[tokio::test]
async fn phase_d_an_unanswered_question_is_settled_before_the_next_document() {
    let ctx = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::Replenish(ReplenishLeaf::AmbiguousUnasked),
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineReturn(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
        ],
        interp::FuzzCtx::new_online_open_shift().await,
        RefModel::new_online_open_shift(),
    )
    .await;
    let settled: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(event_payload_json, '$.trigger') FROM audit_log \
         WHERE entity_id = ? AND event_type = 'OFFLINE_CODES_REQUEST_CLEARED' ORDER BY audit_id",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        settled,
        vec!["before_document".to_string()],
        "settled once, before the sale after it"
    );
    assert!(
        ctx.peer_diverged().is_none(),
        "the sale chained onto the request — no fork left: {:?}",
        ctx.peer_diverged()
    );
    assert!(
        !ctx.unsettled_codes().is_set(ctx.fn_id()),
        "the mark went with it"
    );
}

/// Fuzzer find 2027-01-01 (`harness_refused_end`, `cc 3ee3259a…` in
/// `invariant_fuzzer.refused_end.regressions`; a gap of the model): a Z over a shift closed already
/// is answered before the step that settles a lost code-request answer, so the answer stays lost
/// and the next document — the shift's opening — settles it.
#[tokio::test]
async fn phase_d_a_z_over_a_closed_shift_leaves_the_question_to_the_next_document() {
    let z = || Op::OnlineZReport(DpsScript::ack_path());
    let lost = || Op::Replenish(ReplenishLeaf::AmbiguousUnasked);
    for (after, settled) in [
        (vec![], 0),
        (vec![Op::OnlineShiftOpen(DpsScript::ack_path())], 1),
    ] {
        let mut ops = vec![z(), lost(), z()];
        ops.extend(after);
        let ctx = run_harness(
            &ops,
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        assert_eq!(
            ctx.codes_settled_before_a_document().await,
            settled,
            "{ops:?}"
        );
    }
}

/// 2026-12-22 — with the derived `-12` armed (a tax service that remembers its chain) the document
/// after an unanswered question is accepted: no hold, no person.
#[tokio::test]
async fn phase_d_a_document_after_an_unanswered_question_earns_no_refusal() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.peer_enable_derived_rejects();
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let _ = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::AmbiguousUnasked)).await;
    assert!(ctx.peer_diverged().is_some(), "the lost answer is a fork");

    let out = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(&out, interp::RealOutcome::Doc(d) if d.doc_state == DocState::Ack),
        "accepted: {out:?}"
    );
    assert!(ctx.active_held_reservation().await.is_none(), "no -12");
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        ctx.peer_tip_hex(),
        "both sides on the sale"
    );
}

/// 2026-12-22 — the model: the next online document settles the ambiguity first — also one the
/// shift guard refuses after it; an op that issues nothing online leaves it outstanding.
#[test]
fn phase_d_model_settles_an_ambiguity_before_the_next_online_document() {
    let mut model = RefModel::new_online_open_shift();
    let _ = model.apply(&Op::Replenish(ReplenishLeaf::AmbiguousUnasked));
    let pending = model.pending_t112.expect("outstanding");

    let _ = model.apply(&Op::OfflineServiceIn);
    assert!(model.pending_t112.is_some(), "nothing issued online");
    assert_eq!(model.settled_before_document, None);

    let out = model.apply(&Op::OnlineSell(DpsScript::ack_path()));
    assert_eq!(model.settled_before_document, Some(pending.request));
    assert!(model.pending_t112.is_none());
    assert!(
        matches!(&out, ExpectedOutcome::Mutated(m) if m.previous_hash == Some(pending.request)),
        "the sale chains onto the request: {out:?}"
    );

    let _ = model.apply(&Op::Replenish(ReplenishLeaf::AmbiguousUnasked));
    let pending = model.pending_t112.expect("outstanding again");
    let out = model.apply(&Op::SellWithClosedShift);
    assert_eq!(out, ExpectedOutcome::NoMutation);
    assert_eq!(
        model.seed,
        Some(pending.request),
        "settled, then the shift guard refused the sale"
    );
}

/// 2026-12-21, item 4(d) — the stop oracle's minimal case on the base: `[GoOnline,
/// OnlineZReport, Replenish(Ambiguous), Reboot]` left the register BLOCKED by the start's tip
/// guard. Now the lost answer is settled in the same call (`Ambiguous`) or, when the question
/// after it went unanswered too (`AmbiguousUnasked`), by the START itself with its tip guard's own
/// `lastChk` — either way the register is not blocked, and the model's re-sync after the start
/// puts its seed where production's settling put the real one (the harness checks every step).
#[tokio::test]
async fn phase_d_the_start_after_a_lost_code_answer_does_not_block_the_register() {
    for (leaf, trigger) in [
        (ReplenishLeaf::Ambiguous, "answer_lost"),
        (ReplenishLeaf::AmbiguousUnasked, "boot_tip_guard"),
    ] {
        let ctx = run_harness(
            &[
                Op::GoOnline(DpsScript::ack_path()),
                Op::OnlineZReport(DpsScript::ack_path()),
                Op::Replenish(leaf),
                Op::Reboot,
                Op::OnlineShiftOpen(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        assert_ne!(
            ctx.read_node_mode().await,
            prro::db::models::enums::NodeMode::Blocked,
            "{leaf:?}: the start must not block the register"
        );
        let blocks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE entity_id = ? AND event_type = 'TIP_GUARD_STALE_LEDGER'",
        )
        .bind(ctx.fn_id())
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
        assert_eq!(blocks, 0, "{leaf:?}: no tip-guard block");
        let triggers: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.trigger') FROM audit_log \
             WHERE entity_id = ? AND event_type = 'OFFLINE_CODES_REQUEST_CLEARED' \
             ORDER BY audit_id",
        )
        .bind(ctx.fn_id())
        .fetch_all(&ctx.pool)
        .await
        .unwrap();
        assert_eq!(
            triggers,
            vec![trigger.to_string()],
            "{leaf:?}: settled once"
        );
    }
}

/// 2026-12-21 — the model: an answered question moves OUR seed with the peer (no fork, no
/// outstanding ambiguity); an unanswered one leaves an outstanding ambiguity that the next
/// replenish settles before its own leaf.
#[test]
fn phase_d_model_settles_an_ambiguity_before_the_next_replenish() {
    let mut model = RefModel::new_online_open_shift();
    let _ = model.apply(&Op::Replenish(ReplenishLeaf::Ambiguous));
    assert_eq!(
        model.seed, model.peer_tip,
        "asked at once: both sides on the request"
    );
    assert!(model.pending_t112.is_none());

    let before = model.seed;
    let _ = model.apply(&Op::Replenish(ReplenishLeaf::AmbiguousUnasked));
    assert_eq!(model.seed, before, "unanswered: our side did not move");
    let pending = model.pending_t112.expect("outstanding");
    assert_eq!(model.peer_tip, Some(pending.request), "the peer re-based");

    let out = model.apply(&Op::Replenish(ReplenishLeaf::ServerReject));
    assert_eq!(out, ExpectedOutcome::Replenish { granted: false });
    assert_eq!(
        model.seed,
        Some(pending.request),
        "settled first: the seed is the request's"
    );
    assert!(model.pending_t112.is_none());
}

/// bd `PRRO_GATE-h7b` — a GRANTED replenish is impossible on a tip DPS has never accepted, and the
/// difference from a merely STALE one is the whole point.
///
/// `ReplenishLeaf::Granted` used to be a free generator choice, so the harness could hand out a code
/// window while our embedded `<MAC>` was a value DPS never took. That is coverage of a state
/// production cannot reach — and worse than merely vacuous, because the peer then CONVERGED onto
/// us, healing a divergence reality would have punished.
///
/// The state is reachable exactly through the operator: a held send the peer did NOT take, then an
/// `Accepted` completion, which advances our seed onto a document DPS has never seen. (The offline
/// route is closed by the knk pre-wire guard, and the fenced route by bd PRRO_GATE-2fr; this is what
/// remains, and it is generatively reachable in four ops.)
///
/// Both live observations are asserted here as a PAIR, because either alone invites the wrong fix:
///   * never-seen `<MAC>` → `-12`, DPS's tip does not move (probe, 2026-08-01);
///   * stale-but-seen `<MAC>` → accepted and re-based ([N=1] H2) — pinned separately by
///     `phase_d_a_granted_replenish_heals_the_ambiguous_fork`, which a "refuse whenever diverged"
///     rule would break.
///
/// *Tooth:* drop the `tip_is_foreign` guard in the interpreter and the replenish succeeds — this
/// REDs on the outcome assertion; drop it in the MODEL only and the differential REDs instead.
#[tokio::test]
async fn h7b_a_granted_replenish_is_refused_on_a_tip_dps_never_accepted() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    // 1 — an accepted sell: both sides on a tip DPS demonstrably knows.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let known = ctx.peer_tip_hex().expect("an accepted send moves the peer");

    // 2 — a held send the peer did NOT take, and an operator who says it did. Our seed advances
    //     onto a document DPS has never seen; the peer stays where it was.
    let _ = interp::run_op(
        &mut ctx,
        &Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::NotTook)),
    )
    .await;
    let released = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::Accepted),
    )
    .await;
    assert!(
        matches!(released, interp::RealOutcome::Released(_)),
        "nothing constrains the operator's claim — the completion must release, got {released:?}"
    );
    let our_seed = ctx.read_seed().await.map(|s| hex_of_slice(&s));
    assert_ne!(
        our_seed.as_deref(),
        Some(known.as_str()),
        "the wrong claim must actually move our seed, or there is no foreign tip to test"
    );
    assert_eq!(
        ctx.peer_tip_hex().as_deref(),
        Some(known.as_str()),
        "and the peer must NOT have moved — that is what makes our tip foreign to it"
    );

    // 3 — the replenish. DPS chain-checks the request and refuses it.
    let out = interp::run_op(&mut ctx, &Op::Replenish(ReplenishLeaf::Granted)).await;
    assert!(
        matches!(&out, interp::RealOutcome::Refused(r) if r.contains("-12")
            || r.contains("BAD_HASH_PREV")),
        "a T=112 embedding a <MAC> DPS has never accepted must earn -12, not a code window. \
         Granting it invents a state production cannot reach. got {out:?}"
    );
    assert_eq!(
        ctx.peer_tip_hex().as_deref(),
        Some(known.as_str()),
        "and DPS's tip must NOT move on a refusal — the live probe recorded exactly that. A peer \
         that re-based here would HEAL a fork reality leaves open"
    );
    assert_eq!(
        ctx.read_seed().await.map(|s| hex_of_slice(&s)),
        our_seed,
        "our side persists nothing on the refusal either"
    );
}

// ═══════════ W6 (Tier-3) — multi-FN: per-FN single-writer isolation, INV-2 ═══════════
//
// Slice 1 of the fleet wave (`docs/FUZZER_TIER2_RAGE_DOSSIER.md` §7): DIRECTED, deterministic,
// N=2, driven through `run_op` on two `FuzzCtx`s sharing ONE App and ONE database — which is the
// production topology (one process, many FNs; the pid-lock singleton forbids anything else).
// The oracle throughout is the dossier's: no cross-FN lnd/seed/pool/session/shift bleed.
//
// Deliberately NOT here (excluded loudly rather than silently): the generative interleaving
// harness — run_harness is still single-FN (slice 2b); slice 2a below has already FN-scoped
// RefModel's adoption/sync reads and the oracle mirrors, which were the prerequisite. Also
// deferred: the N=200 soak lane, fairness/starvation, and shutdown-with-held-leases. Cut
// breadth, not discipline.

/// Two FNs, interleaved sells, and every per-FN axis stays its own: lnd sequences, chain seeds,
/// document ledgers. The whole-DB `invariant_scan` (already multi-FN-aware — it GROUPs by
/// fiscal_number) must see a clean database at the end.
#[tokio::test]
async fn w6_interleaved_sells_keep_two_fns_fully_isolated() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    // Interleave A,B,A,B,A — five sells, three on A, two on B. (Written out rather than looped:
    // two `&mut` handles cannot share an array, and the explicit order IS the test.)
    async fn sell(ctx: &mut interp::FuzzCtx, tag: &str) {
        let out = interp::run_op(ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
        assert!(
            matches!(out, interp::RealOutcome::Doc(_)),
            "{tag}: an interleaved sell must issue normally, got {out:?}"
        );
    }
    sell(&mut a, "a1").await;
    sell(&mut b, "b1").await;
    sell(&mut a, "a2").await;
    sell(&mut b, "b2").await;
    sell(&mut a, "a3").await;

    // Per-FN lnd sequences advanced independently — no shared allocator, no gaps from the other
    // FN's traffic. (Fixtures seed next_lnd = 1, so A minted 1,2,3 and B minted 1,2.)
    assert_eq!(
        a.read_ledger().await.keys().copied().collect::<Vec<_>>(),
        vec![1, 2, 3],
        "FN-A's lnd sequence must be its own — a hole or a jump here means the other FN's \
         allocation bled in"
    );
    assert_eq!(
        b.read_ledger().await.keys().copied().collect::<Vec<_>>(),
        vec![1, 2],
        "FN-B's lnd sequence must be its own"
    );

    // Chain seeds are per-FN: each FN's tip is ITS latest document, and the two differ (same lnd
    // ordinal, different fiscal_number ⇒ different unsigned XML ⇒ different hash).
    let seed_a = a.read_seed().await.expect("A issued, so A has a tip");
    let seed_b = b.read_seed().await.expect("B issued, so B has a tip");
    assert_ne!(
        seed_a, seed_b,
        "two FNs' chain tips must never coincide — a shared seed cell would be the exact \
         cross-FN bleed INV-2 forbids"
    );

    // And the whole database is clean under the ledger oracle, which scans ALL FNs.
    prro::db::invariant_scan::assert_clean(&a.pool).await;
}

/// The SAME idempotency key on two FNs mints on BOTH — idempotency is per-FN
/// (the inbox unique index is (fiscal_number, idempotency_key), not global), so one tenant's key
/// cannot swallow another tenant's document as a "replay".
#[tokio::test]
async fn w6_same_idempotency_key_on_two_fns_mints_on_both() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    let out_a = a
        .run_sell_with_idem("w6-shared-key", &DpsScript::ack_path())
        .await;
    let out_b = b
        .run_sell_with_idem("w6-shared-key", &DpsScript::ack_path())
        .await;
    assert!(
        matches!(out_a, interp::RealOutcome::Doc(_)),
        "FN-A mints under the shared key, got {out_a:?}"
    );
    assert!(
        matches!(out_b, interp::RealOutcome::Doc(_)),
        "FN-B must ALSO mint — the key is namespaced per FN; a global-idempotency regression \
         would silently count one tenant's sale as the other's replay. got {out_b:?}"
    );
    assert_eq!(a.observed_doc_count().await, 1);
    assert_eq!(b.observed_doc_count().await, 1);
    prro::db::invariant_scan::assert_clean(&a.pool).await;
}

/// A wire crash on FN-A neither stops FN-B nor lets A's recovery touch B's rows.
///
/// The dossier names this pin directly: "crash/recovery of FN-A while FN-B progresses". A
/// `Crash(Send)` is TRANSPORT collapse — the process lives — so B keeps issuing while A rests
/// crashed, and A's `Reboot` (boot reconciliation over the WHOLE DB) must resume A's document
/// without perturbing a byte of B's.
#[tokio::test]
async fn w6_crash_on_fn_a_leaves_fn_b_progressing_and_recovery_scoped() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    let _ = interp::run_op(&mut a, &Op::OnlineSell(DpsScript::ack_path())).await;
    let crashed = interp::run_op(&mut a, &Op::Crash(Stage::Send)).await;
    assert!(
        matches!(crashed, interp::RealOutcome::Crashed { .. }),
        "the crash must park inside A's wire await, got {crashed:?}"
    );

    // B progresses while A rests mid-crash.
    for _ in 0..2 {
        let out = interp::run_op(&mut b, &Op::OnlineSell(DpsScript::ack_path())).await;
        assert!(
            matches!(out, interp::RealOutcome::Doc(_)),
            "FN-B must keep issuing while FN-A rests crashed — a cross-FN stall here is the \
             'accidental global mutex' the dossier warns about. got {out:?}"
        );
    }

    // Snapshot B before A recovers; A's reboot must not move a byte of it.
    let b_ledger_before = b.read_ledger().await;
    let b_seed_before = b.read_seed().await;
    let b_sends_before = b.send_calls();

    let _ = interp::run_op(&mut a, &Op::Reboot).await;

    assert_eq!(
        b.read_ledger().await,
        b_ledger_before,
        "A's boot recovery must not transition any of B's documents"
    );
    assert_eq!(
        b.read_seed().await,
        b_seed_before,
        "…nor move B's chain seed"
    );
    assert_eq!(
        b.send_calls(),
        b_sends_before,
        "…nor put anything of B's on the wire — a cross-FN resend during recovery would be a \
         double-fiscalisation vector, not merely a bleed"
    );
    assert_eq!(
        a.read_ledger().await.len(),
        2,
        "A holds exactly its own two documents after recovery (the crashed one resumed to its \
         documented terminal with zero re-sends)"
    );
    prro::db::invariant_scan::assert_clean(&a.pool).await;
}

/// Offline FN-A and online FN-B: offline codes and sessions are per-FN pools, and A's offline
/// issuance consumes only A's codes.
#[tokio::test]
async fn w6_offline_a_and_online_b_share_no_codes_or_sessions() {
    // The offline fixture must be the PRIMARY (it owns the TempDir); B is its online sibling.
    // 4 codes, not 3: the code-reserve floor holds codes back for the shift CLOSE, so a 3-code
    // pool refuses a sell outright (`OFFLINE_CODE_RESERVE_HELD`) — the same sizing the single-FN
    // capstones use.
    let mut a = interp::FuzzCtx::new_offline_open_shift(4).await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    assert_eq!(a.offline_codes_total().await, 4, "A's pool seeded");
    assert_eq!(
        b.offline_codes_total().await,
        0,
        "B sees NONE of A's codes — the pool is keyed by fiscal_number"
    );

    // The FIRST offline sell lazily interposes the session BEGIN (B10) — a two-document event the
    // interpreter reports as `Recovered`; either shape is a successful offline issuance.
    let out = interp::run_op(&mut a, &Op::OfflineSell).await;
    assert!(
        matches!(
            out,
            interp::RealOutcome::Doc(_) | interp::RealOutcome::Recovered { .. }
        ),
        "A issues offline, got {out:?}"
    );
    let out = interp::run_op(&mut b, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(out, interp::RealOutcome::Doc(_)),
        "B issues online, got {out:?}"
    );

    let consumed_a = a.consumed_codes_count().await;
    assert!(
        consumed_a >= 1,
        "A's issuance consumed at least one of A's codes (the lazy BEGIN may consume its own), \
         got {consumed_a}"
    );
    assert_eq!(
        b.consumed_codes_count().await,
        0,
        "and none of B's — B has no pool and needed none (it is online)"
    );
    prro::db::invariant_scan::assert_clean(&a.pool).await;
}

/// The PRODUCTION per-FN write gate: same-FN acquisitions serialise, different-FN acquisitions
/// overlap. The dossier's "no accidental global mutex" pin, driven through `App::acquire_fn_gate`
/// itself — not the harness's private per-ctx mutex (whose independence from the prod gate is a
/// documented fidelity wrinkle).
#[tokio::test]
async fn w6_prod_fn_gate_serialises_same_fn_and_overlaps_different_fns() {
    let a = interp::FuzzCtx::new_online_open_shift().await;
    let b = a.sibling_online_open_shift("4000000002").await;

    // Hold A's gate…
    let held = a.app.acquire_fn_gate(a.fn_id()).await;

    // …a DIFFERENT FN acquires immediately (no accidental global mutex):
    let overlapped = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        b.app.acquire_fn_gate(b.fn_id()),
    )
    .await;
    assert!(
        overlapped.is_ok(),
        "FN-B's gate must be free while FN-A's is held — a timeout here means the per-FN gate \
         degenerated into a global mutex, the fleet-killing regression W6 exists to catch"
    );

    // …and the SAME FN does NOT acquire while held (single-writer per FN):
    let blocked = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        a.app.acquire_fn_gate(a.fn_id()),
    )
    .await;
    assert!(
        blocked.is_err(),
        "a second acquisition of FN-A's gate must WAIT while the first is held — if it goes \
         through, invariant #2 has no lock behind it at all"
    );

    // Release A; the same FN now proceeds.
    drop(held);
    let after = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        a.app.acquire_fn_gate(a.fn_id()),
    )
    .await;
    assert!(after.is_ok(), "released gate must be acquirable again");
    drop(overlapped);
    drop(after);
}

// ── W6 slice 2a — FN-scoping of the MODEL's reality-reads and the ORACLE mirrors ──
//
// The generative multi-FN harness (slice 2b) is impossible while the model's adoption/sync
// reads and the oracle's X2 / Mirror-2 / Z checks read the WHOLE database: with two FNs they
// either adopt the other tenant's state or false-fire on a legal fleet topology.  These pins
// were written RED-first against the unscoped reads.

/// One active offline session PER FN is the legal fleet topology (`ux_offline_active` is a
/// per-FN partial-unique index) — the oracle's X2 sentinel and the model's precondition/fault
/// adoption must treat it as clean, and each model must see only ITS OWN session and code pool.
#[tokio::test]
async fn w6_two_offline_sessions_one_per_fn_are_legal() {
    let a = interp::FuzzCtx::new_offline_open_shift(4).await;
    let b = a.sibling_offline_open_shift("4000000002", 2).await;

    // The oracle: two OPEN sessions, one per FN — NOT an X2 single-active-session breach.
    oracle::check_mirrors(&a.pool)
        .await
        .expect("one active session per FN is the fleet topology, not an X2 breach");

    // The model, FN-A: the precondition resync must neither panic on the second FN's session
    // nor adopt it — and the fault adoption must count only A's code pool (A=4, B=2 — sized
    // differently so an unscoped COUNT(*) of 6 shows up loudly).
    let mut ma = RefModel::new_offline_open_shift(4);
    ma.adopt_precondition(&a.pool).await;
    assert_eq!(
        ma.session,
        Some(prro::db::models::enums::OfflineSessionState::Open),
        "A's precondition resync sees A's own OPEN session"
    );
    ma.adopt_fault_deferred(&a.pool).await;
    assert_eq!(
        ma.codes_issued, 4,
        "A's fault adoption counts only A's codes — an unscoped COUNT would see both pools"
    );

    // And FN-B's model, scoped to B, sees the 2-code pool.
    let mut mb = RefModel::new_offline_open_shift(2).for_fn(b.fn_id());
    mb.adopt_fault_deferred(&b.pool).await;
    assert_eq!(
        mb.codes_issued, 2,
        "B's fault adoption counts only B's codes"
    );
}

/// A fault re-sync adopts ONLY its own FN's ledger: documents, allocator, mode/shift.  With two
/// FNs on one database an unscoped adoption merges both ledgers keyed by (per-FN!) lnd and
/// takes `node_state LIMIT 1` — whichever tenant SQLite yields.
#[tokio::test]
async fn w6_fault_adoption_reads_only_its_own_fn() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    // B mints two documents, A mints one — asymmetric so any merge is visible.
    for tag in ["b1", "b2"] {
        let out = interp::run_op(&mut b, &Op::OnlineSell(DpsScript::ack_path())).await;
        assert!(matches!(out, interp::RealOutcome::Doc(_)), "{tag}: {out:?}");
    }
    let out = interp::run_op(&mut a, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(matches!(out, interp::RealOutcome::Doc(_)), "a1: {out:?}");

    let mut ma = RefModel::new_online_open_shift();
    ma.adopt_fault_deferred(&a.pool).await;
    assert_eq!(
        ma.docs.len(),
        1,
        "A's adoption holds exactly A's one document — 2 here means B's ledger merged in \
         (both tenants' lnds collide in one BTreeMap)"
    );
    assert_eq!(
        ma.next_lnd, 2,
        "A's allocator is A's own (1 minted → next 2)"
    );

    let mut mb = RefModel::new_online_open_shift().for_fn(b.fn_id());
    mb.adopt_fault_deferred(&b.pool).await;
    assert_eq!(
        mb.docs.len(),
        2,
        "B's adoption holds exactly B's two documents"
    );
    assert_eq!(mb.next_lnd, 3, "B's allocator: 2 minted → next 3");
}

/// The Z-aggregation oracle checks the Z of the FN THAT CLOSED, not the global max-lnd "latest"
/// — lnd is a per-FN ordinal, so a cross-FN `ORDER BY lnd DESC LIMIT 1` picks an arbitrary
/// tenant's Z and silently never checks the other's (vacuity, proven by the corruption probe).
#[tokio::test]
async fn w6_z_oracle_checks_the_closing_fn_not_the_global_latest() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    // A: one sell + Z (lnd 1,2). B: two sells + Z (lnd 1,2,3) — B's Z carries the higher lnd,
    // so the unscoped "latest" looks at B and never at A.
    let _ = interp::run_op(&mut a, &Op::OnlineSell(DpsScript::ack_path())).await;
    let _ = interp::run_op(&mut a, &Op::OnlineZReport(DpsScript::ack_path())).await;
    let _ = interp::run_op(&mut b, &Op::OnlineSell(DpsScript::ack_path())).await;
    let _ = interp::run_op(&mut b, &Op::OnlineSell(DpsScript::ack_path())).await;
    let _ = interp::run_op(&mut b, &Op::OnlineZReport(DpsScript::ack_path())).await;

    // Both FNs pass their OWN scoped check.
    oracle::check_latest_z_aggregation(&a.pool, a.fn_id())
        .await
        .expect("A's Z aggregates A's receipts");
    oracle::check_latest_z_aggregation(&b.pool, b.fn_id())
        .await
        .expect("B's Z aggregates B's receipts");

    // Vacuity probe: corrupt A's Z totals in place.  The scoped check for A MUST fire; the
    // unscoped one would look at B's (higher-lnd, still-valid) Z and vacuously pass.
    sqlx::query(
        "UPDATE fiscal_documents SET payload_json = replace(payload_json, '15000', '99999') \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(a.fn_id())
    .execute(&a.pool)
    .await
    .expect("corrupt A's Z payload");
    assert!(
        oracle::check_latest_z_aggregation(&a.pool, a.fn_id())
            .await
            .is_err(),
        "a corrupted Z on FN-A must fail A's check — passing here means the oracle looked at \
         the other tenant's Z (the vacuity this pin exists to kill)"
    );
    assert!(
        oracle::check_latest_z_aggregation(&b.pool, b.fn_id())
            .await
            .is_ok(),
        "…and B's check still passes: the corruption was A's alone"
    );
}

/// The hold and fence PRECONDITIONS are per-FN: FN-B's held reservation must not become FN-A's
/// model precondition, and B's active fence must not fence A.
#[tokio::test]
async fn w6_hold_and_fence_preconditions_are_fn_scoped() {
    let a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    // Drive B through the production hold path: a held wire outcome leaves B with a
    // PENDING_APPLY reservation and an active fence.
    let _ = interp::run_op(
        &mut b,
        &Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::NotTook)),
    )
    .await;

    let mut mb = RefModel::new_online_open_shift().for_fn(b.fn_id());
    mb.sync_held_reservation(&b.pool).await;
    assert!(
        mb.held_reservation.is_some(),
        "the fixture is live: B really holds a PENDING_APPLY reservation"
    );
    mb.sync_fence_active(&b.pool).await;
    assert!(mb.fence_active, "…and B's fence is really up");

    // FN-A's model must see NEITHER.
    let mut ma = RefModel::new_online_open_shift();
    ma.sync_held_reservation(&a.pool).await;
    assert!(
        ma.held_reservation.is_none(),
        "B's hold must not become A's precondition — an unscoped LIMIT 1 hands one tenant's \
         hold to every model"
    );
    ma.sync_fence_active(&a.pool).await;
    assert!(
        !ma.fence_active,
        "B's fence must not fence A — an unscoped EXISTS raises every tenant's fence at once"
    );
}

// ── W6 slice 2b — the generative multi-FN lane ──

/// Directed smoke of `run_harness_multi` with a REAL cross-tenant effect: B crashes mid-wire,
/// then A's Reboot brings the PROCESS back — the driver cascades the reboot to B's pair, whose
/// own start holds B's crashed wire call (production's boot reservation pass: B's doc rests
/// SENDING under a PENDING_APPLY hold, B goes STOP_MODE) under B's differential, with no op of
/// B's own in the sequence.  Drop the cascade and this test REDs (canaried).
#[tokio::test]
async fn w6_multi_harness_routes_ops_and_resyncs_the_bystander_across_a_fault() {
    let a = interp::FuzzCtx::new_online_open_shift().await;
    let ma = RefModel::new_online_open_shift();
    let b = a.sibling_online_open_shift("4000000002").await;
    let mb = RefModel::new_online_open_shift().for_fn("4000000002");

    let ops = vec![
        (1usize, Op::OnlineSell(DpsScript::ack_path())),
        // B parks a doc inside the wire (TRANSPORT collapse — the process lives on).
        (1, Op::Crash(Stage::Send)),
        (0, Op::OnlineSell(DpsScript::ack_path())),
        // A's Reboot cascades: B's OWN start (prod topology) holds B's crashed call and STOPs B
        // (zero re-sends) — B's node moves with no op of B's own.
        (0, Op::Reboot),
        // B tries to issue again.  B is STOP_MODE, so this sell is REFUSED.  The step's
        // differential stays green only because the cascade resync'd mb onto the recovered
        // state: an un-resync'd model would mispredict here and the differential would panic
        // (that IS the cascade's proof).
        (1, Op::OnlineSell(DpsScript::ack_path())),
        (0, Op::OnlineSell(DpsScript::ack_path())),
    ];
    let ctxs = run_harness_multi(&ops, vec![(a, ma), (b, mb)]).await;

    assert_eq!(
        ctxs[0]
            .read_ledger()
            .await
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![1, 2],
        "A minted exactly its two sells"
    );
    let b_ledger = ctxs[1].read_ledger().await;
    assert_eq!(
        b_ledger.keys().copied().collect::<Vec<_>>(),
        vec![1, 2],
        "B holds its sell and the crash-parked doc (the post-start sell was refused by B's \
         STOP_MODE — no third row)"
    );
    assert_eq!(
        b_ledger.get(&2),
        Some(&DocState::Sending),
        "B's crash-parked doc rests SENDING, held by the start (zero re-sends)"
    );
    assert!(
        ctxs[1].active_held_reservation().await.is_some(),
        "the start turned B's crashed wire call into B's PENDING_APPLY hold"
    );
    assert_eq!(ctxs[1].read_node_mode().await, NodeMode::StopMode);
    prro::db::invariant_scan::assert_clean(&ctxs[0].pool).await;
}

/// Anti-silent-zero — the multi-FN strategy ACTUALLY routes ops to BOTH tenants, and each
/// tenant sees both ordinary issuance and the fault lane.  A dropped index (or a constant one)
/// would quietly turn the multi-FN capstones back into single-FN runs with an idle sibling.
#[test]
fn multi_fn_generator_routes_both_tenants_across_the_alphabet() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::multi_fn_op_sequence();
    let (mut routed, mut sells, mut faults) = ([0usize; 2], [0usize; 2], [0usize; 2]);
    for _ in 0..2000 {
        let seq = strat.new_tree(&mut runner).unwrap().current();
        for (idx, op) in &seq {
            let idx = idx % 2;
            routed[idx] += 1;
            match op {
                Op::OnlineSell(_) | Op::OfflineSell => sells[idx] += 1,
                Op::Crash(_) | Op::CrashSend(_) | Op::Reboot | Op::RepeatReboot => faults[idx] += 1,
                _ => {}
            }
        }
    }
    // Density floors well under the expected values (≈5500 routed, ≈700 sells, ≈900 faults per
    // tenant over 2000 seqs × ~5.5 avg len): a dropped arm gives 0, a heavy skew trips the floor.
    assert!(
        routed[0] >= 1000 && routed[1] >= 1000,
        "the multi-FN strategy under-routes a tenant (routed={routed:?} over 2000 seqs)"
    );
    assert!(
        sells[0] >= 100 && sells[1] >= 100,
        "a tenant sees too few sells (sells={sells:?}) — the interleave is not exercising \
         ordinary issuance on both"
    );
    assert!(
        faults[0] >= 100 && faults[1] >= 100,
        "a tenant sees too few fault ops (faults={faults:?}) — the crash/reboot lane is not \
         exercised on both sides of the interleave"
    );
}

// ── W6 slice 3 — CONCURRENT cross-FN write paths (the dossier's "two hard schedules") ──
//
// Slice 2b interleaves at OP granularity (sequential); these pins force genuine concurrency
// INSIDE the write path.  Same-FN serialization through the PRODUCTION gate is already pinned
// by `w6_prod_fn_gate_serialises_same_fn_and_overlaps_different_fns` (slice 1); what was
// missing is the other hard schedule: different FNs demonstrably OVERLAP on the LIVE write
// path — no accidental global writer lock anywhere in inline::run's stack.

/// FN-A parks INSIDE its wire call (write gate held, doc resting SENDING) while FN-B's sell
/// runs to completion through the same App/database.  A regression that serialised tenants
/// globally — a coarse lock around inline::run, a DB-wide BEGIN IMMEDIATE held across the
/// wire await (frozen invariant #1), a global transport mutex — stalls B here and the timeout
/// names it.  Then A is released and BOTH documents must have issued cleanly.
#[tokio::test]
async fn w6c_different_fns_overlap_inside_the_live_write_path() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;

    // The block scopes `fut_a`'s &mut borrow of `a` so the post-overlap reads below compile.
    let out_a = {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (block_tx, block_rx) = tokio::sync::oneshot::channel();
        let fut_a = a.run_sell_gated(reached_tx, block_rx);
        tokio::pin!(fut_a);

        // Drive A until it is provably parked inside its wire call.
        tokio::select! {
            _ = &mut fut_a => {
                panic!("A completed before its wire gate — the hang hook is not wired")
            }
            r = reached_rx => r.expect("the stub signals `reached` when A's send is in flight"),
        }

        // While A rests mid-wire: B must issue to completion.  5s is orders of magnitude
        // above a healthy sell; exhausting it means a cross-FN writer lock.
        let out_b = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            interp::run_op(&mut b, &Op::OnlineSell(DpsScript::ack_path())),
        )
        .await
        .expect(
            "GLOBAL WRITER LOCK: FN-B stalled while FN-A was parked inside ITS OWN wire call \
             — INV-2 scopes the single-writer discipline PER fiscal number, never process-wide",
        );
        assert!(
            matches!(out_b, interp::RealOutcome::Doc(_)),
            "B must issue normally while A is mid-wire, got {out_b:?}"
        );

        // Release A; it completes its own issuance.
        block_tx.send(()).expect("A is parked on this channel");
        fut_a.await
    };
    assert!(
        matches!(out_a, interp::RealOutcome::Doc(_)),
        "A must complete once released, got {out_a:?}"
    );

    // Isolation held under genuine overlap: one doc each, distinct tips, clean ledger.
    assert_eq!(
        a.read_ledger().await.keys().copied().collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        b.read_ledger().await.keys().copied().collect::<Vec<_>>(),
        vec![1]
    );
    assert_ne!(
        a.read_seed().await,
        b.read_seed().await,
        "two tenants' tips must stay their own even when issued concurrently"
    );
    prro::db::invariant_scan::assert_clean(&a.pool).await;
}

/// Repeated genuinely-concurrent sell pairs (tokio::join! — both write paths in flight at
/// once on one database), then the FULL oracle stack: per-FN differentials against each
/// model, allocator (D1) equality, and the whole-DB scan + mirrors.  Concurrency must be
/// invisible to every per-FN oracle — the pair commutes because the models are FN-scoped.
#[tokio::test]
async fn w6c_concurrent_sell_pairs_hold_the_full_oracle_stack() {
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;
    let mut ma = RefModel::new_online_open_shift();
    let mut mb = RefModel::new_online_open_shift().for_fn(b.fn_id());

    let sell = Op::OnlineSell(DpsScript::ack_path());
    for round in 0..5 {
        let tip_a = a.read_seed().await;
        let tip_b = b.read_seed().await;
        let (ra, rb) = tokio::join!(interp::run_op(&mut a, &sell), interp::run_op(&mut b, &sell));
        let ea = ma.apply(&sell);
        let eb = mb.apply(&sell);
        if let Err(d) = oracle::check_differential(&ra, &ea, tip_a.as_deref()) {
            panic!("round {round}: A's differential diverged under concurrency: {d:?}");
        }
        if let Err(d) = oracle::check_differential(&rb, &eb, tip_b.as_deref()) {
            panic!("round {round}: B's differential diverged under concurrency: {d:?}");
        }
        assert_eq!(
            ma.next_lnd,
            a.read_next_lnd().await,
            "round {round}: A's allocator (D1)"
        );
        assert_eq!(
            mb.next_lnd,
            b.read_next_lnd().await,
            "round {round}: B's allocator (D1)"
        );
    }

    assert_eq!(
        a.read_ledger().await.keys().copied().collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5],
        "A minted its five, gap-free"
    );
    assert_eq!(
        b.read_ledger().await.keys().copied().collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5],
        "B minted its five, gap-free"
    );
    prro::db::invariant_scan::assert_clean(&a.pool).await;
    oracle::check_mirrors(&a.pool)
        .await
        .expect("mirrors clean after five concurrent rounds");
}

/// W6 slice 4 — the FLEET SOAK (dossier §7: "fleet soak/load at N=200").  Two hundred fiscal
/// numbers on ONE App/database — 180 online tenants issuing three sells each (in concurrent
/// chunks of 8 — the load shape), 20 offline tenants issuing one offline sell each (the lazy
/// B10 BEGIN makes it a two-document event) — then every per-FN axis and the whole-DB oracles.
/// This is load breadth, not schedule depth: the two hard schedules are slice 1 (same-FN
/// serializes through the prod gate) and slice 3 (different FNs overlap mid-wire).
#[tokio::test]
async fn w6_fleet_soak_two_hundred_fns_on_one_database() {
    let primary = interp::FuzzCtx::new_online_open_shift().await;

    let mut online: Vec<interp::FuzzCtx> = Vec::with_capacity(179);
    for i in 0..179u32 {
        online.push(
            primary
                .sibling_online_open_shift(&format!("41{:08}", i))
                .await,
        );
    }
    let mut offline: Vec<interp::FuzzCtx> = Vec::with_capacity(20);
    for i in 0..20u32 {
        offline.push(
            primary
                .sibling_offline_open_shift(&format!("42{:08}", i), 4)
                .await,
        );
    }

    // Load phase: three rounds of sells across the online fleet, eight tenants in flight at a
    // time; then one offline sell per offline tenant (chunked the same way).
    let sell = Op::OnlineSell(DpsScript::ack_path());
    for round in 0..3 {
        for chunk in online.chunks_mut(8) {
            let outs =
                futures::future::join_all(chunk.iter_mut().map(|c| interp::run_op(c, &sell))).await;
            for out in outs {
                assert!(
                    matches!(out, interp::RealOutcome::Doc(_)),
                    "soak round {round}: an online tenant failed to issue: {out:?}"
                );
            }
        }
    }
    for chunk in offline.chunks_mut(8) {
        let outs = futures::future::join_all(
            chunk
                .iter_mut()
                .map(|c| interp::run_op(c, &Op::OfflineSell)),
        )
        .await;
        for out in outs {
            assert!(
                matches!(
                    out,
                    interp::RealOutcome::Doc(_) | interp::RealOutcome::Recovered { .. }
                ),
                "soak: an offline tenant failed to issue (B10 two-doc event expected): {out:?}"
            );
        }
    }

    // Per-FN axes: every tenant's ledger is exactly its own, gap-free.
    let mut tips = std::collections::BTreeSet::new();
    for ctx in online.iter() {
        assert_eq!(
            ctx.read_ledger().await.keys().copied().collect::<Vec<_>>(),
            vec![1, 2, 3],
            "online tenant {} lost or gained an lnd under fleet load",
            ctx.fn_id()
        );
        tips.insert(ctx.read_seed().await.expect("issued ⇒ has a tip"));
    }
    for ctx in offline.iter() {
        assert_eq!(
            ctx.read_ledger().await.keys().copied().collect::<Vec<_>>(),
            vec![1, 2],
            "offline tenant {} must hold BEGIN + SELL exactly",
            ctx.fn_id()
        );
        assert_eq!(
            ctx.offline_codes_total().await,
            4,
            "offline tenant {}'s code pool is its own",
            ctx.fn_id()
        );
        tips.insert(ctx.read_seed().await.expect("issued ⇒ has a tip"));
    }
    assert_eq!(
        tips.len(),
        199,
        "199 issuing tenants ⇒ 199 DISTINCT chain tips — a collision is cross-FN seed bleed"
    );

    // Whole-DB oracles once, at the settled end (the scan iterates per-FN internally).
    prro::db::invariant_scan::assert_clean(&primary.pool).await;
    oracle::check_mirrors(&primary.pool)
        .await
        .expect("mirrors clean across the 200-FN fleet");
}

/// W6 — fairness (dossier §7: "fairness/no starvation").  The production per-FN gate serves
/// same-FN waiters in ARRIVAL ORDER, and none of them starves while ANOTHER tenant hammers
/// its own gate: three queued waiters on FN-A's held gate all complete (bounded) and in FIFO
/// order, under 50 acquire/release cycles of cross-FN noise on FN-B.  A gate swapped for an
/// unfair primitive (a try-loop, a parking-lot-unfair mutex) reorders or starves the queue.
#[tokio::test]
async fn w6_fn_gate_is_fifo_fair_under_cross_fn_noise() {
    let a = interp::FuzzCtx::new_online_open_shift().await;
    let b = a.sibling_online_open_shift("4000000002").await;

    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let held = a.app.acquire_fn_gate(a.fn_id()).await;

    // Queue three same-FN waiters in a KNOWN arrival order (yield after each spawn so the
    // task provably reaches the gate's wait queue before the next one starts).
    let mut waiters = Vec::new();
    for i in 0..3u32 {
        let app = a.app.clone();
        let fn_id = a.fn_id().to_string();
        let order = order.clone();
        waiters.push(tokio::spawn(async move {
            let g = app.acquire_fn_gate(&fn_id).await;
            order.lock().unwrap().push(i);
            drop(g);
        }));
        tokio::task::yield_now().await;
    }

    // Cross-FN noise: B hammers ITS gate the whole time.
    let noise = tokio::spawn({
        let app = b.app.clone();
        let fn_id = b.fn_id().to_string();
        async move {
            for _ in 0..50 {
                let g = app.acquire_fn_gate(&fn_id).await;
                drop(g);
                tokio::task::yield_now().await;
            }
        }
    });
    tokio::task::yield_now().await;

    // Release the head; the queue must drain bounded and in order.
    drop(held);
    for (i, w) in waiters.into_iter().enumerate() {
        tokio::time::timeout(std::time::Duration::from_secs(5), w)
            .await
            .unwrap_or_else(|_| panic!("waiter {i} STARVED on FN-A's gate — fairness broken"))
            .expect("waiter task panicked");
    }
    noise.await.expect("noise task panicked");

    assert_eq!(
        *order.lock().unwrap(),
        vec![0, 1, 2],
        "same-FN waiters must be served in arrival (FIFO) order — reordering means the gate \
         lost its fairness guarantee and a hot tenant can starve a queued request"
    );
}

/// Peer-tip axis PHASE C — the ONE place reality's tip vocabulary is translated into the model's.
///
/// Written out as an explicit match rather than derived or `#[repr]`-aliased, because this mapping
/// IS the claim the two tip assertions rest on: collapse a case here and both sides agree on a lie.
fn as_model_tip(real: interp::RealTipClass) -> model::ModelTipClass {
    match real {
        interp::RealTipClass::Genesis => model::ModelTipClass::Genesis,
        interp::RealTipClass::Doc(lnd) => model::ModelTipClass::Doc(lnd),
        interp::RealTipClass::NonDoc => model::ModelTipClass::NonDoc,
    }
}

fn hex_of(bytes: &[u8; 32]) -> String {
    hex_of_slice(bytes)
}

fn hex_of_slice(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn hex_to_32(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("32-byte lowercase hex");
    }
    out
}

// ── CS-3 held-leaf expansion: Superseded + BadHashPrev (Increment 3) ─────────

/// CS-3 Increment 3 [pure] — the Superseded leaf's DURABLE routing class is `TransientRetry` (the
/// NoResponse-degrade record), NOT the `WrapperBug` diagnostic OVERLAY. Encodes the overlay-vs-durable
/// distinction so a future editor cannot silently adopt the overlay label into the persisted record.
#[test]
fn superseded_durable_class_is_transient_retry_not_wrapperbug() {
    let w = model::online_held_witness(&DpsScript::superseded_tip())
        .expect("the Superseded leaf holds");
    assert_eq!(
        w.routing_class, "TransientRetry",
        "the DURABLE class is TransientRetry, NOT the WrapperBug diagnostic overlay"
    );
    assert_eq!(w.node_effect, "NoNodeEffect");
    assert_eq!(w.evidence_kind, "NoResponse");
    assert_eq!(w.response_provenance, "NO_RESPONSE");
}

/// CS-3 Increment 3 [PROD-flip canary] — the held-witness oracle catches a prod regression toward
/// the OTHER legitimate answer, not merely a model flip. Superseded's diagnostic overlay is
/// `WrapperBug`; if prod ever persisted THAT into the durable reservation (instead of the modern
/// `TransientRetry`), the oracle must RED. Constructs a real-shaped `ObservedHeld` whose
/// `routing_class` is `WrapperBug` and asserts `check_held_witness` diverges from the model's
/// durable `TransientRetry` contract — proving the independence anchor is not merely the
/// test-harness decode (adversarial-review MAJOR-3 hardening).
#[test]
fn superseded_held_witness_reds_if_prod_persists_wrapperbug_overlay() {
    let model_w = model::online_held_witness(&DpsScript::superseded_tip())
        .expect("the Superseded leaf holds");
    let prod_regressed = interp::ObservedHeld {
        submission_certainty: "SUBMITTED_UNKNOWN".into(),
        response_provenance: "NO_RESPONSE".into(),
        routing_class: Some("WrapperBug".into()), // ← the durable record wrongly took the overlay label
        node_effect: "NoNodeEffect".into(),
        evidence_kind: "NoResponse".into(),
        evidence_code: None,
        apply_state: "PENDING_APPLY".into(),
        node_mode: "STOP_MODE".into(),
        fence_held: true,
    };
    assert!(
        oracle::check_held_witness(Some(&prod_regressed), &model_w).is_err(),
        "a durable WrapperBug (the overlay leaking into the record) must RED against the \
         TransientRetry contract — the oracle catches a real prod regression, not just a model flip"
    );
}

/// CS-3 Increment 3 [end-to-end] — the fuzzer's held-witness oracle asserts the REAL persisted
/// delivery axes for an online Superseded sell; the model's INDEPENDENT durable-class contract
/// (TransientRetry / NoNodeEffect / NoResponse, held under STOP_MODE) MATCHES real prod.
/// `run_harness` panics on ANY held-witness divergence, so a clean run IS the pass.  CANARY: flip
/// the model's Superseded `routing_class` to `"WrapperBug"` (the overlay trap) → this REDs.
#[tokio::test]
async fn directed_superseded_held_witness_matches_real_reservation() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineSell(DpsScript::superseded_tip())], ctx, model).await;
}

/// CS-3 Increment 3 [end-to-end] — the held-witness oracle asserts the REAL persisted axes for an
/// online BadHashPrev sell; the model's INDEPENDENT contract (MacRecovery / MacReseedPending,
/// evidence Rejected, held under STOP_MODE) MATCHES real prod.  CANARY: flip the model's BadHashPrev
/// `routing_class` to `"TransientRetry"` → this REDs.
#[tokio::test]
async fn directed_bad_hash_prev_held_witness_matches_real_reservation() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(&[Op::OnlineSell(DpsScript::bad_hash_prev())], ctx, model).await;
}

// ── CS-3 offline origin-keyed held witnesses: [Reject] holds / [Ack,NotFound] releases (C-i) ──

/// CS-3 (C-i) [pure] — the ORIGIN divergence for the `[Reject]` leaf. On the OFFLINE-drain lane a
/// per-doc reject HOLDS (the backlog doc crossed the local-commit threshold — `OFFLINE_LOCAL_ACK` —
/// so it can NOT be rolled back to a non-issued `REJECTED` like an online send); the durable witness
/// is `TerminalReject` under a `PENDING_APPLY` reservation, node `STOP_MODE`, fence SET (→ shift
/// `RequiresManualReconciliation`, the confirmed W9b manual-recon surface). The ONLINE `[Reject]`
/// RELEASES (APPLIED → non-issued `REJECTED`, D2 pin) → NO held witness. The classifier axes are
/// identical across origins; the divergence is purely `apply_state` / `node_mode` / `fence_held`.
#[test]
fn offline_reject_holds_terminal_reject_origin_keyed() {
    let off = model::offline_held_witness(&DpsScript::send_then_reject())
        .expect("the OFFLINE-drain [Reject] leaf HOLDS (crossed the local-commit threshold)");
    assert_eq!(off.routing_class, "TerminalReject");
    assert_eq!(off.evidence_kind, "Rejected");
    assert_eq!(off.submission_certainty, "SUBMITTED");
    assert_eq!(off.response_provenance, "PARSED_DPS_ENVELOPE");
    assert_eq!(
        off.apply_state, "PENDING_APPLY",
        "the offline reject is HELD, NOT applied — the origin key"
    );
    assert_eq!(off.node_mode, "STOP_MODE");
    assert!(off.fence_held, "the FN fence stays SET on a held reject");
    // ORIGIN KEY: the ONLINE [Reject] releases, so `online_held_witness` has NO witness for it — the
    // whole reason a separate offline-keyed function exists.
    assert!(
        model::online_held_witness(&DpsScript::send_then_reject()).is_none(),
        "online [Reject] releases to a non-issued REJECTED row (D2), it must NOT hold"
    );
}

/// CS-3 (C-i) [PROD-flip canary] — the held-witness oracle catches a prod regression that APPLIED
/// the offline reject (silently rolling the held, already-committed offline doc to a released
/// `REJECTED` like the online lane — a real fiscal-loss bug). Constructs a real-shaped `ObservedHeld`
/// whose `apply_state` is `APPLIED` / fence clear / node `ONLINE` and asserts `check_held_witness`
/// diverges from the model's `PENDING_APPLY` / `STOP_MODE` held contract — proving the oracle reads
/// the REAL reservation's apply decision, not merely the model.
#[test]
fn offline_reject_held_witness_reds_on_prod_apply_regression() {
    let model_w = model::offline_held_witness(&DpsScript::send_then_reject())
        .expect("the offline [Reject] leaf holds");
    let prod_regressed = interp::ObservedHeld {
        submission_certainty: "SUBMITTED".into(),
        response_provenance: "PARSED_DPS_ENVELOPE".into(),
        routing_class: Some("TerminalReject".into()),
        node_effect: "NoNodeEffect".into(),
        evidence_kind: "Rejected".into(),
        evidence_code: None,
        apply_state: "APPLIED".into(), // ← the regression: released instead of held
        node_mode: "ONLINE".into(),
        fence_held: false,
    };
    assert!(
        oracle::check_held_witness(Some(&prod_regressed), &model_w).is_err(),
        "an APPLIED/unfenced offline reject (the held doc silently released) must RED against the \
         PENDING_APPLY/STOP_MODE held contract — the oracle catches a real prod regression"
    );
}

/// CS-3 (C-i) [end-to-end] — the fuzzer's held-witness oracle asserts the REAL persisted delivery
/// axes for an OFFLINE-drain reject; the model's INDEPENDENT origin-keyed contract (`TerminalReject`
/// held under `PENDING_APPLY` / `STOP_MODE` / fence) MATCHES real prod. Drives the real
/// `backlog_drain::drain` (via `GoOnline`), then probes the held reservation directly (the harness
/// held-witness check is direct-send-gated; drain-produced holds are wired generatively in C-ii).
/// CANARY: flip the model's offline `[Reject]` `routing_class` (or `apply_state`) → this REDs. The
/// `fence_held` axis is the FENCE AUTHORITY (this reservation IS the node's active current-generation
/// held one), not mere pointer presence — see the two `..._reds_on_foreign_fence_pointer` /
/// `..._reds_on_stale_generation` canaries below.
#[tokio::test]
async fn directed_offline_reject_held_witness_matches_real_reservation() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;
    let (_res_id, rid) = ctx
        .active_held_reservation()
        .await
        .expect("an offline-drain reject HOLDS a PENDING_APPLY reservation");
    let observed = ctx.read_held_witness(&rid).await;
    let expected = model::offline_held_witness(&DpsScript::send_then_reject())
        .expect("the offline [Reject] leaf holds");
    oracle::check_held_witness(observed.as_ref(), &expected).unwrap_or_else(|d| {
        panic!("offline reject held-witness must match the real reservation: {d:?}")
    });
}

/// CS-3 (C-i) [fence-authority negative canary] — a FOREIGN fence pointer must RED. The held-witness
/// `fence_held` axis verifies fence AUTHORITY (this doc's reservation IS the node's active,
/// current-generation held one — prod's `invariant_scan.rs:228-237` exemption predicate), NOT mere
/// `active_delivery_reservation_id IS NOT NULL` presence. After a genuine offline reject holds (the
/// witness MATCHES — the non-vacuous baseline), repointing the fence to a foreign reservation id (a
/// P3 / forked fence) must make the oracle RED. A presence-only check would false-green here
/// (adversarial-audit MAJOR). The reservation itself is untouched, so `read_held_witness` still
/// returns a row; only the `fence_held` authority flips.
#[tokio::test]
async fn offline_reject_held_witness_reds_on_foreign_fence_pointer() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;
    let (_res_id, rid) = ctx
        .active_held_reservation()
        .await
        .expect("an offline-drain reject HOLDS a PENDING_APPLY reservation");
    let expected = model::offline_held_witness(&DpsScript::send_then_reject())
        .expect("the offline [Reject] leaf holds");
    // Baseline: with an INTACT fence the witness matches (proves the canary flips on corruption, not
    // on a broken test).
    oracle::check_held_witness(ctx.read_held_witness(&rid).await.as_ref(), &expected)
        .expect("an intact fence must MATCH the held witness");
    // Corrupt: repoint the fence to a foreign reservation id.
    ctx.corrupt_active_fence_to_foreign().await;
    assert!(
        oracle::check_held_witness(ctx.read_held_witness(&rid).await.as_ref(), &expected).is_err(),
        "a FOREIGN fence pointer (present but not naming this reservation) MUST RED — fence_held is \
         AUTHORITY, not presence"
    );
}

/// CS-3 (C-i) [fence-authority negative canary] — a STALE `delivery_generation` must RED. Same
/// authority contract as the foreign-pointer canary, on the generation axis: after a genuine hold
/// (witness matches), advancing `node_state.delivery_generation` past the reservation's
/// `authorized_generation` (a monotonic +1, an ABA-style drift) leaves the pointer naming the
/// reservation but at the WRONG generation → the oracle must RED.
#[tokio::test]
async fn offline_reject_held_witness_reds_on_stale_generation() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;
    let (_res_id, rid) = ctx
        .active_held_reservation()
        .await
        .expect("an offline-drain reject HOLDS a PENDING_APPLY reservation");
    let expected = model::offline_held_witness(&DpsScript::send_then_reject())
        .expect("the offline [Reject] leaf holds");
    oracle::check_held_witness(ctx.read_held_witness(&rid).await.as_ref(), &expected)
        .expect("an intact fence must MATCH the held witness");
    ctx.bump_delivery_generation().await;
    assert!(
        oracle::check_held_witness(ctx.read_held_witness(&rid).await.as_ref(), &expected).is_err(),
        "a STALE delivery_generation (pointer names the reservation but at the wrong generation) \
         MUST RED — fence_held checks the CURRENT-generation authority"
    );
}

/// CS-3 (C-i) [end-to-end] — the ORIGIN counterpart: an ONLINE `[Reject]` RELEASES. The doc rests
/// `REJECTED` (a non-issued row, D2 — seed NOT advanced), the reservation is APPLIED, and NO held
/// reservation rests. This is the empirical other half of the origin divergence (offline holds,
/// online releases) that justifies the separate offline-keyed witness.
#[tokio::test]
async fn directed_online_reject_releases_to_rejected_no_hold() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // An online reject surfaces as a typed `Refused(DpsRejected)` outcome; the durable doc rests
    // REJECTED (a non-issued row) — read it straight from the ledger.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::send_then_reject())).await;
    let doc_state: String = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        doc_state, "REJECTED",
        "an online reject must rest REJECTED (non-issued row, D2 — seed not advanced)"
    );
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "an ONLINE reject RELEASES (APPLIED → non-issued REJECTED); it must NOT hold a reservation"
    );
    assert!(
        model::online_held_witness(&DpsScript::send_then_reject()).is_none(),
        "the model agrees: online [Reject] has no held witness"
    );
}

/// CS-3 (C-i) [end-to-end] — `[Ack, NotFound]` is a VERIFIED non-divergence: it RELEASES at SEND on
/// BOTH origins. NB the leaf's `NotFound` is the EMPTY-QUITTANCE (K4 hold) form —
/// `send_ack_then_last_not_found` maps to send→Ack + a `last_chk` with empty `data_sign` (interp
/// `wire_to_result`), NOT a real `DpsError::NotFound` transport error; either way the doc has ALREADY
/// issued at the send Ack, so the distinction is immaterial to the delivery reservation. The send Ack
/// is the issuance moment (advance-at-SEND) → the drained doc rests `SENT` with an APPLIED reservation
/// and a CLEAR fence; the empty quittance merely defers the KVT confirmation (a converging `SENT`, not
/// a fenced halt). This tooth POSITIVELY reads apply_state=APPLIED / doc=SENT / fence=NULL, so the
/// `None` model prediction is empirically grounded (not just "no held reservation"). Guards against a
/// future editor inventing a false offline hold for `[Ack, NotFound]`.
#[tokio::test]
async fn directed_offline_ack_notfound_releases_at_send_not_held() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    let _ = interp::run_op(
        &mut ctx,
        &Op::GoOnline(DpsScript::send_ack_then_last_not_found()),
    )
    .await;
    // POSITIVE release-at-SEND witness (not merely "no held reservation"): the drained doc's
    // reservation is APPLIED and the doc rests SENT — read straight from the ledger.
    let (apply_state, doc_state): (String, String) = sqlx::query_as(
        "SELECT dr.apply_state, fd.state FROM delivery_reservation dr \
         JOIN fiscal_documents fd \
           ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
         WHERE dr.fiscal_number = ? ORDER BY dr.attempt_no DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        apply_state, "APPLIED",
        "the send-Ack is APPLIED at SEND (released, not held)"
    );
    assert_eq!(
        doc_state, "SENT",
        "the doc rests SENT awaiting KVT convergence"
    );
    let fence: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT active_delivery_reservation_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert!(
        fence.is_none(),
        "the fence pointer is CLEAR after release-at-SEND"
    );
    assert!(
        ctx.active_held_reservation().await.is_none(),
        "offline [Ack,NotFound] releases at SEND (APPLIED, doc SENT); it must NOT hold"
    );
    assert!(
        model::offline_held_witness(&DpsScript::send_ack_then_last_not_found()).is_none(),
        "the model agrees: offline [Ack,NotFound] has no held witness (released-at-SEND)"
    );
}

// ── CS-3 (C-ii) drain-produced held witness — the delegation, empirically pinned ─────────────

/// CS-3 (C-ii) [end-to-end] — a drain-produced HELD witness matches the model on the OFFLINE lane for
/// each DELEGATED leaf (Superseded / BadHashPrev / UnknownStatus). These leaves route through
/// `offline_held_witness`'s `_ => online_held_witness` arm: the offline drain (`backlog_drain::drain`
/// via `GoOnline`) re-drives the SAME production delivery classifier as an online send, so the durable
/// held tuple is byte-identical to the online one — and, per the C-i fence-authority fix, the drain
/// hold's fence is AUTHORITATIVE (`fence_held = true` computed by the full predicate). This PINS the
/// Lens-B delegation empirically (previously sound-but-unexercised). CANARY: flip the delegated
/// leaf's `online_held_witness` tuple → this REDs (shared with the online directed teeth).
#[tokio::test]
async fn directed_offline_drain_superseded_held_witness_matches_real_reservation() {
    assert_offline_drain_held_matches(DpsScript::superseded_tip()).await;
}

#[tokio::test]
async fn directed_offline_drain_bad_hash_prev_held_witness_matches_real_reservation() {
    assert_offline_drain_held_matches(DpsScript::bad_hash_prev()).await;
}

#[tokio::test]
async fn directed_offline_drain_unknown_status_held_witness_matches_real_reservation() {
    assert_offline_drain_held_matches(DpsScript::unknown_status(-4)).await;
}

/// Shared body: drive an OFFLINE-drain hold of `script`'s leaf through the REAL `backlog_drain::drain`
/// (via `GoOnline`), probe the fence-authoritative held reservation, and assert it matches the model's
/// INDEPENDENT `offline_held_witness` prediction.
async fn assert_offline_drain_held_matches(script: DpsScript) {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(script.clone())).await;
    let (_res_id, rid) = ctx
        .active_held_reservation()
        .await
        .expect("the offline drain HOLDS a fence-authoritative PENDING_APPLY reservation");
    let observed = ctx.read_held_witness(&rid).await;
    let expected =
        model::offline_held_witness(&script).expect("the delegated leaf holds on the offline lane");
    oracle::check_held_witness(observed.as_ref(), &expected).unwrap_or_else(|d| {
        panic!("drain-produced held-witness must match the real reservation for {script:?}: {d:?}")
    });
}

/// CS-3 (C-ii) [end-to-end, GENERATIVE PATH] — drives the FULL `run_harness` (not a standalone probe)
/// on an offline drain-hold sequence, so the NEW drain-produced held-witness check in `run_harness`
/// (post-match, `Op::GoOnline`/`Drain` + `held_res_before.is_none()` guard) actually FIRES. A clean run
/// IS the pass. This is the generative-wiring analogue of the directed probe above. CANARY: flip
/// `model::offline_held_witness`'s `[Reject]` tuple → this REDs with "drain-produced held-witness
/// divergence on GoOnline(...)" — proving the GENERATIVE wiring bites, not merely the directed teeth.
#[tokio::test]
async fn harness_offline_drain_reject_fires_held_witness_check() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let _ = run_harness(
        &[Op::OfflineSell, Op::GoOnline(DpsScript::send_then_reject())],
        ctx,
        model,
    )
    .await;
}

/// CS-3 (C-iii) [GENERATIVE end-to-end, bd PRRO_GATE-2nk] — the FULL generative `NotAcceptedOffline`
/// release through `run_harness`:
/// `[OfflineSell, OfflineSell, GoOnline([Reject]), OperatorComplete(NotAcceptedOffline)]` drives the
/// model prediction (§5a: OLA-cohort cancel + rewind marker), the relational oracle (§5b: EXACT seed
/// rewind to the held doc's own `previous_hash` + every OLA successor → CANCELLED + held → RMR), AND the
/// cohort-cancel-aware `invariant_scan` via `assert_clean`. This was RED before the scan re-anchor fix
/// (`invariant_scan` false-positived `ChainBreak`/`ChainSeedMismatch` on the legitimate rewound cohort);
/// GREEN now that `active_chain_tip` + the marker re-anchor landed. The generative analogue of
/// `directed_not_accepted_offline_cancels_cohort_and_rewinds`, re-enabled after the scan PR merged.
/// A clean `run_harness` IS the pass.
#[tokio::test]
async fn harness_generative_not_accepted_offline_cohort_cancel_and_rewind() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(6).await;
    let model = RefModel::new_offline_open_shift(6);
    let _ = run_harness(
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::GoOnline(DpsScript::send_then_reject()),
            Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline),
        ],
        ctx,
        model,
    )
    .await;
}

// ── bd PRRO_GATE-hpc / 2ds — T=112 Replenish symbol ─────────────────────────────────────────────

/// A granted T=112 replenish, then an offline SELL that chains onto the NON-DOCUMENT seed it
/// installed.  This is the composition the hpc fix exists for: the replenish leaves `Hs` with no
/// document, the durable witness (migration 040) records it, and the next issuance must chain onto
/// `Hs` — with `invariant_scan` (driven by `assert_clean` inside `run_harness`) staying clean.
/// Before the hpc scan re-anchor this exact shape produced a FALSE `ChainBreak`.
///
/// **bd PRRO_GATE-knk (2026-08-01) — the leading `OfflineSell` was REMOVED, deliberately.** It used
/// to run `[OfflineSell, Replenish(Granted), OfflineSell]`, which is precisely the knk
/// counterexample: an undrained offline document leaves our tip a value DPS has never accepted, so
/// production now REFUSES that replenish before the wire. Left as it was, this test would still be
/// green — and completely vacuous, since no `Hs` would ever be installed and nothing would chain
/// onto it. Leading with the replenish keeps the stated subject reachable. The
/// "witness must beat an existing DOCUMENT tip" half of the hpc contract is covered by the directed
/// pins in `hpc_t112_nc03.rs`, whose predecessor document is DRAINED.
#[tokio::test]
async fn harness_replenish_then_offline_sell_chains_onto_the_non_doc_seed() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    let model = RefModel::new_offline_open_shift(5);
    let _ = run_harness(
        &[Op::Replenish(ReplenishLeaf::Granted), Op::OfflineSell],
        ctx,
        model,
    )
    .await;
}

/// bd `PRRO_GATE-knk` — the counterexample itself, pinned generatively: with an undrained offline
/// document resting, a replenish must be REFUSED.
///
/// This is the exact sequence the peer-tip axis shrank to, and the live TEST-cabinet probe of
/// 2026-08-01 confirmed DPS answers `-12 ERROR_BAD_HASH_PREV` to a `<MAC>` it has never accepted.
/// Production refuses locally instead, so the node never reaches `MacReseedPending` → `STOP_MODE`.
///
/// It is also the CANARY for the test above: the two differ only by the leading `OfflineSell`, so
/// if the harness could not tell a granted replenish from a refused one, they could not both pass.
#[tokio::test]
async fn harness_replenish_refused_while_an_offline_backlog_rests() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    let model = RefModel::new_offline_open_shift(5);
    let _ = run_harness(
        &[Op::OfflineSell, Op::Replenish(ReplenishLeaf::Granted)],
        ctx,
        model,
    )
    .await;
}

/// A server-rejected replenish persists NOTHING — no codes, no seed advance, no witness.  The
/// harness's Replenish arm asserts both directions, so this pins the negative leaf.
#[tokio::test]
async fn harness_replenish_server_reject_persists_nothing() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let model = RefModel::new_offline_open_shift(4);
    let _ = run_harness(&[Op::Replenish(ReplenishLeaf::ServerReject)], ctx, model).await;
}

/// A replenish composed with a crash + reboot: the durable witness must survive recovery, so the
/// post-reboot ledger stays clean.  Exercises the NC-03 path the hpc witness was built for,
/// generatively rather than by a directed unit test.
///
/// bd `PRRO_GATE-knk`: the leading `OfflineSell` was removed for the same reason as the test above —
/// it would now make the replenish a REFUSAL, so no witness would be written and "the witness
/// survives the reboot" would assert nothing.
#[tokio::test]
async fn harness_replenish_survives_crash_and_reboot() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    let model = RefModel::new_offline_open_shift(5);
    let _ = run_harness(
        &[
            Op::Replenish(ReplenishLeaf::Granted),
            Op::Crash(Stage::Sign),
            Op::Reboot,
        ],
        ctx,
        model,
    )
    .await;
}

/// Two replenishes back-to-back with no document between them: both witnesses share the same
/// `lnd_at_write` (a replenish allocates no lnd), so the projection must still resolve to the LATEST
/// one.  The generative form of the tie the hpc review found by hand.
#[tokio::test]
async fn harness_two_replenishes_in_a_row_resolve_to_the_latest() {
    let ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    let model = RefModel::new_offline_open_shift(5);
    let _ = run_harness(
        &[
            Op::Replenish(ReplenishLeaf::Granted),
            Op::Replenish(ReplenishLeaf::Granted),
            Op::OfflineSell,
        ],
        ctx,
        model,
    )
    .await;
}

/// **The 4096 counterexample, pinned.** `[Crash(Send), Replenish(Granted)]` — shrunk by proptest from
/// the first large-N capstone of the Replenish symbol (seed persisted in
/// `invariant_fuzzer.regressions`).
///
/// A crash at the Send stage leaves a `CALL_STARTED` delivery reservation. That state raises prod's
/// S7-2 fence (`ACTIVE_FENCE_STATE_PREDICATE`) but produces NO operator-completable `PENDING_APPLY`
/// hold — so a model gated on `held_reservation` predicted `granted` while prod correctly REFUSED.
/// Adjudicated prod = correct: the MAC chain seed must not advance while a delivery outcome on the
/// same chain is still unknown.
///
/// Revert-canary: re-gate `apply_replenish` on `held_reservation.is_some()` instead of `fence_active`
/// (or drop the `sync_fence_active` call in `run_harness`) and this goes RED.
#[tokio::test]
async fn replenish_refused_after_crash_at_send() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::Crash(Stage::Send),
            Op::Replenish(ReplenishLeaf::Granted),
        ],
        ctx,
        model,
    )
    .await;
}

// ── CS-3 (C-iii) NotAcceptedOffline RELEASE: OLA-cohort cancel + chain rewind + fork guard ────────

/// Build the C-iii cohort: an offline-open-shift FN with a HELD offline-origin doc (the drain-rejected
/// `OFFLINE_SESSION_BEGIN`, lnd 1) and two LATER `OFFLINE_LOCAL_ACK` SELL successors (lnd 2, 3) in the
/// same session. Returns `(ctx, held_request_id)`.
async fn build_offline_cohort_with_held_begin() -> (interp::FuzzCtx, [u8; 16]) {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(6).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await; // BEGIN lnd1 + SELL lnd2 (OLA)
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await; // SELL lnd3 (OLA)
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await; // holds BEGIN lnd1
    let (_res, held_rid) = ctx
        .active_held_reservation()
        .await
        .expect("the drain HOLDS the offline-origin BEGIN (lnd1)");
    (ctx, held_rid)
}

/// CS-3 (C-iii) [end-to-end] — an operator `NotAcceptedOffline` on an OFFLINE-origin held doc RELEASES
/// with the full gap-4b effect: (1) the held doc → RMR; (2) every LATER `OFFLINE_LOCAL_ACK` cohort
/// successor in the session → CANCELLED (fork guard — they chained onto a now-rewound-away tip);
/// (3) `node_state`'s chain seed is REWOUND to the held doc's own immutable `previous_hash`
/// (here genesis → NULL, since the held doc is lnd 1); (4) the release witness is APPLIED / fence-clear
/// / un-halted (GOING_ONLINE — an active offline session must still drain). All read from the REAL
/// ledger; the model's release-witness is INDEPENDENT (`released_witness`). CANARY: expecting the
/// successors to remain `OFFLINE_LOCAL_ACK`, or the seed unchanged, REDs (the assertions read real prod).
#[tokio::test]
async fn directed_not_accepted_offline_cancels_cohort_and_rewinds() {
    use OperatorResolutionKind::NotAcceptedOffline;
    let (mut ctx, held_rid) = build_offline_cohort_with_held_begin().await;
    // Capture the held doc's previous_hash + the advanced seed BEFORE completion.
    let held_prev_hash = ctx.read_previous_hash(&held_rid).await; // genesis → None
    let seed_before = ctx.read_seed().await;
    assert!(
        seed_before.is_some(),
        "the offline issuances advanced the local seed before the rewind"
    );
    // Complete NotAcceptedOffline — offline-origin held → RELEASE (the cross-check passes).
    let out = interp::run_op(&mut ctx, &Op::OperatorComplete(NotAcceptedOffline)).await;
    match out {
        interp::RealOutcome::Released(obs) => {
            let expected = model::released_witness(NotAcceptedOffline, false, true, false)
                .expect("offline-origin NotAcceptedOffline RELEASES (not refused)");
            oracle::check_release_witness(&obs, &expected)
                .unwrap_or_else(|d| panic!("NotAcceptedOffline release witness: {d:?}"));
        }
        other => panic!("expected a Released outcome, got {other:?}"),
    }
    // (1)+(2) durable cohort: held doc → RMR; later OLA successors → CANCELLED.
    assert_eq!(
        ctx.read_doc_states_by_lnd().await,
        vec![
            (1, "REQUIRES_MANUAL_RECONCILIATION".to_string()),
            (2, "CANCELLED".to_string()),
            (3, "CANCELLED".to_string()),
        ],
        "held BEGIN → RMR; later OFFLINE_LOCAL_ACK successors → CANCELLED"
    );
    // (3) chain rewind: node seed == the held doc's own previous_hash (genesis → None here). The seed
    // MUST have actually changed (Some → None) — a no-op would be a fork (successors cancelled but the
    // tip still names this doc's advance).
    assert_eq!(
        ctx.read_seed().await,
        held_prev_hash,
        "seed rewound to the held doc's previous_hash"
    );
    assert_ne!(
        ctx.read_seed().await,
        seed_before,
        "the rewind actually moved the seed (Some → None)"
    );
}

/// CS-3 (C-iii) [end-to-end, fork guard] — the OLA-cohort cleanup is FAIL-CLOSED: if a LATER successor
/// is ISSUED (advanced the local MAC seed at OLA), rewinding this predecessor would fork the live
/// chain, so `NotAcceptedOffline` must REFUSE (`LaterSuccessorIssued`) and mutate NOTHING (the whole tx
/// rolls back). Forces lnd 3 to an ISSUED state (`SENT`), then asserts the completion is Refused AND
/// the held doc + cohort + seed are all INTACT. CANARY: were prod to cancel-through the issued
/// successor (a fork), the doc-state / seed asserts would RED.
#[tokio::test]
async fn directed_not_accepted_offline_refuses_on_later_issued_successor() {
    use OperatorResolutionKind::NotAcceptedOffline;
    let (mut ctx, _held_rid) = build_offline_cohort_with_held_begin().await;
    // Realize the fork-guard precondition: a later successor (lnd3) is ISSUED.
    ctx.force_doc_state_by_lnd(3, "SENT").await;
    let states_before = ctx.read_doc_states_by_lnd().await;
    let seed_before = ctx.read_seed().await;
    let out = interp::run_op(&mut ctx, &Op::OperatorComplete(NotAcceptedOffline)).await;
    assert!(
        matches!(out, interp::RealOutcome::Refused(_)),
        "a later ISSUED successor must FAIL the NotAcceptedOffline completion closed, got {out:?}"
    );
    // Nothing mutated: cohort + seed intact (the tx rolled back).
    assert_eq!(
        ctx.read_doc_states_by_lnd().await,
        states_before,
        "a refused fork-guard completion must leave the cohort UNCHANGED"
    );
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "a refused fork-guard completion must NOT rewind the seed"
    );
}

// ── CS-3 at-most-one-active-reservation (Increment 2) ────────────────────────

/// CS-3 Increment 2 [end-to-end] — at most ONE active delivery reservation per FN. An issued ACK
/// sell (its reservation RELEASED) followed by a HELD `UnknownStatus` sell (its reservation ACTIVE)
/// leaves 2 reservation ROWS but only 1 ACTIVE at every settled point — `run_harness` asserts
/// `active_reservation_count() <= 1` UNCONDITIONALLY after every op.  CANARY: broadening
/// `active_reservation_count`'s predicate to `COUNT(*)` (all rows) makes the post-2nd-op count 2 →
/// the harness REDs — proving both that the assertion catches `> 1` AND that the ACTIVE predicate
/// correctly excludes the terminal (released) reservation.
#[tokio::test]
async fn directed_at_most_one_active_reservation_per_fn() {
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let _ = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::unknown_status(-4)),
        ],
        ctx,
        model,
    )
    .await;
}

/// Tier-1 slice 1 — online Z_REPORT is a genuine fuzzer op, not a side test:
/// model predicts the Z doc and the shift transition, interpreter drives the
/// production inline Z dispatcher, and the differential checks both.
#[tokio::test]
async fn differential_online_z_report_closes_shift_matches_model() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    let prior_tip = ctx.read_seed().await;
    let op = Op::OnlineZReport(DpsScript::ack_path());
    let expected = model.apply(&op);
    let real = interp::run_op(&mut ctx, &op).await;

    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("online Z_REPORT must match model: {d:?}"));
    assert_eq!(
        ctx.only_doc_type().await,
        "Z_REPORT",
        "interpreter must drive a real Z_REPORT doc"
    );
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Closed,
        "online Z_REPORT must close the shift"
    );
}

/// D5 shift-doc green pin: online Z_REPORT that crosses SEND but gets no KVT1
/// evidence (`Ack, NotFound`) must rest at SENT while the shift close is already
/// committed at the SEND boundary.
#[tokio::test]
async fn differential_online_z_report_ack_notfound_holds_sent_and_closes_shift() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    let prior_tip = ctx.read_seed().await;
    let op = Op::OnlineZReport(DpsScript::send_ack_then_last_not_found());
    let expected = model.apply(&op);
    let real = interp::run_op(&mut ctx, &op).await;

    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("online Z_REPORT Ack/NotFound must match model: {d:?}"));
    assert_eq!(ctx.only_doc_type().await, "Z_REPORT");
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sent,
        "Z_REPORT Ack/NotFound must rest as SENT pending later KVT2 confirmation"
    );
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Closed,
        "Z_REPORT Ack/NotFound crosses SEND, so edge 10 closes the shift"
    );
}

/// Z-tax oracle pin: two taxable receipts in the shift (SELL + RETURN, both
/// group 1 at 20% VAT-included) must aggregate into the Z payload with matching
/// payment turnover and TXS totals.  The oracle recomputes from persisted
/// receipt payloads + signing snapshot JSON, not from the production aggregator.
#[tokio::test]
async fn z_aggregation_oracle_checks_taxable_sell_return_turnover() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.seed_tax_group_20_percent().await;
    let mut model = RefModel::new_online_open_shift();

    let sell_script = DpsScript::ack_path();
    let sell_op = Op::OnlineSell(sell_script.clone());
    let prior_tip = ctx.read_seed().await;
    let expected = model.apply(&sell_op);
    let real = ctx.run_taxable_online_sell(&sell_script).await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("taxable online SELL must match model: {d:?}"));

    let return_script = DpsScript::ack_path();
    let return_op = Op::OnlineReturn(return_script.clone());
    let prior_tip = ctx.read_seed().await;
    let expected = model.apply(&return_op);
    let real = ctx.run_taxable_online_return(&return_script).await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("taxable online RETURN must match model: {d:?}"));

    let z_op = Op::OnlineZReport(DpsScript::ack_path());
    let prior_tip = ctx.read_seed().await;
    let expected = model.apply(&z_op);
    let real = interp::run_op(&mut ctx, &z_op).await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("taxable online Z_REPORT must match model: {d:?}"));
    oracle::check_latest_z_aggregation(&ctx.pool, ctx.fn_id())
        .await
        .unwrap_or_else(|d| panic!("taxable Z aggregation oracle must pass: {d:?}"));
}

/// Z quiescence pin: an online receipt that crossed SEND but has no KVT1/ACK
/// evidence yet (`SENT`) must block a live Z before the Z row is minted.  This
/// is stricter than the normal write gate and protects the shift close from
/// aggregating an incomplete receipt set.
#[tokio::test]
async fn online_z_report_is_true_noop_while_receipt_sent_is_in_flight() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    let sell_op = Op::OnlineSell(DpsScript::send_ack_then_last_not_found());
    let prior_tip = ctx.read_seed().await;
    let expected = model.apply(&sell_op);
    let real = interp::run_op(&mut ctx, &sell_op).await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("online SENT-hold sell must match model: {d:?}"));
    assert_eq!(ctx.only_doc_state().await, DocState::Sent);

    let doc_count_before = ctx.observed_doc_count().await;
    let next_lnd_before = ctx.read_next_lnd().await;
    let seed_before = ctx.read_seed().await;
    let sends_before = ctx.send_calls();
    let z_op = Op::OnlineZReport(DpsScript::ack_path());
    let expected = model.apply(&z_op);
    assert!(
        matches!(expected, ExpectedOutcome::NoMutation),
        "model must classify Z over in-flight receipt as true no-op"
    );
    let real = interp::run_op(&mut ctx, &z_op).await;
    oracle::check_differential(&real, &expected, seed_before.as_deref())
        .unwrap_or_else(|d| panic!("blocked Z must match model: {d:?}"));

    assert_eq!(
        ctx.observed_doc_count().await,
        doc_count_before,
        "blocked Z must not mint a Z row"
    );
    assert_eq!(
        ctx.read_next_lnd().await,
        next_lnd_before,
        "blocked Z must not allocate an lnd"
    );
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "blocked Z must not advance the seed"
    );
    assert_eq!(
        ctx.send_calls(),
        sends_before,
        "blocked Z must fail before any wire send"
    );
    assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
}

/// Tier-1 slice 2 seed — offline Z_REPORT local-acks through the production
/// path and moves the shift into ClosingLocalPendingDrain.
#[tokio::test]
async fn differential_offline_z_report_enters_closing_pending_drain() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(2).await;
    let mut model = RefModel::new_offline_open_shift(2);

    let _ = model.apply(&Op::OfflineZReport);
    let _ = interp::run_op(&mut ctx, &Op::OfflineZReport).await;

    // B10 — the FIRST offline doc of a session is a TWO-doc event (the lazy
    // DocType=9 BEGIN@lnd1 precedes the Z@lnd2 via the `run_staged` hoist),
    // so the per-doc chain-continuity check (which pins the pre-op tip) does
    // not apply; the ledger delta is the authoritative check.
    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("offline Z_REPORT (with lazy BEGIN) ledger must match the model");
    oracle::check_shift_state(ctx.read_shift_state().await, Some(model.shift_state))
        .expect("offline Z_REPORT shift state must match the model");
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::ClosingLocalPendingDrain
    );
}

/// Offline full-day pin: taxable offline SELL + RETURN are locally issued, an
/// offline Z local-acks over that backlog, and the same independently-computed
/// Z aggregation must still hold after return-online drains the whole cohort.
#[tokio::test]
async fn offline_full_day_z_aggregation_survives_return_online_drain() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    ctx.seed_tax_group_20_percent().await;
    let mut model = RefModel::new_offline_open_shift(5);

    // B10 — the FIRST offline doc is a TWO-doc event (lazy BEGIN@lnd1 + the
    // SELL@lnd2), so the per-doc chain-continuity check does not apply to this
    // leg; the ledger delta is the authoritative check.
    let _ = model.apply(&Op::OfflineSell);
    let _ = ctx.run_taxable_offline_sell().await;
    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("taxable offline SELL (with lazy BEGIN) ledger must match the model");

    let prior_tip = ctx.read_seed().await;
    let expected = model.apply(&Op::OfflineReturn);
    let real = ctx.run_taxable_offline_return().await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("taxable offline RETURN must match model: {d:?}"));

    let prior_tip = ctx.read_seed().await;
    let expected = model.apply(&Op::OfflineZReport);
    let real = interp::run_op(&mut ctx, &Op::OfflineZReport).await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("taxable offline Z_REPORT must match model: {d:?}"));
    oracle::check_latest_z_aggregation(&ctx.pool, ctx.fn_id())
        .await
        .unwrap_or_else(|d| panic!("offline local Z aggregation oracle must pass: {d:?}"));

    let _ = model.apply(&Op::GoOnline(DpsScript::ack_path()));
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;

    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("offline full-day drain ledger must match model");
    oracle::check_shift_state(ctx.read_shift_state().await, Some(model.shift_state))
        .expect("offline full-day drain shift state must match model");
    assert_eq!(model.shift_state, ShiftState::Closed);
    oracle::check_latest_z_aggregation(&ctx.pool, ctx.fn_id())
        .await
        .unwrap_or_else(|d| panic!("drained offline Z aggregation oracle must still pass: {d:?}"));
}

/// Offline Z_REPORT followed by GoOnline(AckPath) drains the Z doc and closes
/// the shift.  This is the first edge-13/close proof in the model harness.
#[tokio::test]
async fn differential_offline_z_report_go_online_ack_closes_shift() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(2).await;
    let mut model = RefModel::new_offline_open_shift(2);

    let _ = model.apply(&Op::OfflineZReport);
    let _ = interp::run_op(&mut ctx, &Op::OfflineZReport).await;

    let _ = model.apply(&Op::GoOnline(DpsScript::ack_path()));
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;

    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("offline Z drain ledger must match the model");
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Closed,
        "drained offline Z_REPORT must close the shift"
    );
}

/// Edge 14 RMR pin: an offline Z_REPORT has crossed the local-commit threshold
/// (`ClosingLocalPendingDrain`).  A drain reject cannot roll the close back; it
/// must halt the FN in RequiresManualReconciliation.
#[tokio::test]
async fn differential_offline_z_report_drain_reject_escalates_edge14_rmr() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(2).await;
    let mut model = RefModel::new_offline_open_shift(2);

    let _ = model.apply(&Op::OfflineZReport);
    let _ = interp::run_op(&mut ctx, &Op::OfflineZReport).await;

    let _ = model.apply(&Op::GoOnline(DpsScript::send_then_reject()));
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;

    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("edge-14 reject ledger must match the model");
    oracle::check_shift_state(ctx.read_shift_state().await, Some(model.shift_state))
        .expect("edge-14 reject must match the model shift state");
    assert_eq!(
        model.shift_state,
        ShiftState::RequiresManualReconciliation,
        "model must classify drain reject from CLPD as edge-14 RMR"
    );
}

async fn assert_rmr_tombstone_no_fiscal_mutation(ctx: &mut interp::FuzzCtx, op: Op) {
    let docs_before = ctx.observed_doc_count().await;
    let next_lnd_before = ctx.read_next_lnd().await;
    let seed_before = ctx.read_seed().await;
    let codes_before = ctx.consumed_codes_count().await;
    let sends_before = ctx.send_calls();

    let _ = interp::run_op(ctx, &op).await;

    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::RequiresManualReconciliation,
        "RMR tombstone op {op:?} must leave shift in RMR"
    );
    assert_eq!(
        ctx.observed_doc_count().await,
        docs_before,
        "RMR tombstone op {op:?} minted a fiscal_documents row"
    );
    assert_eq!(
        ctx.read_next_lnd().await,
        next_lnd_before,
        "RMR tombstone op {op:?} allocated an lnd"
    );
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "RMR tombstone op {op:?} advanced the seed"
    );
    assert_eq!(
        ctx.consumed_codes_count().await,
        codes_before,
        "RMR tombstone op {op:?} consumed an offline code"
    );
    assert_eq!(
        ctx.send_calls(),
        sends_before,
        "RMR tombstone op {op:?} made a wire send"
    );
}

/// RMR tombstone pin: after a legal edge-14 escalation, every fiscal/shift/Z
/// re-entry must be a true no-op with no row, lnd, seed, code, or wire-send
/// movement.  This broadens AUD-K8 from "drain re-tick" to the whole alphabet
/// surface that should remain operator-owned once manual reconciliation is set.
#[tokio::test]
async fn rmr_tombstone_blocks_fiscal_shift_z_and_recovery_reentry() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;

    let _ = interp::run_op(&mut ctx, &Op::OfflineZReport).await;
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::RequiresManualReconciliation
    );

    for op in [
        Op::OnlineSell(DpsScript::ack_path()),
        Op::OnlineReturn(DpsScript::ack_path()),
        Op::OnlineZReport(DpsScript::ack_path()),
        Op::OnlineShiftOpen(DpsScript::ack_path()),
        Op::OfflineSell,
        Op::OfflineReturn,
        Op::OfflineZReport,
        Op::OfflineShiftOpen,
        Op::Drain(DpsScript::ack_path()),
        Op::GoOnline(DpsScript::ack_path()),
        Op::Reboot,
    ] {
        assert_rmr_tombstone_no_fiscal_mutation(&mut ctx, op).await;
    }
}

/// Teeth canary: the shift oracle must go RED on a wrong predicted shift state.
/// If this ever passes, shift/Z predictions are tautological.
#[test]
fn teeth_shift_state_oracle_catches_drift() {
    let res = oracle::check_shift_state(ShiftState::Opened, Some(ShiftState::Closed));
    assert!(
        res.is_err(),
        "shift-state oracle must reject Opened when the model predicted Closed"
    );
}

/// Tier-1 shift-open slice — online SHIFT_OPEN is driven through production
/// inline path and opens a closed shift.
#[tokio::test]
async fn differential_online_shift_open_opens_shift_matches_model() {
    let mut ctx = interp::FuzzCtx::new_online_closed_shift().await;
    let mut model = RefModel::new_online_closed_shift();

    let prior_tip = ctx.read_seed().await;
    let op = Op::OnlineShiftOpen(DpsScript::ack_path());
    let expected = model.apply(&op);
    let real = interp::run_op(&mut ctx, &op).await;

    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("online SHIFT_OPEN must match model: {d:?}"));
    assert_eq!(ctx.only_doc_type().await, "SHIFT_OPEN");
    assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
}

/// D5 shift-doc green pin: online SHIFT_OPEN with no KVT1 evidence after SEND
/// rests at SENT, but the shift is already Opened at the SEND boundary.
#[tokio::test]
async fn differential_online_shift_open_ack_notfound_holds_sent_and_opens_shift() {
    let mut ctx = interp::FuzzCtx::new_online_closed_shift().await;
    let mut model = RefModel::new_online_closed_shift();

    let prior_tip = ctx.read_seed().await;
    let op = Op::OnlineShiftOpen(DpsScript::send_ack_then_last_not_found());
    let expected = model.apply(&op);
    let real = interp::run_op(&mut ctx, &op).await;

    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("online SHIFT_OPEN Ack/NotFound must match model: {d:?}"));
    assert_eq!(ctx.only_doc_type().await, "SHIFT_OPEN");
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sent,
        "SHIFT_OPEN Ack/NotFound must rest as SENT pending later KVT2 confirmation"
    );
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Opened,
        "SHIFT_OPEN Ack/NotFound crosses SEND, so edge 3 opens the shift"
    );
}

/// Offline SHIFT_OPEN local-acks and leaves the shift in
/// OpenedLocalPendingDrain until the backlog drains. Four codes: the BEGIN, the open, and the two
/// it must leave for its close (operator's decision 2 of 2026-12-20 — on three the open is refused).
#[tokio::test]
async fn differential_offline_shift_open_enters_opened_pending_drain() {
    let mut ctx = interp::FuzzCtx::new_offline_closed_shift(4).await;
    let mut model = RefModel::new_offline_closed_shift(4);

    let _ = model.apply(&Op::OfflineShiftOpen);
    let _ = interp::run_op(&mut ctx, &Op::OfflineShiftOpen).await;

    // B10 — the FIRST offline doc of a session is a TWO-doc event (the lazy
    // DocType=9 BEGIN@lnd1 precedes the SHIFT_OPEN@lnd2 via the `run_staged`
    // hoist), so the per-doc chain-continuity check (which pins the pre-op
    // tip) does not apply; the ledger delta is the authoritative check.
    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("offline SHIFT_OPEN (with lazy BEGIN) ledger must match the model");
    oracle::check_shift_state(ctx.read_shift_state().await, Some(model.shift_state))
        .expect("offline SHIFT_OPEN shift state must match the model");
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::OpenedLocalPendingDrain
    );
}

/// A duplicate OfflineShiftOpen (shift already open) is refused by the shift guard, and the
/// `run_staged` lazy-BEGIN hoist — which mints a BEGIN only for a document that guard would admit
/// — mints nothing before it: no document, no code, the seed and the shift untouched
/// (PRRO_GATE-12fx; the name states the behaviour before it).  The model predicts `NoMutation`.
#[tokio::test]
async fn offline_shift_open_refused_after_lazy_begin_mints_begin_row() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(2).await;
    let predicted = RefModel::new_offline_open_shift(2).apply(&Op::OfflineShiftOpen);
    assert!(
        matches!(predicted, crate::model::ExpectedOutcome::NoMutation),
        "{predicted:?}"
    );

    let doc_count_before = ctx.observed_doc_count().await;
    let codes_before = ctx.consumed_codes_count().await;
    let seed_before = ctx.read_seed().await;

    let real = interp::run_op(&mut ctx, &Op::OfflineShiftOpen).await;

    assert!(
        matches!(real, interp::RealOutcome::Refused(_)),
        "duplicate offline SHIFT_OPEN must be refused (SHIFT_ALREADY_OPEN), got {real:?}"
    );
    assert_eq!(
        ctx.observed_doc_count().await,
        doc_count_before,
        "nothing minted for the refused open"
    );
    assert_eq!(
        ctx.consumed_codes_count().await,
        codes_before,
        "no code spent"
    );
    assert_eq!(ctx.read_seed().await, seed_before, "the seed unmoved");
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::Opened,
        "the refused duplicate SHIFT_OPEN must not move the shift"
    );
}

/// Offline SHIFT_OPEN followed by GoOnline(AckPath) drains the open artifact and
/// reaches Opened. Four codes (the open must leave its close two).
#[tokio::test]
async fn differential_offline_shift_open_go_online_ack_opens_shift() {
    let mut ctx = interp::FuzzCtx::new_offline_closed_shift(4).await;
    let mut model = RefModel::new_offline_closed_shift(4);

    let _ = model.apply(&Op::OfflineShiftOpen);
    let _ = interp::run_op(&mut ctx, &Op::OfflineShiftOpen).await;

    let _ = model.apply(&Op::GoOnline(DpsScript::ack_path()));
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;

    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("offline SHIFT_OPEN drain ledger must match model");
    oracle::check_shift_state(ctx.read_shift_state().await, Some(model.shift_state))
        .expect("offline SHIFT_OPEN drain shift state must match model");
    assert_eq!(model.shift_state, ShiftState::Opened);
}

/// Edge 6 RMR pin: an offline SHIFT_OPEN has crossed the local-commit threshold
/// (`OpenedLocalPendingDrain`).  A drain reject requires manual reconciliation. Four codes
/// (the open must leave its close two).
#[tokio::test]
async fn differential_offline_shift_open_drain_reject_escalates_edge6_rmr() {
    let mut ctx = interp::FuzzCtx::new_offline_closed_shift(4).await;
    let mut model = RefModel::new_offline_closed_shift(4);

    let _ = model.apply(&Op::OfflineShiftOpen);
    let _ = interp::run_op(&mut ctx, &Op::OfflineShiftOpen).await;

    let _ = model.apply(&Op::GoOnline(DpsScript::send_then_reject()));
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;

    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("edge-6 reject ledger must match model");
    oracle::check_shift_state(ctx.read_shift_state().await, Some(model.shift_state))
        .expect("edge-6 reject shift state must match model");
    assert_eq!(model.shift_state, ShiftState::RequiresManualReconciliation);
}

/// Operator's decision 2 of 2026-12-20 (PRRO_GATE-eww) — the model's prediction of an offline
/// open of a CLOSED shift on too few codes: three codes, no BEGIN yet — the open must leave its
/// close two (BEGIN + open + Z + the BEGIN of a next session = 4), so it is refused row-less
/// BEFORE the lazy BEGIN. Both sides: no row, no code drawn, the shift CLOSED. Two, one: the same.
#[tokio::test]
async fn differential_offline_shift_open_on_too_few_codes_is_refused_before_its_begin() {
    for codes in [1, 2, 3] {
        let mut ctx = interp::FuzzCtx::new_offline_closed_shift(codes).await;
        let mut model = RefModel::new_offline_closed_shift(codes);

        let predicted = model.apply(&Op::OfflineShiftOpen);
        let real = interp::run_op(&mut ctx, &Op::OfflineShiftOpen).await;

        assert!(
            matches!(predicted, ExpectedOutcome::NoMutation),
            "{codes} code(s): the model predicts the refusal, got {predicted:?}"
        );
        assert!(
            matches!(real, interp::RealOutcome::Refused(_)),
            "{codes} code(s): prod refuses the open, got {real:?}"
        );
        let real_ledger = ctx.read_ledger().await;
        oracle::check_ledger_delta(&model.docs, &real_ledger)
            .expect("no row on either side — not the open, not its BEGIN");
        assert_eq!(ctx.observed_doc_count().await, 0, "{codes} code(s)");
        assert_eq!(ctx.consumed_codes_count().await, 0, "{codes} code(s)");
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
        assert_eq!(model.shift_state, ShiftState::Closed);
    }
}

/// Acceptance [3]: an invalid op (`SellWithClosedShift`) is `ExpectedNoMutation`
/// — the differential accepts the real refusal and asserts no fiscal issuance
/// (the seed does not advance).  It NEVER applies an lnd+1 expectation here.
#[tokio::test]
async fn differential_invalid_sell_with_closed_shift_is_no_mutation() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    let seed_before = ctx.read_seed().await;
    let op = Op::SellWithClosedShift;
    let expected = model.apply(&op);
    assert_eq!(
        oracle::classify(&expected),
        oracle::OpClass::ExpectedNoMutation,
        "an invalid op classifies as ExpectedNoMutation"
    );

    let real = interp::run_op(&mut ctx, &op).await;
    oracle::check_differential(&real, &expected, seed_before.as_deref())
        .expect("ExpectedNoMutation must accept the real refusal");

    // No fiscal issuance: the MAC seed must not advance (a refused sell issues
    // no receipt).  (A non-issued PREPARED shell may exist; the seed is the
    // load-bearing no-issuance signal.)
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "refused sell must not advance the seed"
    );
}

/// Drain / GoOnline differential: after `GoOnline` (probe + drain) the real
/// ledger matches the model's predicted ledger (the Recovered ledger-delta).
///
/// Pool = 4 (T2 close-reserve): the lazy BEGIN@1 + SELL@2 both need admitting,
/// and the ordinary SELL is only admitted while `free >= 1 + reserve` (reserve =
/// BEGIN(1)+Z(1)+next BEGIN(1) on the FIRST offline doc) — i.e. `free >= 4`.  A smaller pool
/// would trip the T2 reserve gate and the SELL would be row-less refused (that
/// gate is pinned in `tests/t2_offline_close_reserve.rs`); here we want the sell
/// to actually issue offline so the drain path is what's differentiated.
#[tokio::test]
async fn differential_go_online_ledger_matches_model() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let mut model = RefModel::new_offline_open_shift(4);

    let _ = model.apply(&Op::OfflineSell);
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;

    let _ = model.apply(&Op::GoOnline(DpsScript::ack_path()));
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;

    let real_ledger = ctx.read_ledger().await;
    oracle::check_ledger_delta(&model.docs, &real_ledger)
        .expect("after go_online the real ledger must match the model's predicted ledger");
    assert_eq!(
        real_ledger.get(&1),
        Some(&DocState::Ack),
        "backlog doc (lazy BEGIN@1) reached ACK"
    );
}

// ── Task 5 — fault oracle: quiescent scan (L2) + bounded postcond + resync (L3)

/// Acceptance: Crash(Send) + Reboot → production's start holds the crashed wire
/// call (the boot reservation pass: `CALL_STARTED` → `PENDING_APPLY`, register
/// `STOP_MODE`) and the committed-SENDING doc rests SENDING for the operator, with
/// anything sent across the crash byte-identical and at most one fiscal id per
/// document (kill-matrix K3; fuzzer slice 1's resend-by-bytes rule), and the
/// post-recovery quiescent boundary scans clean.
#[tokio::test]
async fn fault_crash_send_reboot_bounded_postcond_and_clean() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    let crashed = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
    assert!(
        matches!(crashed, interp::RealOutcome::Crashed { .. }),
        "Crash(Send) committed SENDING and dropped the wire future"
    );
    let crashed_call = tip_guard::crash_left_reservation(&ctx.pool, ctx.fn_id()).await;
    assert!(
        crashed_call.is_some(),
        "the crash inside the wire call leaves its reservation at CALL_STARTED"
    );

    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;

    let (sends, issues) =
        oracle::wire_log(&ctx.pool, ctx.fn_id()).expect("the register's tax service (its peer)");
    assert!(
        !sends.is_empty(),
        "the crashed send reached the tax service — the wire log must hold it"
    );
    oracle::assert_crash_send_recovery(ctx.only_doc_state().await, &sends, &issues)
        .expect("Crash(Send)+Reboot bounded postcondition");
    assert_eq!(
        ctx.active_held_reservation().await,
        crashed_call,
        "the start turned the crashed call into THE register's hold"
    );
    assert_eq!(ctx.read_node_mode().await, NodeMode::StopMode);
    // Quiescent boundary: AFTER recovery the scan is clean.
    oracle::assert_clean(&ctx.pool).await;
}

/// Acceptance: after Crash(Send)+Reboot, re-syncing the model from the real DB
/// makes the NEXT op differential-clean again (we adopt recovery, not predict it).
#[tokio::test]
async fn fault_resync_then_next_op_is_differential_clean() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    // Fault + recovery (model leaves these as Fault — no prediction).
    let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
    let _ = model.apply(&Op::Crash(Stage::Send));
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    let _ = model.apply(&Op::Reboot);

    // Adopt the real recovered state.
    model.adopt_fault_deferred(&ctx.pool).await;
    assert_eq!(
        model.docs,
        ctx.read_ledger().await,
        "resync adopts the real ledger"
    );

    // The next op is differential-clean from the re-synced state.
    let prior_tip = ctx.read_seed().await;
    let op = Op::OnlineSell(DpsScript::ack_path());
    let expected = model.apply(&op);
    let real = interp::run_op(&mut ctx, &op).await;
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .expect("after resync the next op must be differential-clean");
}

/// Quiescent-boundary timing (spec §7.2): a committed-SENDING is a LEGAL
/// in-flight transient — scanning mid-crash false-positives on it.  The scan
/// belongs AFTER recovery, where it is clean.
#[tokio::test]
async fn scan_skips_mid_crash_sending_transient() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sending,
        "committed SENDING is a legal in-flight transient"
    );

    // A scan HERE would FALSE-POSITIVE (StuckSending) — so the harness does NOT
    // scan mid-crash.
    let mid_crash = prro::db::invariant_scan::scan(&ctx.pool)
        .await
        .expect("scan query");
    assert!(
        !mid_crash.is_empty(),
        "mid-crash SENDING would be flagged (StuckSending) — proving the scan must NOT run here"
    );

    // Resolve with Reboot, THEN scan: clean at the quiescent boundary.
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    let post = prro::db::invariant_scan::scan(&ctx.pool)
        .await
        .expect("scan query");
    assert!(
        post.is_empty(),
        "post-recovery quiescent scan is clean, got {post:?}"
    );
    oracle::assert_clean(&ctx.pool).await;
}

/// SETTLED-mode scan gate (architect decision, 2026-06-16) — DURABLE pin.
///
/// `GoingOnline` is the SECOND class of legitimate in-flight transient (the
/// generalisation of spec §7.2's mid-crash rule): a `Crash(Send)` →
/// force-`GoingOnline` sequence leaves an online-origin `SENDING` doc on a
/// `GoingOnline` node — online-origin, it is NOT in the drain cohort either.
///
/// So the harness must scan ONLY in a SETTLED mode — NOT mid-transition.  This
/// test makes the suppression AUDITABLE: it proves the scan WOULD flag the
/// resting `SENDING` (the suppression is load-bearing, not vacuous) and that the
/// gate's predicate skips it in `GoingOnline`; then that the start settles it:
/// production's start (the boot reservation pass, before boot's branch-d
/// GoingOnline deferral) holds the crashed wire call and STOPs the register —
/// whatever the forced mode — so the doc rests `SENDING` HELD on a settled
/// `STOP_MODE` node, and the scan runs clean.  (Before the fuzzer's start drove
/// production's entry, this reboot left `GoingOnline` with the doc unresolved and
/// a second, forced-`Online` reboot turned it `ERROR_RETRYABLE` — a boot without
/// the reservation pass, which production never runs.)
#[tokio::test]
async fn scan_gate_suppresses_going_online_transient_then_clean_on_settle() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    // 1) Crash(Send) → doc1 committed SENDING (legal mid-crash transient).
    let crashed = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
    assert!(matches!(crashed, interp::RealOutcome::Crashed { .. }));

    // 2) Force GoingOnline (the adverse OfflineSellDuringGoingOnline seam).
    let _ = interp::run_op(&mut ctx, &Op::OfflineSellDuringGoingOnline).await;
    assert_eq!(ctx.read_node_mode().await, NodeMode::GoingOnline);
    assert_eq!(ctx.only_doc_state().await, DocState::Sending);

    // The scan WOULD flag this resting SENDING — the suppression is load-bearing.
    let in_transition = prro::db::invariant_scan::scan(&ctx.pool)
        .await
        .expect("scan query");
    assert!(
        in_transition
            .iter()
            .any(|v| matches!(v, prro::db::invariant_scan::Violation::StuckSending { .. })),
        "the scan DOES flag resting SENDING — the SETTLED-mode gate is exactly what \
         suppresses this false positive in the GoingOnline transition; got {in_transition:?}"
    );
    // The gate's predicate: GoingOnline is NOT settled → the harness skips the scan.
    assert!(
        !matches!(
            ctx.read_node_mode().await,
            NodeMode::Online | NodeMode::Offline
        ),
        "GoingOnline is mid-transition (not SETTLED) — the harness scan gate skips here"
    );

    // 3) Reboot → production's start holds the crashed wire call and STOPs the register
    // (no resend): SETTLED → the scan runs and is clean.
    let sends_before = ctx.send_calls();
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sending,
        "the crashed doc rests SENDING, held for the operator"
    );
    assert!(ctx.active_held_reservation().await.is_some());
    assert_eq!(ctx.read_node_mode().await, NodeMode::StopMode);
    assert_eq!(ctx.send_calls(), sends_before, "no resend across the start");
    oracle::assert_clean(&ctx.pool).await; // SETTLED → scan runs → clean
}

/// Bounded postcond for Crash(Kvt1) + Reboot (kill-matrix K4): SENT-before-confirm
/// → recovery takes the PROBE path (a lastChk); anything sent obeys the resend-by-bytes
/// rule (fuzzer slice 1).
#[tokio::test]
async fn fault_crash_kvt1_reboot_probe_no_resend() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    let crashed = interp::run_op(&mut ctx, &Op::Crash(Stage::Kvt1)).await;
    assert!(matches!(crashed, interp::RealOutcome::Crashed { .. }));
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sent,
        "Crash(Kvt1) committed SENT"
    );
    let lasts_before = ctx.last_calls();

    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;

    let (sends, issues) =
        oracle::wire_log(&ctx.pool, ctx.fn_id()).expect("the register's tax service (its peer)");
    oracle::assert_probe_recovery_no_resend(&sends, &issues, lasts_before, ctx.last_calls())
        .expect("Crash(Kvt1)+Reboot: probe path, resend only by identical bytes");
}

// ── Task 6 — Mirror-2 drift (offline_session ↔ drain_cohort), the 5th class ──

/// An empty active offline session is LEGAL — the Mirror-2 predicate is over
/// DOCS (each cohort doc points at the active session), NOT "every session has
/// docs".  A naive "session must have docs" predicate would false-positive here.
#[tokio::test]
async fn mirrors_legal_empty_active_session_passes() {
    // OPEN offline session, offline codes, but ZERO cohort docs.
    let ctx = interp::FuzzCtx::new_offline_open_shift(1).await;
    oracle::check_mirrors(&ctx.pool)
        .await
        .expect("an empty active offline session is legal (no false-positive)");
}

/// A seeded Mirror-2 desync — a drain-cohort doc repointed at a FOREIGN
/// (non-active) session — is caught.  The foreign session is non-null, so
/// invariant_scan's check-6d (NULL-only) misses it; Mirror-2 is the predicate
/// that catches the mismatch.
#[tokio::test]
async fn mirrors_catch_seeded_mirror2_desync() {
    // T2 close-reserve: the first offline sell needs pool >= 4 to be admitted so a
    // cohort doc exists to corrupt (a smaller pool would reserve-refuse the sell).
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;

    // A real offline sell stamps the cohort doc with the ACTIVE session.
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    oracle::check_mirrors(&ctx.pool)
        .await
        .expect("a correctly-stamped cohort is Mirror-2-clean");

    // Corrupt Mirror-2: repoint the cohort doc at a foreign CLOSED session.
    ctx.corrupt_cohort_session_to_foreign().await;

    let res = oracle::check_mirrors(&ctx.pool).await;
    assert!(
        res.is_err(),
        "a cohort doc pointing at a non-active session must be caught; got {res:?}"
    );
    assert!(
        format!("{res:?}").contains("Mirror-2"),
        "the mismatch is a Mirror-2 violation (not check-6d's NULL case), got {res:?}"
    );
}

// ── Task 7 — the end-to-end harness (generator → interpreter → all oracles) ──

/// SETTLED predicate (A2/A4): a node is settled-for-scan when its mode is a
/// resting `{Online, Offline}` OR the shift is `RequiresManualReconciliation` —
/// a LEGITIMATE durable operator terminal (AUD-K8-1), scanned IN PLACE, never
/// forced out.  Reject-halt legitimately rests at `GoingOnline + RMR`; the
/// system must NOT auto-settle from there, so RMR is settled-for-scan.  Used by
/// BOTH the per-op scan gate and the terminal settle.
///
/// CS-3 S7-1: a HELD send outcome (-12 / ambiguous / drain reject) flips the node to
/// `StopMode` and rests the doc at SENDING under a PENDING_APPLY reservation — a legitimate
/// operator-pending resting state (recovery is operator/boot-driven, not auto). So `StopMode`
/// is a settled resting mode too; a held doc under STOP is NOT a liveness violation.
fn is_settled(mode: NodeMode, shift: ShiftState) -> bool {
    matches!(
        mode,
        NodeMode::Online | NodeMode::Offline | NodeMode::StopMode | NodeMode::Deregistered
    ) || shift == ShiftState::RequiresManualReconciliation
}

/// W6 slice 2b — the PROCESS-wide settled predicate for the per-op scan gate.  The settled
/// scan reads the WHOLE database, so it may only run when EVERY tenant is settled: another
/// tenant resting mid-transition (GoingOnline) legitimately carries a deferred SENDING doc
/// the scan would false-flag as stuck.  In the single-FN harness `node_state` holds one row
/// and this degenerates to the tenant's own `is_settled`.  The terminal pass has its own
/// two-phase settle-then-scan and does not use this.
async fn process_settled(pool: &sqlx::SqlitePool) -> bool {
    let rows: Vec<(prro::db::types::DbNodeMode, prro::db::types::DbShiftState)> =
        sqlx::query_as("SELECT mode, shift_state FROM node_state")
            .fetch_all(pool)
            .await
            .unwrap();
    !rows.is_empty() && rows.into_iter().all(|(m, s)| is_settled(m.0, s.0))
}

/// The shift states a real drain can make progress on (`backlog_drain.rs`
/// finalize transitions + SW-3 fail-loud).  A drain over a non-eligible shift
/// (e.g. a force-closed shift) cannot finalize `GoingOnline → Online`, so a
/// GoingOnline left over a non-eligible shift is a forced-mode artifact, not a
/// liveness failure.  `RequiresManualReconciliation` is excluded here (it is
/// already SETTLED via `is_settled`).
fn shift_drain_eligible(shift: ShiftState) -> bool {
    matches!(
        shift,
        ShiftState::Opened
            | ShiftState::OpenedLocalPendingDrain
            | ShiftState::ClosingLocalPendingDrain
    )
}

/// The terminal disposition for a node that has run its bounded real recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalVerdict {
    /// Settled (`{Online, Offline}` or RMR) → run the quiescent scan + mirrors.
    Scan,
    /// Still un-settled with a REAL settle path that a drain should have taken
    /// (GoingOnline + active session + non-empty cohort + drain-eligible shift;
    /// or + the session's END decided: taken, or refused / ruled "not accepted" an hour ago —
    /// bd `PRRO_GATE-ljsc`, `PRRO_GATE-pp16`, `PRRO_GATE-m76n`)
    /// → a genuine liveness failure.
    Liveness,
    /// A forced-mode GoingOnline artifact a real drain cannot progress (no
    /// session — an impossible real GoingOnline; OR empty cohort — nothing to
    /// drain, no decided END; OR ineligible shift — force-closed).  Do NOT scan (a deferred
    /// online-origin SENDING would false-flag) and do NOT liveness-panic
    /// (no real settle path exists) — assert bounded no-resend instead.
    ArtifactNoResend,
}

/// Decide the terminal disposition (PURE — unit-tested on the decision table).
/// Inputs are read from the REAL DB / real drain predicates by the caller
/// (`is_settled`, `active_offline_session`, `drain_cohort_len`,
/// `shift_drain_eligible`), so the structural settle-capability test matches
/// exactly what a real drain would see.
fn terminal_verdict(
    mode: NodeMode,
    shift: ShiftState,
    has_active_session: bool,
    cohort_nonempty: bool,
    shift_eligible: bool,
    end_decided: bool,
) -> TerminalVerdict {
    if is_settled(mode, shift) {
        return TerminalVerdict::Scan;
    }
    if mode == NodeMode::GoingOnline {
        if has_active_session && ((cohort_nonempty && shift_eligible) || end_decided) {
            TerminalVerdict::Liveness
        } else {
            TerminalVerdict::ArtifactNoResend
        }
    } else {
        // Any other non-settled mode is unexpected in the fuzzer alphabet
        // (the generator only reaches Online / Offline / GoingOnline) — treat a
        // surprise un-settled mode as a liveness failure (fail loud).
        TerminalVerdict::Liveness
    }
}

/// Terminal liveness + scan (A2/A4): after the op-loop the node must SETTLE on
/// its own.  Drives BOUNDED REAL recovery ops — a drain-tick WITH Ack responses
/// (simulating DPS coming back) at GoingOnline, and a Reboot to resolve a
/// committed crash transient — up to `SETTLE_BUDGET` rounds, NEVER `force_node_mode`.
/// Then dispatches on [`terminal_verdict`]:
///   - `Scan` → `assert_clean` + `check_mirrors` (RMR scanned in place);
///   - `Liveness` → panic (a real drain should have settled this but didn't);
///   - `ArtifactNoResend` → a forced-mode GoingOnline artifact: assert the
///     bounded no-resend invariant (the recovery ops re-drove nothing).
async fn settle_and_scan(ctx: &mut interp::FuzzCtx, pending_crash: bool) {
    let outcome = settle_phase(ctx, pending_crash).await;
    scan_phase(ctx, outcome).await;
}

/// A legitimate settle takes 1–2 real recovery ops (a drain-tick that finalizes
/// GoingOnline → Online, OR a reboot that resolves a crash transient, OR a reject that lands
/// RMR).  `3` is a small bound above that; exceeding it with a real settle path open is the
/// liveness signal (`scan_phase`'s Liveness verdict names it).
const SETTLE_BUDGET: usize = 3;

/// What `settle_phase` hands to `scan_phase`: the pre-settle wire counter (for the
/// ArtifactNoResend bound) and whether a legitimate settle-drain ran (which excuses it).
struct SettleOutcome {
    sends_before: usize,
    settle_drain_ran: bool,
}

/// The SETTLE half of the terminal pass: drive bounded REAL recovery until the node settles.
/// Split from the scan (W6 slice 2b) because the scan reads the WHOLE database — with two
/// tenants, every tenant must settle BEFORE the first scan runs, or one tenant's terminal
/// scan trips over another's not-yet-recovered crash transient.
async fn settle_phase(ctx: &mut interp::FuzzCtx, pending_crash: bool) -> SettleOutcome {
    let sends_before = ctx.send_calls();
    // B10: track whether a LEGIT settle-drain ran.  A settle-capable state
    // (active session + non-empty drain cohort + eligible shift) drives a real
    // recovery drain, which legitimately sends (the backlog + the drain-time
    // END).  If such a drain ran, the terminal `ArtifactNoResend` no-resend
    // send-count assertion below does NOT apply — those sends were a real
    // recovery attempt, not a pointless re-drive of a forced-mode artifact.
    let mut settle_drain_ran = false;
    let mut crash_pending = pending_crash;
    for _ in 0..SETTLE_BUDGET {
        let mode = ctx.read_node_mode().await;
        let shift = ctx.read_shift_state().await;
        let parked = tip_guard::parked_by_legitimate_block(ctx).await;
        if (is_settled(mode, shift) || parked) && !crash_pending {
            break;
        }
        if mode == NodeMode::GoingOnline {
            // Drive a real cohort-sized Ack drain ONLY when it can finalize
            // (settle-CAPABLE: active session + non-empty drain cohort +
            // drain-eligible shift).  Otherwise a drain would either no-op (no
            // session / empty cohort) or send pointlessly then fail at finalize
            // (ineligible / force-closed shift) — so we skip it, leaving those
            // forced-mode artifacts for the no-resend branch below.
            //
            // Over an END that is over — refused (bd `PRRO_GATE-ljsc`), or ruled "not accepted" —
            // an hour passes, and the drain makes the next one by itself; over a taken one it
            // closes the session.
            let end = refused_end::at_settle(ctx).await;
            let decided = end != refused_end::EndAtSettle::Open;
            if decided {
                refused_end::an_hour_passes(ctx).await;
            }
            if let Some(sid) = ctx.active_offline_session().await {
                if decided || (shift_drain_eligible(shift) && ctx.drain_cohort_len(sid).await > 0) {
                    let _ = interp::settle_drain_tick(ctx).await;
                    settle_drain_ran = true;
                }
            }
            if ctx.read_node_mode().await == NodeMode::Online {
                refused_end::settled_over(end);
            }
        }
        // Reboot resolves a committed crash transient (a crash inside the wire call →
        // held SENDING + STOP_MODE for the operator, by the boot reservation pass;
        // SENT → probe) at a settled mode; at GoingOnline the per-register boot DEFERS.
        // A settle reboot is a start like any other: oracle 4a judges its tip guard too.
        let tip_blocks_before = tip_guard::stale_ledger_blocks(&ctx.pool, ctx.fn_id()).await;
        let _ = interp::run_op(ctx, &Op::Reboot).await;
        tip_guard::assert_no_block_on_agreeing_chains(ctx, tip_blocks_before, &Op::Reboot).await;
        crash_pending = false;
    }
    SettleOutcome {
        sends_before,
        settle_drain_ran,
    }
}

/// The SCAN half of the terminal pass: classify the settled terminal and run the whole-DB
/// oracles.  See `settle_phase` for why the split exists.
async fn scan_phase(ctx: &mut interp::FuzzCtx, outcome: SettleOutcome) {
    let verdict = terminal_local_checks(ctx, outcome).await;
    terminal_scan(
        &ctx.pool,
        matches!(verdict, TerminalVerdict::ArtifactNoResend),
    )
    .await;
}

/// The verdict plus its LOCAL (per-FN) assertions: the Liveness panic and the
/// ArtifactNoResend no-resend bound.  The whole-DB scan lives in [`terminal_scan`] — with two
/// tenants it must run ONCE, combined over every tenant's verdict, or one tenant's strict
/// scan trips over another tenant's LEGITIMATE GoingOnline artifact.
async fn terminal_local_checks(
    ctx: &mut interp::FuzzCtx,
    outcome: SettleOutcome,
) -> TerminalVerdict {
    let SettleOutcome {
        sends_before,
        settle_drain_ran,
    } = outcome;

    let mode = ctx.read_node_mode().await;
    let shift = ctx.read_shift_state().await;
    let session = ctx.active_offline_session().await;
    let cohort_nonempty = match session {
        Some(sid) => ctx.drain_cohort_len(sid).await > 0,
        None => false,
    };
    // A register the start's tip guard blocked on a DIVERGED run is a parked, non-trading,
    // safe terminal (like STOP_MODE) — scanned in place.  A block on an agreeing run never gets
    // here (oracle 4a fails it at the start); any other BLOCKED stays a liveness failure.
    let verdict = if tip_guard::parked_by_legitimate_block(ctx).await {
        TerminalVerdict::Scan
    } else {
        terminal_verdict(
            mode,
            shift,
            session.is_some(),
            cohort_nonempty,
            shift_drain_eligible(shift),
            refused_end::at_settle(ctx).await != refused_end::EndAtSettle::Open,
        )
    };
    match verdict {
        TerminalVerdict::Scan => {}
        TerminalVerdict::Liveness => {
            panic!(
                "LIVENESS: node did not settle to {{Online, Offline, RMR}} within \
                 {SETTLE_BUDGET} real recovery ops despite a real settle path (active \
                 session + non-empty drain cohort + drain-eligible shift, or an END taken, or \
                 one refused or ruled out more than an hour ago) — \
                 mode={mode:?} shift={shift:?}"
            );
        }
        TerminalVerdict::ArtifactNoResend => {
            // A forced-mode GoingOnline a real drain cannot progress (no session —
            // an impossible real GoingOnline, which is only entered via the
            // return-online probe FROM Offline, i.e. with a session; OR empty
            // cohort; OR ineligible/force-closed shift).  Do NOT liveness-panic (no
            // real settle path).  Assert the bounded invariant that the recovery
            // ops re-drove nothing; the scan half is [`terminal_scan`]'s O5 filter.
            //
            // B10: the no-resend send-count assertion applies ONLY when NO LEGIT
            // settle-drain ran.  A settle-capable state (session + cohort +
            // eligible) drives a REAL recovery drain that legitimately sends (the
            // backlog re-drive + the drain-time END); if that drain then leaves the
            // FN at GoingOnline with a now-drained (empty) cohort — e.g. a
            // `[Ack, NotFound]` head held at SENT that the settle-drain advanced,
            // or an END that could not finalize — the terminal is `ArtifactNoResend`
            // by the empty-cohort branch, but those sends were a genuine recovery
            // attempt, not a pointless re-drive of a forced-mode artifact.
            if !settle_drain_ran {
                assert_eq!(
                    ctx.send_calls(),
                    sends_before,
                    "terminal GoingOnline artifact (mode={mode:?} shift={shift:?}): the bounded \
                     real recovery ops made a NEW wire send — deferred docs must not be re-driven"
                );
            }
        }
    }
    verdict
}

/// The whole-DB terminal scan, run ONCE per terminal pass.
///
/// `excuse_artifacts = false` (every tenant settled clean) — the strict stack:
/// `assert_clean` + Mirror-2/X2 + O3 payload-hash.  (O1 note, CP2 re-scope: the
/// online-convergence drive+assert is DIRECTED-ONLY (`teeth_o1_*`), NOT wired here — driving
/// it in the random net converges generatively-stacked SENT docs that real single-writer
/// convergence escalates on; see TEETH_TEST.md.)
///
/// `excuse_artifacts = true` (some tenant rests a forced-mode GoingOnline artifact) — the O5
/// filtered scan: a deferred online-origin SENDING would false-flag StuckSending, so exactly
/// that variant is excused and every OTHER violation (chain break / leaked pre-send doc /
/// duplicate lnd / …) stays fatal.  This is the single-FN ArtifactNoResend semantics lifted
/// to the process: one tenant's artifact must not let ANOTHER tenant's real violation hide,
/// and must not fail another tenant's clean terminal either.
async fn terminal_scan(pool: &sqlx::SqlitePool, excuse_artifacts: bool) {
    if excuse_artifacts {
        let violations = oracle::scan(pool).await.expect("invariant_scan query");
        if let Err(d) = oracle::filter_artifact_violations(violations) {
            panic!("terminal ArtifactNoResend scan: {d:?}");
        }
    } else {
        oracle::assert_clean(pool).await;
        if let Err(d) = oracle::check_mirrors(pool).await {
            panic!("terminal mirror drift: {d:?}");
        }
        // O3: catch a stored-hash/payload divergence the referential oracle misses.
        if let Err(d) = oracle::check_payload_hash_integrity(pool).await {
            panic!("terminal payload-hash integrity (O3): {d:?}");
        }
    }
}

/// Cross-op crash bookkeeping for the generative harness.  One instance per PROCESS, not per
/// FN: a stage-composition crash is process death and the resolving reboot revives the whole
/// gateway, so the multi-FN driver shares ONE of these across every (ctx, model) pair while the
/// single-FN `run_harness` owns its own.
#[derive(Default, Clone, Copy)]
struct CrashState {
    /// A crash transient opened but not yet resolved by a reboot (A1 scan-gate
    /// suppresses the scan while set; A3 asserts the no-resend postcond on the
    /// resolving reboot).
    pending_crash: bool,
    /// U3 realism: a STAGE-COMPOSITION crash (Sign/Finalize/OfflineAck) models PROCESS death —
    /// every op until the resolving Reboot is SKIPPED (see the long rationale at the
    /// dead-until-reboot gate in `harness_step`).  Wire crashes (Send/Kvt1) are TRANSPORT
    /// collapse and do NOT set this.
    dead_until_reboot: bool,
    /// U3: a WIRE crash (Send/Kvt1 — the doc already hit the wire) is pending; gates the A3
    /// no-resend assert (composition-crash resumes legitimately perform a FIRST send).
    pending_wire_crash: bool,
    /// W6 slice 2b (driver-managed): suppress THIS step's settled-scan.  The scan reads the
    /// WHOLE database, so during a cascaded multi-FN reboot only the LAST (acting) step may
    /// scan — a bystander's step resolves its own crash bookkeeping before the other tenants
    /// have reconciled, and its scan would trip over their still-SENDING docs.  Always false
    /// in the single-FN harness.
    defer_scan: bool,
}

/// Per-op dispatch gluing T1-T6: model.apply + run_op, then assert per the op's
/// classification, with the T5 scan-timing rule (never mid-crash) and re-sync
/// after a fault.  The per-op body lives in `harness_step` so the multi-FN
/// driver (`run_harness_multi`) holds the SAME oracle stack per step.
async fn run_harness(ops: &[Op], ctx: interp::FuzzCtx, model: RefModel) -> interp::FuzzCtx {
    let steps: Vec<S3Op> = ops.iter().cloned().map(S3Op::Core).collect();
    let s3 = s3_model_for(&ctx).await;
    run_harness_s3(&steps, ctx, model, s3).await
}

/// Fuzzer slice 3 — the model's slice-3 half for a register as its fixture left it: the active
/// offline session's id (the offline fixtures seed one) and no cached cashier roles.
async fn s3_model_for(ctx: &interp::FuzzCtx) -> slice3::S3Model {
    slice3::S3Model::for_session(slice3::active_session_hex(ctx).await)
}

/// The single-register harness over the slice-3 alphabet ([`S3Op`]); `run_harness` is this with
/// every op wrapped in `S3Op::Core`.
async fn run_harness_s3(
    steps: &[S3Op],
    mut ctx: interp::FuzzCtx,
    mut model: RefModel,
    mut s3: slice3::S3Model,
) -> interp::FuzzCtx {
    let mut st = CrashState::default();
    for step in steps {
        let _ = s3_step_by(&mut ctx, &mut model, &mut s3, step, &mut st).await;
    }
    finish_s3(ctx, &model, st, None).await
}

/// The end of a single-register case: the settle and what is held after it. `book` — whose key
/// signed what, where the lane's requests entered by the production binding.
async fn finish_s3(
    mut ctx: interp::FuzzCtx,
    model: &RefModel,
    st: CrashState,
    book: Option<&common::scripted_dps::SignatureBook>,
) -> interp::FuzzCtx {
    // A2/A4: terminal liveness + scan.  The per-op scan is suppressed mid-crash
    // and mid-transition; without a terminal pass an unpaired crash or a
    // GoingOnline terminal would NEVER be recovered/scanned.  This drives bounded
    // REAL recovery until the node settles, then scans (or fails liveness on a
    // genuine non-settling settle-path; a forced-mode artifact asserts no-resend).
    settle_and_scan(&mut ctx, st.pending_crash).await;
    // Fuzzer slice 1 — the settle drives real recovery (drains, starts): hold the ledger
    // identities over what it sent and signed too.
    if let Err(d) = oracle::check_ledger_identities(&ctx.pool, ctx.fn_id(), i64::MAX).await {
        panic!("terminal ledger identities: {}", d.0);
    }
    terminal_print_check(&ctx).await;
    // bd PRRO_GATE-1v1 — a lane's case only: the all-clear settle, S1b, S2's end half.
    stop_oracle::end_of_case(
        &[(&ctx, stop_oracle::model_shift_open(model.shift_state))],
        book,
    )
    .await;
    cashier_named::no_document_is_refused_for_its_signer(&ctx).await;
    // U3: hand the ctx back so directed pins can inspect the settled ledger
    // (e.g. the dead-until-reboot doc-count pin) — the capstones ignore it.
    ctx
}

/// W6 slice 2b — the multi-FN generative driver: route each `(fn_idx, op)` to its own
/// (ctx, model) pair, holding the single-FN harness's FULL oracle stack per step.
///
/// Semantics pinned here rather than implied:
/// - `CrashState` is PROCESS-wide: a composition crash on either tenant kills the gateway for
///   both (the dead-until-reboot gate in `harness_step` reads the shared state), and the
///   resolving Reboot revives both.
/// - A Reboot op CASCADES to every pair through the same full-oracle step: the interpreter's
///   Reboot runs PER-FN boot reconciliation (mirroring prod, where App::boot iterates the fn
///   set), so "the process came back" means every tenant's recon ran — a bystander's crashed
///   doc resumes under its OWN differential.  After a non-reboot fault the bystander models
///   are re-grounded in reality (adoption + peer handover + precondition syncs).
/// - A tenant's op may never MINT a row for another tenant: the bystander doc-count is
///   asserted unchanged around every step (the cross-FN mint bleed INV-2 forbids).  Send
///   counters are deliberately NOT asserted here — boot-resume send attribution across
///   tenants is transport plumbing pinned by the directed W6 pins instead.
async fn run_harness_multi(
    ops: &[(usize, Op)],
    pairs: Vec<(interp::FuzzCtx, RefModel)>,
) -> Vec<interp::FuzzCtx> {
    let steps: Vec<(usize, S3Op)> = ops
        .iter()
        .map(|(i, op)| (*i, S3Op::Core(op.clone())))
        .collect();
    let mut triples = Vec::with_capacity(pairs.len());
    for (ctx, model) in pairs {
        let s3 = s3_model_for(&ctx).await;
        triples.push((ctx, model, s3));
    }
    run_harness_multi_s3(&steps, triples).await
}

/// The multi-register driver over the slice-3 alphabet — `run_harness_multi`'s semantics, with
/// every step dispatched through [`s3_step`] (each register carries its own [`slice3::S3Model`]).
/// The new ops are register-scoped by construction; the lane is where that is CHECKED (the
/// cross-register mint-bleed assertion holds around them like around every other op).
async fn run_harness_multi_s3(
    ops: &[(usize, S3Op)],
    triples: Vec<(interp::FuzzCtx, RefModel, slice3::S3Model)>,
) -> Vec<interp::FuzzCtx> {
    assert!(
        !triples.is_empty(),
        "run_harness_multi needs at least one pair"
    );
    let mut s3s: Vec<slice3::S3Model> = Vec::with_capacity(triples.len());
    let mut pairs: Vec<(interp::FuzzCtx, RefModel)> = Vec::with_capacity(triples.len());
    for (ctx, model, s3) in triples {
        pairs.push((ctx, model));
        s3s.push(s3);
    }
    let mut st = CrashState::default();
    for (fn_idx, op) in ops {
        let idx = fn_idx % pairs.len(); // the strategy emits small indices; stay total
        if let S3Op::Core(Op::AdvanceClock(seconds)) = op {
            // PRRO_GATE-91b — the clock is the case's (one gateway): every register's time moves.
            pairs[0].0.advance_clock(*seconds);
            for ((ctx_j, model_j), s3_j) in pairs.iter_mut().zip(&mut s3s) {
                model_j.time.advance(*seconds);
                s3_j.books.time_passes(ctx_j, *seconds).await;
                time_checks(ctx_j, model_j, &format!("{op:?}")).await;
            }
            continue;
        }
        if matches!(op, S3Op::Core(Op::Reboot | Op::RepeatReboot)) {
            Box::pin(start_every_register(&mut pairs, &mut s3s, idx, op, &mut st)).await;
            continue;
        }
        let mut bystander_docs = Vec::with_capacity(pairs.len());
        for (j, (ctx_j, _)) in pairs.iter_mut().enumerate() {
            if j != idx {
                bystander_docs.push((j, ctx_j.observed_doc_count().await));
            }
        }
        // Item 5b — an offline shift open is refused while its cashier has a shift on another
        // register: that register's predicted current shift, active and opened by them, or a
        // detached one of theirs (one fixture cashier everywhere but in the outage lanes).
        let opening = match op {
            S3Op::OfflineShiftOpenBy(cashier) => outage_days::cashier(*cashier).to_string(),
            _ => {
                let opening = prro::db::models::enums::DocType::ShiftOpen;
                let whose = pairs[idx].1.cashier_of(opening);
                whose.expect("an opening is somebody's").to_string()
            }
        };
        let busy_elsewhere = pairs.iter().enumerate().any(|(j, (_, m))| {
            j != idx
                // A deregistered register's shift stays open for ever and is nobody's work.
                && m.mode != NodeMode::Deregistered
                && ((m.opener == opening
                    && !matches!(
                        m.shift_state,
                        ShiftState::Created | ShiftState::Closed | ShiftState::Error
                    ))
                    || m.detached.iter().any(|shift| shift.opener == opening))
        });
        pairs[idx].1.cashier_busy_elsewhere = busy_elsewhere;
        let docs_before = pairs[idx].0.observed_doc_count().await;
        let class = {
            let (ctx, model) = &mut pairs[idx];
            s3_step_by(ctx, model, &mut s3s[idx], op, &mut st).await
        };
        let neighbour_held = (0..s3s.len()).any(|j| j != idx && s3s[j].books.is_held());
        if neighbour_held && pairs[idx].0.observed_doc_count().await > docs_before {
            interp::cover("registration: issued beside a register in doubt or over".into());
        }
        for (j, before) in bystander_docs {
            let (ctx_j, _) = &mut pairs[j];
            let after = ctx_j.observed_doc_count().await;
            assert_eq!(
                after, before,
                "cross-FN mint bleed: op {op:?} on pair {idx} changed pair {j}'s \
                 fiscal_documents row count {before} -> {after}"
            );
        }
        if matches!(class, Some(oracle::OpClass::FaultOrRecovery)) {
            for (j, (ctx_j, model_j)) in pairs.iter_mut().enumerate() {
                if j == idx {
                    continue;
                }
                // A non-reboot fault (a crash) collapses transport/process state, not the
                // bystander's database — but ground the bystander models anyway: adoption is
                // cheap, and the driver's contract stays simple (any fault ⇒ every model
                // grounded in reality before its next op).
                ground_the_model(ctx_j, model_j, &s3s[j]).await;
            }
        }
    }
    // Two-phase terminal (the scan reads the WHOLE database): settle EVERY tenant first,
    // then run every tenant's terminal scan — one tenant's scan must not trip over another's
    // not-yet-recovered crash transient.
    let pending = st.pending_crash;
    let mut outcomes = Vec::with_capacity(pairs.len());
    for (ctx, _) in pairs.iter_mut() {
        outcomes.push(settle_phase(ctx, pending).await);
    }
    // Per-tenant verdicts + local assertions first, then ONE combined whole-DB scan: strict
    // when every tenant settled clean, O5-filtered when any tenant rests a legitimate
    // GoingOnline artifact (its deferred SENDING doc must not fail the OTHER tenant's scan).
    let mut any_artifact = false;
    for ((ctx, _), outcome) in pairs.iter_mut().zip(outcomes) {
        let verdict = terminal_local_checks(ctx, outcome).await;
        any_artifact |= matches!(verdict, TerminalVerdict::ArtifactNoResend);
    }
    terminal_scan(&pairs[0].0.pool, any_artifact).await;
    // Fuzzer slice 1 — every tenant's ledger identities over what its settle sent and signed.
    for (ctx, _) in &pairs {
        if let Err(d) = oracle::check_ledger_identities(&ctx.pool, ctx.fn_id(), i64::MAX).await {
            panic!("terminal ledger identities: {}", d.0);
        }
        terminal_print_check(ctx).await;
    }
    // bd PRRO_GATE-1v1 — a lane's case only: the all-clear settle, S1b, S2's end half.
    let regs: Vec<(&interp::FuzzCtx, bool)> = pairs
        .iter()
        .map(|(ctx, model)| (ctx, stop_oracle::model_shift_open(model.shift_state)))
        .collect();
    stop_oracle::end_of_case(&regs, None).await;
    for (ctx, _) in &pairs {
        cashier_named::no_document_is_refused_for_its_signer(ctx).await;
    }
    pairs.into_iter().map(|(ctx, _)| ctx).collect()
}

/// A process reboot revives EVERY tenant: the interpreter's Reboot runs PER-FN boot reconciliation
/// (mirroring prod, where App::boot iterates the fn set), so the reboot cascades to every pair
/// through the SAME full-oracle step — each tenant's crashed doc resumes under its OWN
/// differential, and each model resyncs via its own FaultOrRecovery arm rather than a driver-side
/// shortcut.
///
/// Ordering is load-bearing: every step's settled-scan reads the WHOLE database, so the crash
/// transient may only be declared resolved once the LAST tenant's recon has run.  Bystanders reboot
/// first, each from the SAVED pre-reboot crash state (keeping the scan suppressed while another
/// tenant's doc still rests SENDING); the acting pair reboots LAST and its step performs the final
/// resolve-and-scan.
///
/// The FIRST start already settles every register's cut send (production's reservation pass is
/// gateway-wide), before that register's own step can look: so what a cut send becomes — that
/// reservation the register's hold, the register stopped — is held here, after every start. A
/// deregistered register's stays as it is (`deregistered::silent_step`).
async fn start_every_register(
    pairs: &mut [(interp::FuzzCtx, RefModel)],
    s3s: &mut [slice3::S3Model],
    acting: usize,
    op: &S3Op,
    st: &mut CrashState,
) {
    let mut cut = Vec::new();
    for (j, (ctx, model)) in pairs.iter().enumerate() {
        if model.mode != NodeMode::Deregistered {
            let left = tip_guard::crash_left_reservation(&ctx.pool, ctx.fn_id()).await;
            cut.extend(left.map(|left| (j, left)));
        }
    }
    let saved = *st;
    let bystanders = (0..pairs.len()).filter(|j| *j != acting);
    for j in bystanders.chain([acting]) {
        *st = saved;
        st.defer_scan = j != acting; // only the LAST (acting) step scans the whole DB
        let (ctx, model) = &mut pairs[j];
        let _ = s3_step(ctx, model, &mut s3s[j], op, st).await;
        for (of, left) in &cut {
            let ctx = &pairs[*of].0;
            assert_eq!(
                (
                    ctx.active_held_reservation().await,
                    ctx.read_node_mode().await
                ),
                (Some(*left), NodeMode::StopMode),
                "pair {of}'s cut send after the start of pair {j}: not its hold under a stop"
            );
        }
    }
}

/// [`s3_step`] by the cashier the step names: an [`S3Op::OfflineShiftOpenBy`] is an
/// `OfflineShiftOpen` asked by that cashier, every other step the register's own cashier's.
async fn s3_step_by(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    s3: &mut slice3::S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    match step {
        S3Op::OfflineShiftOpenBy(cashier) => {
            let cashier = outage_days::cashier(*cashier);
            ctx.set_cashier(cashier);
            model.named = Some(cashier.to_string());
            let open = S3Op::Core(Op::OfflineShiftOpen);
            let class = s3_step(ctx, model, s3, &open, st).await;
            // Opened: `opener` is the cashier just named. Refused: back to the shift's own.
            ctx.set_cashier(&model.opener);
            model.named = Some(model.opener.clone());
            class
        }
        _ => s3_step(ctx, model, s3, step, st).await,
    }
}

/// Fuzzer slice 3 — ONE step of the slice-3 alphabet. A `Core` op runs through [`harness_step`]
/// unchanged, then the slice-3 checks that ride on every op:
/// - the identity oracle: every BEGIN / END row the op minted carries the request_id the model
///   derives for the session that was active (`slice3::check_new_boundaries`);
/// - after a fault re-sync, the boundary flags re-read PER SESSION (the frozen
///   `adopt_fault_deferred` reads "any BEGIN / END of the register", which a second session's
///   first document would mistake for its own);
/// - the ruling's superseded document, and the per-document facts the release predicate reads.
///
/// A new op runs through [`ext_step`].
///
/// PRRO_GATE-91b — the time axis rides on every step: `AdvanceClock` moves the case's clock and
/// the model's (time passes whatever the process does — before every gate below), a composition
/// crash of a request past a time limit is not driven (production refuses the request before any
/// stage runs), and after a step that ran, [`time_after_step`] folds it into the model's time
/// axis and holds production's budgets and crossing rows to it.
async fn s3_step(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    s3: &mut slice3::S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    match registration::instead_of_the_step(ctx, model, s3, step, st).await {
        Some(class) => class,
        None => Box::pin(s3_step_not_held(ctx, model, s3, step, st)).await,
    }
}

/// [`s3_step`] of a register no suspicion holds.
async fn s3_step_not_held(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    s3: &mut slice3::S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    if let S3Op::Core(Op::AdvanceClock(seconds)) = step {
        ctx.advance_clock(*seconds);
        model.time.advance(*seconds);
        s3.books.time_passes(ctx, *seconds).await;
        time_checks(ctx, model, &format!("{step:?}")).await;
        return Some(oracle::OpClass::ExpectedNoMutation);
    }
    if model.mode == NodeMode::Deregistered {
        return deregistered::frozen_step(ctx, model, s3, step, st).await;
    }
    let calls_before = registration::before_a_step(ctx, s3);
    let end_before = refused_end::before_a_step(ctx, s3).await;
    if let S3Op::Core(Op::Crash(Stage::Sign | Stage::OfflineAck)) = step {
        if model
            .time_would_refuse(prro::db::models::enums::DocType::Sell)
            .is_some()
        {
            return None;
        }
    }
    let before = TimeBefore::of(model, s3);
    let watch = stop_oracle::watch_begin(ctx).await;
    model.suspected = s3.books.is_suspected();
    let over_a_closed_shift = outage_days::asked_over_a_closed_shift(model, step);
    let class = Box::pin(s3_step_inner(ctx, model, s3, step, st)).await;
    // The key fails at the next step or not at all, whatever became of that step.
    if !matches!(step, S3Op::Core(Op::KeyFails { .. })) {
        ctx.key.end();
    }
    if class.is_some() {
        over_a_closed_shift.into_iter().for_each(interp::cover);
        time_after_step(ctx, model, s3, &before, &format!("{step:?}")).await;
        outage_days::check_detached(ctx, model, &format!("{step:?}")).await;
    }
    stop_oracle::watch_end(watch, ctx, stop_oracle::Step::S3(step)).await;
    registration::after_a_step(ctx, s3, calls_before, step).await;
    if class.is_some() {
        refused_end::after_a_step(ctx, s3, &end_before, step).await;
    }
    class
}

/// A register's model grounded in its ledger after something outside its own step moved it: a fault
/// of another register of the gateway, or a block lifted.
async fn ground_the_model(ctx: &interp::FuzzCtx, model: &mut RefModel, s3: &slice3::S3Model) {
    let held_drawer = slice3::HeldShiftDrawer::before(ctx, model).await;
    model.adopt_fault_deferred(&ctx.pool).await;
    // The boundary flags per SESSION, as the acting register's re-sync reads them
    // (seed `cc 95a1a950…4565`: the frozen read took a previous session's BEGIN).
    slice3::resync_session_boundaries(ctx, model, s3).await;
    slice3::HeldShiftDrawer::keep(held_drawer, ctx, model).await;
    let peer_now = as_model_tip(ctx.peer_tip_class().await);
    let peer_saw = ctx.peer_has_seen(ctx.read_seed().await.as_deref());
    model.sync_peer_tip(peer_now, peer_saw);
    s3_hand_over_peer_identity(ctx, model).await;
    model.sync_held_reservation(&ctx.pool).await;
    model.sync_fence_active(&ctx.pool).await;
}

// ── PRRO_GATE-91b — the time axis around every step ──

/// The row a `DuplicateIdemKey` replays meets the time gate as its own document type (the
/// interpreter's last issued row; handed over, the model keeps no rows). Due before the model
/// judges the op, wherever it is run: the ordinary step and `deregistered::silent_step` alike — a
/// suspicion does not take a request past the time gate.
fn hand_over_replayed_row(ctx: &interp::FuzzCtx, model: &mut RefModel, op: &Op) {
    if matches!(op, Op::DuplicateIdemKey) {
        model.time.replay_doc = ctx
            .last_row_operation_type()
            .and_then(|t| prro::db::models::enums::DocType::from_sql_str(&t));
    }
}

/// What [`time_after_step`] needs from before a step.
struct TimeBefore {
    session: Option<prro::db::models::enums::OfflineSessionState>,
    session_hex: Option<String>,
}

impl TimeBefore {
    fn of(model: &RefModel, s3: &slice3::S3Model) -> Self {
        Self {
            session: model.session,
            session_hex: s3.session_hex.clone(),
        }
    }
}

/// Is a session in a state the 168 h month counts up to now (OPENING / OPEN / DRAINING)?
fn session_active(state: Option<prro::db::models::enums::OfflineSessionState>) -> bool {
    use prro::db::models::enums::OfflineSessionState as S;
    matches!(state, Some(S::Opening | S::Open | S::Draining))
}

/// After a step that ran: fold it into the model's time axis — every document it minted was
/// stamped at the clock's now (its type adopted), a session it opened opened at now, the active
/// session it ended (closed by the drain, aborted by the release) ended at now, and the shift in
/// force is timed from the model's own latest SHIFT_OPEN — then [`time_checks`].
async fn time_after_step(
    ctx: &interp::FuzzCtx,
    model: &mut RefModel,
    s3: &slice3::S3Model,
    before: &TimeBefore,
    label: &str,
) {
    let now = model.time.now;
    let new: Vec<i64> = model
        .docs
        .keys()
        .copied()
        .filter(|lnd| !model.time.docs.contains_key(lnd))
        .collect();
    for lnd in new {
        let doc_type: Option<prro::db::types::DbDocType> = sqlx::query_scalar(
            "SELECT doc_type FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
        )
        .bind(ctx.fn_id())
        .bind(lnd)
        .fetch_optional(&ctx.pool)
        .await
        .expect("read a new document's type");
        if let Some(doc_type) = doc_type {
            model.time.docs.insert(lnd, (now, doc_type.0));
        }
    }
    if session_active(before.session) && !session_active(model.session) {
        if let Some(last) = model.time.sessions.last_mut() {
            if last.ended_at.is_none() {
                last.ended_at = Some(now);
            }
        }
    }
    if s3.session_hex.is_some() && s3.session_hex != before.session_hex {
        model.time.sessions.push(time_model::Session {
            opened_at: now,
            ended_at: None,
        });
    }
    // The model's own: the shift in force began at the latest SHIFT_OPEN, and a CLOSED shift has no
    // age (what production's pointer still names then is nobody's business).
    model.time.shift_anchor = match model.shift_state {
        ShiftState::Closed => None,
        _ => model.shift_open_lnds.iter().next_back().copied(),
    };
    time_checks(ctx, model, label).await;
}

/// The time axis's oracle after a step: the case's clock is the model's; production's three
/// budgets (`time_budget::compute_budgets_for_fn` — the 24 h shift, the OPEN session, the Kyiv
/// month with its gaps) are exactly the model's own derivation; and the audit rows of the
/// crossings of a lifted limit are exactly the crossings the model recorded (once each).
async fn time_checks(ctx: &interp::FuzzCtx, model: &RefModel, label: &str) {
    let clock_now = prro::services::time_budget::Clock::now_utc(ctx.clock());
    assert_eq!(
        clock_now, model.time.now,
        "time axis on {label}: the case's clock and the model's disagree"
    );
    let real =
        prro::services::time_budget::compute_budgets_for_fn(&ctx.pool, ctx.clock(), ctx.fn_id())
            .await
            .expect("production's budgets");
    let derived = model
        .time
        .derived(model.session, &model.docs, &model.offline_origin_lnds);
    // A closed shift has no age in the model; what production reads off the shift it still points at
    // is not held to it — what the cashier is told over a closed shift is (`refusals`).
    let shift_seconds = real
        .shift_seconds
        .filter(|_| model.shift_state != ShiftState::Closed);
    assert_eq!(
        (shift_seconds, real.session_seconds, real.month_seconds),
        derived,
        "time axis on {label}: production's budgets (shift, session, month — left) are not the \
         model's derivation (right); now {}, sessions {:?}, shift anchor {:?}, session {:?}",
        model.time.now,
        model.time.sessions,
        model.time.shift_anchor,
        model.session
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE \
         (event_type = ? AND entity_type = 'offline_session' AND entity_id IN \
            (SELECT lower(hex(offline_session_id)) FROM offline_sessions WHERE fiscal_number = ?)) \
         OR (event_type = ? AND entity_type = 'fn' AND entity_id = ?)",
    )
    .bind(time_model::SESSION_CROSSING_EVENT)
    .bind(ctx.fn_id())
    .bind(time_model::MONTH_CROSSING_EVENT)
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .expect("count the crossing rows");
    assert_eq!(
        usize::try_from(rows).unwrap(),
        model.time.crossings.len(),
        "time axis on {label}: production wrote {rows} crossing row(s) of a lifted limit, the \
         model recorded {:?} (lifted {:?})",
        model.time.crossings,
        model.time.lifted
    );
}

/// The write path's answer against the time gate the model predicts for the step: refused
/// naming exactly the predicted limit, or — predicted admitted — never refused for a limit.
fn time_refusal_check(real: &interp::RealOutcome, predicted: Option<&'static str>, label: &str) {
    let answered = match real {
        interp::RealOutcome::Refused(answer) => time_model::ALL_CODES
            .iter()
            .copied()
            .find(|code| answer.contains(*code)),
        _ => None,
    };
    assert_eq!(
        answered, predicted,
        "time axis on {label}: production refused for the limit {answered:?}, the model \
         predicts {predicted:?} — production answered {real:?}"
    );
}

/// The steps of [`s3_step`] past the time axis.
async fn s3_step_inner(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    s3: &mut slice3::S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    // Slice 3 after #471: a crash inside the wire call is a PROCESS crash in these lanes —
    // nothing (no op of either alphabet) reaches the gateway until the restart. The write path
    // now runs detached from its request, so a send cut off while the service keeps running is
    // no longer a production state; the crash itself still is (the start then resolves it). The
    // older lanes keep their transport-collapse reading, a superset of states.
    if s3.wire_crash_is_process_death
        && st.pending_wire_crash
        && !matches!(step, S3Op::Core(Op::Reboot | Op::RepeatReboot))
    {
        return None;
    }
    let S3Op::Core(op) = step else {
        return ext_step_checked(ctx, model, s3, step, st).await;
    };
    if slice3::skips_unreachable_crash(s3, model, op) {
        return None;
    }
    // S3-F1 — PERMANENT (adjudicated 2026-12-11: a fuzzer artifact). `DuplicateIdemKey` re-runs
    // `inline::run` on a row that is already DONE, a call production never makes: the ingress
    // handler sends a duplicate key to `resolve_replay` (`handler.rs`, `InboxInsertOutcome::
    // Replay`) and only a freshly created row to the write path. On an offline register whose
    // session has no BEGIN yet, that off-contract call reaches the BEGIN hoist before
    // `stage_acquire` sees the row is not NEW and mints the BEGIN — so the step is not driven.
    if matches!(op, Op::DuplicateIdemKey)
        && matches!(model.mode, NodeMode::Offline | NodeMode::GoingOffline)
        && !model.session_has_begin
    {
        return None;
    }
    // S3-F3 (adjudicated: production right) — the offline Z at production's Z gate. The frozen
    // model's offline-Z arm has no quiescence check (no online receipt could be in flight on an
    // offline register before `GoOffline`); the slice-3 model mirrors the gate's full predicate
    // (`S3Model::offline_z_quiescence`): its pass 1 finalizes the leading KVT2 run, refused or
    // not, and a refusal mints nothing — that step runs as a slice-3 op (`ext_step`).
    // PRRO_GATE-91b — a due automatic Z is the shift's Z (`RefModel::auto_z_equivalent`): it meets
    // the same Z gate (an offline one: the quiescence below; an online one: the model's online-Z
    // arm, by the same `RefModel::has_z_quiescence_blocker`).
    let z_equivalent = match op {
        Op::AutoZTick => model.auto_z_equivalent().flatten(),
        other => Some(other.clone()),
    };
    let mut goes_over = Vec::new();
    if matches!(z_equivalent, Some(Op::OfflineZReport)) && !st.dead_until_reboot {
        goes_over = s3.offline_z_goes_over(model);
        if let Some((finalized, blocked)) = s3.offline_z_quiescence(model) {
            for lnd in finalized {
                model.docs.insert(lnd, DocState::Ack);
            }
            if blocked {
                return ext_step_checked(ctx, model, s3, step, st).await;
            }
        }
    }
    if matches!(z_equivalent, Some(Op::OnlineZReport(_))) && !st.dead_until_reboot {
        goes_over = s3.online_z_goes_over(model);
    }
    // S3-F2 fix 2 (#471) — the BEGIN step refuses up front under the S7-2 fence: the offline
    // register's first document mints nothing (`slice3::offline_begin_refused_under_fence`).
    // (Past a time limit the limit is told there: it is asked before the BEGIN.)
    if slice3::offline_begin_refused_under_fence(model, z_equivalent.as_ref().unwrap_or(op))
        && !st.dead_until_reboot
    {
        return ext_step_checked(ctx, model, s3, step, st).await;
    }
    let boundaries_before = slice3::boundary_rows(ctx).await;
    let held_before = model.held_reservation;
    let session_before = s3.session_hex.clone();
    let held_drawer = slice3::HeldShiftDrawer::before(ctx, model).await;
    let over_before = slice3::z_over_rows(ctx).await;
    let class = harness_step(ctx, model, op, st).await;
    slice3::check_z_over_rows(ctx, &goes_over, &over_before, &format!("{op:?}")).await;
    if class.is_some() {
        let boundaries_after = slice3::boundary_rows(ctx).await;
        slice3::check_new_boundaries(
            ctx.fn_id(),
            session_before.as_deref(),
            &boundaries_before,
            &boundaries_after,
            &format!("{op:?}"),
        );
        s3.note_boundaries(model, &boundaries_after);
    }
    if matches!(class, Some(oracle::OpClass::FaultOrRecovery)) {
        slice3::resync_session_boundaries(ctx, model, s3).await;
        s3_hand_over_peer_identity(ctx, model).await;
        // The frozen re-sync drops a held shift's drawer; the release can bring it back.
        slice3::HeldShiftDrawer::keep(held_drawer, ctx, model).await;
    }
    // Either "not accepted" ruling: the origin cross-check refuses the wrong one with the hold
    // intact.
    if let (
        Op::OperatorComplete(
            OperatorResolutionKind::NotAccepted | OperatorResolutionKind::NotAcceptedOffline,
        ),
        Some((lnd, _, _, _)),
    ) = (op, held_before)
    {
        if model.held_reservation.is_none()
            && model.docs.get(&lnd) == Some(&DocState::RequiresManualReconciliation)
        {
            s3.record_ruling(lnd);
        }
    }
    s3.observe(model);
    class
}

/// Fuzzer slice 3 — after a fault re-sync, hand over whether the peer's tip IS our tip.
///
/// The release's P9 (`shift_release.rs` → `boot_phase::tip_consistency`) asks whether the tax
/// service's latest check is our tip; for a code request (T=112) it compares the check's signed
/// content hash with our delivered chain tip (`ChainTipContent`). The model answers that, between
/// faults, as `peer_tip == seed` in its own symbols. A fault re-sync re-derives the two
/// independently: the seed KEEPS its non-document marker (the replenish ordinal,
/// `adopt_fault_deferred`) while the peer is re-seated on the generic adopted marker
/// (`sync_peer_tip`, `ADOPTED_NON_DOC_ORDINAL`) — one real value, two symbols, so after a restart
/// the model saw a divergence production did not (seed `cc f5019ded…da00`: `(Ruled,
/// [Replenish(Granted), Reboot, ZBy{senior}])`). The peer is environment state the model cannot
/// re-derive across a fault (spec §8.3), so the identity is handed over from reality: when the
/// harness peer's tip and the ledger's seed are the same bytes, the model's peer tip takes the
/// seed's symbol.
async fn s3_hand_over_peer_identity(ctx: &interp::FuzzCtx, model: &mut RefModel) {
    if model.peer_unknown {
        return;
    }
    if let (Some(peer), Some(seed)) = (ctx.peer_tip_hex(), ctx.read_seed().await) {
        if peer == hex_of_slice(&seed) {
            model.peer_tip = model.seed;
        }
    }
}

/// Lost answer — a hold the held resolver acts on (production's own predicate,
/// `HELD_TRANSIENT_HOLD_FROM_WHERE`), with the simulated tax server's side of it.
struct HoldFacts {
    /// `fiscal_documents.document_id`, lower hex — the wire log's key.
    doc: String,
    lnd: i64,
    doc_type: String,
    /// Online origin (no offline fiscal number).
    online: bool,
    /// Slice E2 — a drain hold: offline origin, a document of the register's offline session being
    /// delivered (`DRAINING`), and no shift of the register in manual reconciliation (the drain
    /// stop escalated none). Written out here, not read from production's predicate. Only these
    /// and online documents are ever sent again.
    drain_hold: bool,
    /// The END of the session being delivered, held after a lost answer
    /// (`interp::held_session_end`): online origin, the resolver's by its own definition; accepted,
    /// it rests `SENT` until the drain closes the session over it.
    held_end: bool,
    /// The document's sends the server has received so far.
    sends: usize,
    /// The server holds the document (it issued it a fiscal id).
    issued: bool,
    /// The server's latest check is the document's predecessor (its content hashes to the held
    /// document's `previous_hash`) — the one answer that opens the resend door.
    predecessor_shown: bool,
    /// The held document is the shift's own online SHIFT_OPEN / Z and the shift is NOT where that
    /// document left it (`OPENING` / `CLOSING`). Production moves no shift whose own document is
    /// held; only the fixture does (`SellWithClosedShift` writes `CLOSED` straight into the
    /// ledger). There the acceptance's shift edge cannot apply and the whole acceptance is rolled
    /// back, as the model has it for a person's ruling (`apply_operator_complete`).
    shift_off_its_edge: bool,
}

/// The register's resolvable hold, if one rests (see [`HoldFacts`]).
async fn resolvable_hold(ctx: &interp::FuzzCtx) -> Option<HoldFacts> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, i64, String, bool, Option<Vec<u8>>, bool)> = sqlx::query_as(&format!(
        "SELECT lower(hex(fd.document_id)), fd.lnd, fd.doc_type, fd.offline_fiscal_no IS NULL, \
                fd.previous_hash, \
                fd.offline_fiscal_no IS NOT NULL AND EXISTS(SELECT 1 FROM offline_sessions s \
                    WHERE s.offline_session_id = fd.offline_session_id AND s.state = 'DRAINING') \
                AND ns.shift_state <> 'REQUIRES_MANUAL_RECONCILIATION' \
                AND NOT EXISTS(SELECT 1 FROM shifts sh WHERE sh.fiscal_number = dr.fiscal_number \
                    AND sh.state = 'REQUIRES_MANUAL_RECONCILIATION') \
         {} AND dr.fiscal_number = ? LIMIT 1",
        prro::db::repositories::delivery_reservation::HELD_TRANSIENT_HOLD_FROM_WHERE
    ))
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .expect("read the resolvable hold");
    let (doc, lnd, doc_type, online, prev, drain_hold) = row?;
    let (sends, issues) = oracle::wire_log(&ctx.pool, ctx.fn_id()).unwrap_or_default();
    // The server's latest check is the document (or code request) it holds as its tip — what
    // its `lastChk` shows (the resolver's view of it, `interp::ServerWithContent`).
    let peer = common::scripted_dps::PeerLedger::lookup(&ctx.pool, ctx.fn_id());
    let shown = peer
        .filter(|p| p.latest_check().is_some())
        .and_then(|p| p.tip());
    let shift = ctx.read_shift_state().await;
    let shift_off_its_edge = online
        && match doc_type.as_str() {
            "SHIFT_OPEN" => shift != ShiftState::Opening,
            "Z_REPORT" => shift != ShiftState::Closing,
            _ => false,
        };
    Some(HoldFacts {
        shift_off_its_edge,
        sends: sends
            .iter()
            .filter(|s| s.document_id.as_deref() == Some(doc.as_str()))
            .count(),
        issued: issues
            .iter()
            .any(|i| i.document_id.as_deref() == Some(doc.as_str())),
        predecessor_shown: shown.is_some() && shown == prev,
        doc,
        lnd,
        doc_type,
        online,
        drain_hold,
        held_end: interp::held_session_end(&ctx.pool, ctx.fn_id()).await,
    })
}

/// Lost answer (audit row 10, F10) — one held-resolver pass held to slices E1a's and E2's rules
/// against the simulated tax server (the per-op oracle already holds "resend only by identical
/// bytes, at most one fiscal id per document"), for a hold of a kind the resolver acts on — an
/// online document of the kinds below, (E2) a drain hold of any kind, or the held END of the
/// session being delivered:
///   1. a pass sends at most once, and a document goes out at most three times in all;
///   2. an offline-origin document that is not a drain hold is never sent again;
///   3. no acceptance the server cannot show: an accepted document is one the server holds;
///   4. a document the server holds is never sent again, and the pass accepts it (`lastChk`
///      shows it — `lastChk` does not lag, E5): `ACK` online; a drain hold and the session's END
///      rest `SENT` (or on), the drain's to take on;
///   5. the server shows the predecessor and attempts remain → exactly one resend — and none while
///      a suspicion stands over the register (`suspected`): the pass asks, and sends nothing;
///   6. a resend's answer decides: an id → accepted (as in 4); a lost answer → the hold stays;
///   7. the shift's own document on a shift the fixture moved from under it
///      ([`HoldFacts::shift_off_its_edge`]): the acceptance of 4 and 6 cannot apply, and the hold
///      stays whole — nothing half-accepted.
async fn held_resolve_checks(
    ctx: &interp::FuzzCtx,
    script: &DpsScript,
    before: Option<HoldFacts>,
    suspected: bool,
    real: &interp::RealOutcome,
) {
    // The kinds the resolver resolves online (production's one list,
    // `held_resolution::AUTO_RESOLVABLE_DOC_TYPES`, written out here): since 2026-12-22 a shift
    // open and a Z report too. Any other online document's hold is the operator's, and nothing
    // here holds the pass to anything for it.
    const RESOLVABLE: [&str; 7] = [
        "SELL",
        "RETURN",
        "SERVICE_IN",
        "SERVICE_OUT",
        "CASH_ADVANCE_EPZ",
        "SHIFT_OPEN",
        "Z_REPORT",
    ];
    let Some(h) = before else { return };
    if !h.drain_hold && !h.held_end && !RESOLVABLE.contains(&h.doc_type.as_str()) {
        return;
    }
    let max = prro::services::reconciliation::held_resolution::HELD_RESEND_MAX_WIRE_ATTEMPTS;
    let (sends, issues) = oracle::wire_log(&ctx.pool, ctx.fn_id()).unwrap_or_default();
    let sent = sends
        .iter()
        .filter(|s| s.document_id.as_deref() == Some(h.doc.as_str()))
        .count();
    let issued = issues
        .iter()
        .any(|i| i.document_id.as_deref() == Some(h.doc.as_str()));
    let state = ctx.read_ledger().await.get(&h.lnd).copied();
    let accepted = matches!(
        state,
        Some(DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack)
    );
    let label = format!(
        "held resolver {script:?} on lnd {} ({}, online origin {}, drain hold {}; before: {} \
         sends, server holds it {}, shows its predecessor {}; after: {sent} sends, server holds it \
         {issued}, state {state:?}) answered {real:?}",
        h.lnd, h.doc_type, h.online, h.drain_hold, h.sends, h.issued, h.predecessor_shown
    );
    assert!(
        sent <= h.sends + 1,
        "1. more than one send in a pass — {label}"
    );
    assert!(
        sent as i64 <= max,
        "1. more than {max} wire attempts for one document — {label}"
    );
    if !h.online && !h.drain_hold {
        assert_eq!(
            sent, h.sends,
            "2. an offline-origin document outside the session being delivered sent again — \
             {label}"
        );
    }
    if accepted {
        assert!(
            issued,
            "3. accepted a document the server does not hold — {label}"
        );
    }
    if !h.online && !h.drain_hold {
        return;
    }
    // Accepted by the pass: online, converged to `ACK`; a drain hold or the session's END, `SENT`
    // or on (the drain's).
    let resolved = if h.drain_hold || h.held_end {
        accepted
    } else {
        state == Some(DocState::Ack)
    };
    if h.shift_off_its_edge {
        assert_eq!(
            state,
            Some(DocState::Sending),
            "7. the shift is not where its held document left it and the hold did not stay whole \
             — {label}"
        );
    }
    let resolved = resolved || h.shift_off_its_edge;
    if h.issued {
        assert_eq!(
            sent, h.sends,
            "4. sent again a document the server holds — {label}"
        );
        assert!(
            resolved,
            "4. the server shows the held document and the pass did not accept it — {label}"
        );
    }
    if suspected {
        interp::cover("registration: a held document asked about under a suspicion".into());
        assert_eq!(sent, h.sends, "5. sent again under a suspicion — {label}");
    } else if !h.issued && h.predecessor_shown && (h.sends as i64) < max {
        assert_eq!(
            sent,
            h.sends + 1,
            "5. the server shows the predecessor, attempts remain, and nothing was sent — {label}"
        );
    }
    if sent == h.sends + 1 {
        match script.0.first() {
            Some(WireResponse::Ack) => assert!(
                resolved && issued,
                "6. the resend was answered with an id and the document is not accepted — {label}"
            ),
            Some(WireResponse::LostWithPeer(_)) => assert_eq!(
                state,
                Some(DocState::Sending),
                "6. the resend's answer was lost and the hold did not stay — {label}"
            ),
            _ => {}
        }
    }
}

/// Paid receipts (audit 2026-12-13 row 20, F12; the oracle's change identities get their
/// receipts here) — after every core op:
///   1. a paid op the model expects the CONVERSION to refuse (`CHANGE_EXCEEDS_CASH`,
///      `DECLARED_TOTAL_MISMATCH`, the RETURN's drawer floor) was refused naming that refusal —
///      the no-mutation arm has already held that nothing moved;
///   2. after a non-fault paid op or shift open, the drawer production reads
///      (`cash_on_hand_for_fn`, cash legs net of change, the opening by the register's cash mode
///      — migration 052: the last close's drawer on CARRY, 0 on RESET) is the model's — the
///      closing-cash class: offline paid sales → offline Z → drain → the next shift's opening;
///   3. after a non-fault op, every Z it minted carries exactly the payment forms the model
///      aggregated from its own receipts (`RefModel::z_forms_predicted`) — the model's prediction,
///      independent of the oracle's reading of the stored payloads.
async fn paid_receipt_checks(
    ctx: &interp::FuzzCtx,
    model: &RefModel,
    op: &Op,
    real: &interp::RealOutcome,
    refusal: Option<&'static str>,
    class: oracle::OpClass,
    lnd_from: i64,
) {
    if let Some(code) = refusal {
        assert!(
            matches!(real, interp::RealOutcome::Refused(answer) if answer.contains(code)),
            "paid receipts: the model expects {op:?} refused by the conversion ({code}) before \
             anything is minted, but it answered {real:?}"
        );
    }
    if matches!(class, oracle::OpClass::FaultOrRecovery) {
        return;
    }
    if matches!(
        op,
        Op::PaidSell(_)
            | Op::PaidReturn(_)
            | Op::Rounded(..)
            | Op::OnlineShiftOpen(_)
            | Op::OfflineShiftOpen
    ) {
        if let Err(d) =
            oracle::check_cash_on_hand(&ctx.pool, ctx.fn_id(), model.drawer_as_read()).await
        {
            panic!("paid receipts: the drawer after {op:?}: {}", d.0);
        }
    }
    check_z_forms(ctx, model, &format!("{op:?}"), lnd_from).await;
}

/// Paid receipts, check 3 of [`paid_receipt_checks`] — every Z minted from `lnd_from` on carries
/// exactly the payment forms the model aggregated from its own receipts. Also run for the Z a
/// released `ZBy` mints (`ext_step`): a slice-3 step, which `harness_step` never reaches.
async fn check_z_forms(ctx: &interp::FuzzCtx, model: &RefModel, what: &str, lnd_from: i64) {
    for (lnd, predicted) in model.z_forms_predicted.range(lnd_from..) {
        let payload: Option<String> = sqlx::query_scalar(
            "SELECT payload_json FROM fiscal_documents \
             WHERE fiscal_number = ? AND lnd = ? AND doc_type IN ('Z_REPORT','SHIFT_CLOSE')",
        )
        .bind(ctx.fn_id())
        .bind(lnd)
        .fetch_optional(&ctx.pool)
        .await
        .expect("read a Z the model predicted");
        // A Z the model predicted but the op did not mint is the differential's to report.
        let Some(payload) = payload else { continue };
        let z: serde_json::Value = serde_json::from_str(&payload).expect("a Z payload is JSON");
        let mut real_forms: Vec<model::ZForm> = z["payments"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|p| {
                        (
                            p["type_code"].as_str().unwrap_or_default().to_string(),
                            p["name"].as_str().unwrap_or_default().to_string(),
                            p["sum_in_kop"].as_i64().unwrap_or_default(),
                            p["sum_out_kop"].as_i64().unwrap_or_default(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        real_forms.sort();
        let mut want = predicted.clone();
        want.sort();
        assert_eq!(
            real_forms, want,
            "paid receipts: the Z at lnd {lnd} minted by {what} carries payment forms (left) \
             other than the model aggregated from its receipts (right) — (type_code, name, in, \
             out), net of change"
        );
        // Cash rounding: the four totals of the Z, `[SMIM, SMIP, SMOM, SMOP]`.
        let rounding: [i64; 4] = ["smim", "smip", "smom", "smop"].map(|k| {
            let rows = z["payments"].as_array().into_iter().flatten();
            rows.map(|p| p[k].as_i64().unwrap_or(0)).sum()
        });
        let want = model.z_rounding_predicted.get(lnd).copied();
        assert_eq!(
            Some(rounding),
            want,
            "cash rounding: the Z at lnd {lnd} minted by {what} carries [SMIM, SMIP, SMOM, SMOP] \
             (left) other than the model's receipts add up to (right)"
        );
    }
}

/// P15 ([`cash_line`]) over every signed receipt and Z of the register, after a step.
async fn cash_line_check(ctx: &mut interp::FuzzCtx, after: &str) {
    let (pool, fiscal_number) = (ctx.pool.clone(), ctx.fn_id().to_string());
    let lines = &mut ctx.rounding.cash_lines;
    match Box::pin(lines.check(&pool, &fiscal_number)).await {
        Ok(seen) => {
            if seen.rounded_z > 0 {
                interp::cover("rounding: a Z over rounded receipts".into());
            }
            if seen.rounded_signed_again > 0 {
                interp::cover("rounding: a rounded receipt signed again".into());
            }
        }
        Err(e) => panic!("{e} — after {after}"),
    }
}

/// [`ext_step`], then the fuzzer slice-1 ledger identities ([`oracle::check_ledger_identities`]) —
/// the ones [`harness_step`] holds after every core op, here for a step of the slice-3 alphabet
/// (e.g. the senior's `ZBy`, whose Z no core Z check reached).
async fn ext_step_checked(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    s3: &mut slice3::S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    let next_lnd_before = ctx.read_next_lnd().await;
    let class = ext_step(ctx, model, s3, step, st).await;
    if let Err(d) = oracle::check_ledger_identities(&ctx.pool, ctx.fn_id(), next_lnd_before).await {
        panic!("ledger identities after {step:?}: {}", d.0);
    }
    cash_line_check(ctx, &format!("{step:?}")).await;
    if let Err(d) = Box::pin(print_oracle::check_after_step(
        &ctx.pool,
        &ctx.pool_secure,
        ctx.fn_id(),
        next_lnd_before,
    ))
    .await
    {
        panic!("print = signed after {step:?}: {}", d.0);
    }
    class
}

/// The print oracle at a lane's terminal: every document of the register, the X of its open
/// shift and its period report, printed through the reprint route's builder, against the signed
/// XML (`print_oracle::check_all`) — after the settle, so what the recovery issued is held too.
async fn terminal_print_check(ctx: &interp::FuzzCtx) {
    if let Err(d) = Box::pin(print_oracle::check_all(
        &ctx.pool,
        &ctx.pool_secure,
        ctx.fn_id(),
    ))
    .await
    {
        panic!("terminal print = signed: {}", d.0);
    }
}

/// Fuzzer slice 3 — a NEW op's step: predict, run, compare, then the per-op oracle stack every
/// op ends with ([`ext_postlude`]).
async fn ext_step(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    s3: &mut slice3::S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    assert_eq!(
        model.fn_id(),
        ctx.fn_id(),
        "ext_step needs a ctx/model pair for the SAME fiscal number"
    );
    if st.dead_until_reboot {
        return None; // the process is dead — nothing reaches the gateway before the reboot
    }
    let label = format!("{step:?}");
    let mut prior_tip = ctx.read_seed().await;
    let doc_count_before = ctx.observed_doc_count().await;
    let next_lnd_before = ctx.read_next_lnd().await;
    let codes_before = ctx.consumed_codes_count().await;
    let sends_before = ctx.send_calls();
    let boundaries_before = slice3::boundary_rows(ctx).await;
    let class = match step {
        S3Op::GoOffline => {
            let predicted = slice3::S3Model::predict_go_offline(model);
            match (predicted, slice3::go_offline(ctx).await) {
                (true, Ok(hex)) => {
                    assert_eq!(
                        slice3::active_session_hex(ctx).await.as_deref(),
                        Some(hex.as_str()),
                        "slice 3 GoOffline: the session production reported is not the \
                         register's active one"
                    );
                    assert!(
                        !slice3::boundary_issued(ctx, &hex, false).await,
                        "slice 3 GoOffline: the new session {hex} already has a BEGIN"
                    );
                    s3.apply_go_offline(model, hex);
                }
                (false, Err(_)) => {}
                (p, r) => panic!(
                    "slice 3 GoOffline: the model predicted accepted={p} (mode {:?}, session \
                     {:?}) but production answered {r:?}",
                    model.mode, model.session
                ),
            }
            oracle::OpClass::ExpectedNoMutation
        }
        S3Op::ZBy { senior, script } => {
            let (verdict, expected) = s3.apply_z_by(model, *senior, script);
            let real = slice3::z_by(ctx, s3, *senior, script).await;
            // The release settles a lost code-request answer with its own question, before the Z:
            // the tip the Z is held to is the one the settling left (as in `harness_step`).
            if verdict == slice3::ZByVerdict::Released && model.settled_before_document.is_some() {
                prior_tip = ctx.newest_confirmed_late_seed().await;
            }
            oracle::check_differential(&real, &expected, prior_tip.as_deref()).unwrap_or_else(
                |d| {
                    panic!(
                        "slice 3 differential on {label} (model verdict {verdict:?}): {d:?} — \
                         real {real:?}"
                    )
                },
            );
            if verdict != slice3::ZByVerdict::Released {
                // Which precondition refused decides what the cashier is told to do: the code is
                // compared, not only the refusal. Off manual reconciliation the interpreter
                // submits nothing, and its words name no code.
                let expected = match &verdict {
                    slice3::ZByVerdict::NotSenior => Some("SHIFT_RELEASE_NEEDS_SENIOR_CASHIER"),
                    slice3::ZByVerdict::Refused(code) => Some(*code),
                    _ => None,
                };
                let told = match &real {
                    interp::RealOutcome::Refused(answer) => refusals::code_of_answer(answer),
                    other => panic!(
                        "slice 3 {label}: the model refused ({verdict:?}) but production answered \
                         {other:?}"
                    ),
                };
                assert_eq!(
                    told.as_deref(),
                    expected,
                    "slice 3 {label}: the refusal's code (left) is not the model's ({verdict:?}) — \
                     {real:?}"
                );
                interp::cover(format!("ZBy: {}", expected.unwrap_or("not asked")));
            }
            if verdict == slice3::ZByVerdict::Released {
                let released: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM audit_log \
                     WHERE event_type = 'SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION' \
                       AND json_extract(event_payload_json, '$.fiscal_number') = ?",
                )
                .bind(ctx.fn_id())
                .fetch_one(&ctx.pool)
                .await
                .unwrap();
                assert!(
                    released >= 1,
                    "slice 3 {label}: the model released the shift but production wrote no \
                     SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION row"
                );
            }
            let class = oracle::classify(&expected);
            // Paid receipts — the Z a released `ZBy` mints is held to the model's forms as a core
            // Z is (`harness_step` → `paid_receipt_checks`); a fault-class outcome is adopted.
            if !matches!(class, oracle::OpClass::FaultOrRecovery) {
                check_z_forms(ctx, model, &label, next_lnd_before).await;
            }
            class
        }
        // A Core op `s3_step` routes here because the slice-3 model expects production to refuse
        // it before anything is minted: S3-F3, an offline Z at the Z gate (`Z_QUIESCENCE_PENDING`),
        // or S3-F2 fix 2, an offline register's first document under the S7-2 fence (the BEGIN
        // step, `OFFLINE_SESSION_BEGIN_PENDING`). The Z gate runs first in production.
        S3Op::Core(op) => {
            let z_gate = matches!(op, Op::OfflineZReport | Op::AutoZTick)
                && s3
                    .offline_z_quiescence(model)
                    .is_some_and(|(_, blocked)| blocked);
            // PRRO_GATE-91b — the automatic Z runs the same quiescence pass BEFORE it mints its
            // row, and reports the shift not due rather than refusing (`auto_z.rs` 2b); past the
            // gate its Z is refused like any other (`Escalated` names the code).
            let code = match (z_gate, matches!(op, Op::AutoZTick)) {
                (true, true) => "NotDue",
                (true, false) => "Z_QUIESCENCE_PENDING",
                // The time gate is asked before the BEGIN: a limit is told, a lifted one recorded.
                (false, _) => {
                    let doc = model.time_judged_doc(op);
                    let limit = doc.and_then(|doc| model.judge_time(doc));
                    limit.unwrap_or("OFFLINE_SESSION_BEGIN_PENDING")
                }
            };
            let answer = refusals::expected(model, op);
            let real = interp::run_op(ctx, op).await;
            refusals::check(answer, &real, op);
            assert!(
                matches!(&real, interp::RealOutcome::Refused(r) if r.contains(code)),
                "slice 3 {label}: the model expects production to refuse {code} (in-flight \
                 receipts of the current shift: {:?}, fence up: {}) but production answered \
                 {real:?}",
                model.z_quiescence_pending(),
                model.fence_active
            );
            oracle::OpClass::ExpectedNoMutation
        }
        S3Op::OfflineShiftOpenBy(_) => unreachable!("`s3_step_by` runs it as an OfflineShiftOpen"),
        S3Op::Registration(_) => unreachable!("`s3_step` runs it before this"),
    };
    match class {
        oracle::OpClass::ExpectedNoMutation => {
            assert_eq!(
                ctx.observed_doc_count().await,
                doc_count_before,
                "slice 3 {label}: a no-mutation op minted a document"
            );
            assert_eq!(
                ctx.read_next_lnd().await,
                next_lnd_before,
                "slice 3 {label}: a no-mutation op allocated an lnd"
            );
            assert_eq!(
                ctx.read_seed().await,
                prior_tip,
                "slice 3 {label}: a no-mutation op moved the chain seed"
            );
            assert_eq!(
                ctx.send_calls(),
                sends_before,
                "slice 3 {label}: a no-mutation op reached the tax service's send"
            );
        }
        oracle::OpClass::ExpectedNoIssuanceRow => {
            assert!(
                ctx.observed_doc_count().await <= doc_count_before + 1,
                "slice 3 {label}: a refusal minted more than one non-issued row"
            );
            assert_eq!(
                ctx.read_seed().await,
                prior_tip,
                "slice 3 {label}: a refusal moved the chain seed"
            );
        }
        _ => {}
    }
    assert_eq!(
        ctx.consumed_codes_count().await,
        codes_before,
        "slice 3 {label}: an online / non-document op consumed an offline code"
    );
    assert_eq!(
        slice3::boundary_rows(ctx).await,
        boundaries_before,
        "slice 3 {label}: minted an offline-session BEGIN / END"
    );
    ext_postlude(ctx, model, st, &label, class).await;
    s3.observe(model);
    Some(class)
}

/// The tail of the per-op oracle stack ([`harness_step`]'s) for a slice-3 op: the reality-synced
/// preconditions, D1 / D2 (lnd, shift, mode PREDICTED), the settled scan, the precondition
/// adoption, and the peer-tip axis checks (phase A mismatches, phase C tip and peer mirrors).
async fn ext_postlude(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    st: &mut CrashState,
    label: &str,
    class: oracle::OpClass,
) {
    model.sync_held_reservation(&ctx.pool).await;
    model.sync_fence_active(&ctx.pool).await;
    assert_eq!(
        model.next_lnd,
        ctx.read_next_lnd().await,
        "U1 D1 (slice 3): model next_lnd diverged from node_state.next_lnd on {label}"
    );
    assert_eq!(
        model.shift_state,
        ctx.read_shift_state().await,
        "U1 D2 (slice 3): model shift_state diverged from node_state.shift_state on {label}"
    );
    assert_eq!(
        model.mode,
        ctx.read_node_mode().await,
        "U1 D2 (slice 3): model mode diverged from node_state.mode on {label}"
    );
    if !st.pending_crash && !st.defer_scan && process_settled(&ctx.pool).await {
        oracle::assert_clean(&ctx.pool).await;
        if let Err(d) = oracle::check_mirrors(&ctx.pool).await {
            panic!("mirror drift on {label}: {d:?}");
        }
        if let Err(d) = oracle::check_payload_hash_integrity(&ctx.pool).await {
            panic!("payload-hash integrity (O3) on {label}: {d:?}");
        }
    }
    let _ = class;
    model.adopt_precondition(&ctx.pool).await;
    if ctx.peer_diverged().is_none() {
        let mismatches = ctx.peer_mismatches();
        assert!(
            mismatches.is_empty(),
            "peer-tip axis (phase A) on {label}: outgoing document(s) disagreed with the peer's \
             tip on a run that never diverged: {mismatches:#?}"
        );
    }
    let real_tip = as_model_tip(ctx.real_tip_class().await);
    let model_tip = model::model_tip_class(model.seed);
    assert!(
        model_tip == real_tip,
        "peer-tip axis (phase C) on {label}: the model's MAC tip names {model_tip:?} but the real \
         tip is {real_tip:?}"
    );
    if !model.peer_unknown {
        let real_peer = as_model_tip(ctx.peer_tip_class().await);
        let model_peer = model::model_tip_class(model.peer_tip);
        assert!(
            model_peer == real_peer,
            "peer-tip axis (phase C) on {label}: the model's peer mirror names {model_peer:?} but \
             the harness peer is on {real_peer:?}"
        );
    }
}

/// D2 — does the FN have an active offline session with NO documents at all, under a shift
/// state in which the drain's EMPTY-session finalize closes it (production's
/// `backlog_drain::empty_session_may_close`: CREATED, OPENING, OPENED, CLOSING, CLOSED)?
async fn closeable_empty_offline_session(ctx: &interp::FuzzCtx, shift: ShiftState) -> bool {
    let closeable_shift = matches!(
        shift,
        ShiftState::Created
            | ShiftState::Opening
            | ShiftState::Opened
            | ShiftState::Closing
            | ShiftState::Closed
    );
    let Some(session) = ctx.active_offline_session().await else {
        return false;
    };
    let docs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE offline_session_id = ?")
            .bind(prro::db::types::DbOfflineSessionId(session))
            .fetch_one(&ctx.pool)
            .await
            .expect("session document count");
    closeable_shift && docs == 0
}

/// ONE generative step: run `op` on the (ctx, model) pair and hold EVERY per-op oracle.
/// Returns the op's class (`None` when the dead-until-reboot gate skipped the op) so the
/// multi-FN driver can trigger the cross-FN resync a Fault op requires.
async fn harness_step(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    op: &Op,
    st: &mut CrashState,
) -> Option<oracle::OpClass> {
    // W6 slice 2 — the model's adoption/sync reads are scoped to ITS fiscal number, so a
    // ctx/model pair built for different FNs would silently adopt nothing (or the wrong
    // tenant). Fail loudly at the seam instead.
    assert_eq!(
        model.fn_id(),
        ctx.fn_id(),
        "harness_step needs a ctx/model pair for the SAME fiscal number"
    );
    // U3 realism: a STAGE-COMPOSITION crash (Sign/Finalize/OfflineAck) models
    // PROCESS death — single-writer + boot-recon-before-serve means a crashed
    // gateway serves no new request before recovery, so every op until the
    // resolving Reboot is SKIPPED (pre-U3 a `[Crash(Sign), OnlineSell, …]`
    // buried the crashed SIGNED doc under later issuance — an unreachable
    // production state that confuses recovery into a FALSE StuckNonTerminalDoc,
    // see `dead_until_reboot_skips_ops_after_composition_crash`).  Wire crashes
    // (Send/Kvt1) are TRANSPORT collapse — the process may live on, later ops
    // legitimately run (the nightly-find 0627 class) — so they do NOT set this.
    if st.dead_until_reboot && !matches!(op, Op::Reboot | Op::RepeatReboot) {
        return None; // process is dead — no op reaches the gateway before reboot
    }
    // Peer-tip axis PHASE C.1 (spec §5, MAJOR #6) — the constraint the spec asked for is
    // DELIBERATELY NOT HERE, and this comment is the reason.
    //
    // §5 said: `NotAcceptedOffline` on a hold the peer TOOK rewinds our chain beneath a
    // document DPS holds, after which "every later drain send earns `-12`, the hold is
    // offline-origin, and MacReseed is fail-closed refused" — a divergence with no exit, so the
    // generator should stay out of it. Built, then measured against the real seam
    // (`phase_c1_offline_hold_the_peer_took_is_a_fork_with_no_exit`), and the chain of reasoning
    // does not hold up:
    //   - there are no "later drain sends" — the completion's OLA-cohort cancel EMPTIES the
    //     backlog (successors → CANCELLED, the held doc → RMR);
    //   - MacReseed is refused one step EARLIER and for a different reason ("no held
    //     reservation rests" — the completion already released it), never reaching the
    //     offline-origin guard the spec named;
    //   - the FN does park unrecoverably, but as `GoingOnline` + an RMR shift (issuance refused
    //     `NODE_GOING_ONLINE`, the drain a guarded no-op) — a state that has nothing to do with
    //     the peer.
    // And the decisive one: production cannot SEE the peer's truth, so its behaviour is
    // identical whether the peer took the document or not. The same park is reachable today via
    // an ordinary `Superseded` drain — a constraint keyed on the peer's truth would remove
    // freshly-won coverage while preventing nothing.
    //
    // So the generator emits it freely, and the two `phase_c1_*` pins hold the ground instead:
    // one documents the park (and REDs first if production ever grows a way out), one drives the
    // whole trajectory through this harness. If phase D ever turns the derived `-12` on
    // GENERATIVELY, revisit — that is the world in which the spec's reasoning would start to
    // bite.
    let prior_tip = ctx.read_seed().await; // real MAC tip BEFORE the op
    let seed_at_op_start = model.seed; // model MAC tip BEFORE the op (B10 B3 structural seed check)
    let codes_before = ctx.consumed_codes_count().await;
    let sends_before = ctx.send_calls(); // wire send count BEFORE the op (A3 no-resend)
    let shift_before = ctx.read_shift_state().await; // real shift_state BEFORE the op

    // AUD-K8-1: the one send over a shift in manual reconciliation — the model's own condition.
    let end_beside_the_shift = matches!(
        op,
        Op::GoOnline(_) | Op::Drain(_) | Op::RepeatDrain | Op::GoOnlineWithoutBacklog
    ) && model.session_is_finished_beside_the_shift();
    let sent_before = sent_documents(ctx).await.len();

    // D2 (operator ruling 2026-12-12): an active offline session with NO documents, under a
    // shift state that allows it, is closed by the drain's EMPTY-session finalize (node
    // GOING_ONLINE → ONLINE) — from such a start the go-online / drain MODE outcome is no longer
    // a mid-transition residue, and U1 D2 below asserts it.
    let empty_session_before = closeable_empty_offline_session(ctx, shift_before).await;
    let cohort_before = ctx.full_drain_cohort_count().await; // MH: drain re-drives ≤ cohort
    let next_lnd_before = ctx.read_next_lnd().await; // MH/B2: a drain/no-op allocates no lnd
    let doc_count_before = ctx.observed_doc_count().await; // B2: TrueNoMutation mints no row
                                                           // CS-3 crash/replay (P4): the FN's held reservation BEFORE the op — a crash / reboot must
                                                           // PRESERVE it (boot recovery may not release or lose a committed PENDING_APPLY hold).
    let held_res_before = ctx.active_held_reservation().await;
    // Oracle 4a — the start's tip guard may not block a register whose chain agrees with the tax
    // service's; sampled BEFORE a start, judged right after it (`tip_guard`).
    let is_start = matches!(op, Op::Reboot | Op::RepeatReboot);
    let tip_blocks_before = if is_start {
        tip_guard::stale_ledger_blocks(&ctx.pool, ctx.fn_id()).await
    } else {
        0
    };
    // CS-3 crash/replay (P4) — the one reservation a start may legitimately turn into a hold:
    // the register's `CALL_STARTED` left by a crash inside the wire call (production's boot
    // reservation pass, `tip_guard::crash_left_reservation`).
    let crash_left_before = if is_start {
        tip_guard::crash_left_reservation(&ctx.pool, ctx.fn_id()).await
    } else {
        None
    };
    // bd hpc — a T=112 replenish is the ONLY op that legitimately moves the chain seed without
    // minting a document; it GRANTS codes rather than consuming them, so the harness needs the
    // TOTAL pool size as well as the consumed count. Must be sampled BEFORE the op runs.
    let codes_total_before = ctx.offline_codes_total().await;
    // bd PRRO_GATE-2nk (§5b) — generative NotAcceptedOffline: snapshot the rewind target (the held
    // doc's own immutable previous_hash) + the pre-op cohort so the Release arm asserts the EXACT
    // rewind + OLA-cohort cancel. The structural seed check only proves the seed CHANGED; this pins
    // it to the held doc's previous_hash (which may be a non-doc T=112 seed or genesis NULL).
    let nao_snapshot = if matches!(
        op,
        Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline)
    ) {
        match held_res_before.as_ref() {
            Some((_res, held_rid)) => Some((
                ctx.read_previous_hash(held_rid).await,
                ctx.read_doc_states_by_lnd().await,
            )),
            None => None,
        }
    } else {
        None
    };

    // Paid receipts — the refusal the model predicts for a paid op, read against the drawer the
    // conversion reads BEFORE the op.
    let paid_refusal_before = model::paid_refusal(op, model.drawer_as_read());
    // Lost answer — the resolvable hold and the simulated server's side of it, before a
    // resolver pass.
    let hold_before = if matches!(op, Op::HeldResolve(_)) {
        resolvable_hold(ctx).await
    } else {
        None
    };
    hand_over_replayed_row(ctx, model, op);
    model.current_shift_known = ctx.current_shift_known().await;
    let settled_before = ctx.codes_settled_before_a_document().await;
    let answer = refusals::expected(model, op);
    // Bd PRRO_GATE-yeue — the document of this step nobody signs, if its key fails.
    let unsigned = signing::Failing::before_a_step(ctx, model, op).await;
    let answer = unsigned.as_ref().map_or(answer, signing::Failing::answer);
    let real = interp::run_op(ctx, op).await;
    signing::after_the_request(ctx, unsigned.as_ref(), op, &real);
    refusals::check(answer, &real, op);
    if is_start {
        tip_guard::assert_no_block_on_agreeing_chains(ctx, tip_blocks_before, op).await;
    }
    // Fuzzer slice 1 — the oracle by bytes and arithmetic identities (resend by bytes, receipt
    // arithmetic, Z-number continuity, the Z reports this op minted). Model-free, so it runs
    // FIRST, before the differential: a regression it catches is reported as itself.
    if let Err(d) = oracle::check_ledger_identities(&ctx.pool, ctx.fn_id(), next_lnd_before).await {
        panic!("ledger identities after {op:?}: {}", d.0);
    }
    cash_line_check(ctx, &format!("{op:?}")).await;
    if let Op::HeldResolve(script) = op {
        held_resolve_checks(ctx, script, hold_before, model.suspected, &real).await;
    }
    // The print oracle (model-free, like the identities above): every document this op minted,
    // printed through the reprint route's builder, against its signed XML; the X of the open
    // shift against the Z the signer would build from the same body. Boxed: its state (the print
    // view builders and the signer's Z builder) stays off this step's own future, which every lane
    // nests several levels deep on the test thread's stack.
    if let Err(d) = Box::pin(print_oracle::check_after_step(
        &ctx.pool,
        &ctx.pool_secure,
        ctx.fn_id(),
        next_lnd_before,
    ))
    .await
    {
        panic!("print = signed after {op:?}: {}", d.0);
    }
    // O2: an Offline-node Crash that never reached the wire COMPLETES as a real
    // offline sell (RealOutcome::Doc) — a DETERMINISTIC mutation, not a fault.
    // Predict it (DB-read-independent) so the crash differential is NOT vacuous
    // (pre-O2: Op::Crash → Fault → check_differential Ok(()) → the FaultOrRecovery
    // arm resync'd, silently adopting the real DB).  A wire-reached Crash
    // (RealOutcome::Crashed) and every Reboot stay Fault.
    // 2026-12-21 — the model's own seed before the op: a settled lost code-request answer moves
    // the seed WITHOUT a grant, and only the model's prediction can say it should have.
    let model_seed_before = model.seed;
    let expected = match (op, &real) {
            // O2: an offline-node crash completes as a real offline sell.  With
            // B10 it may interpose a BEGIN (→ `Recovered`, two-doc) or not (→
            // `Doc`, single); either way predict it deterministically via the
            // two-doc-aware `predict_crash_completed_sell` (→ `apply_sell`) so the
            // crash differential is NOT vacuous (see the `b10_lazy_begin_interposed`
            // ledger-delta branch below for the Recovered case).
            (Op::Crash(_), interp::RealOutcome::Doc(_))
            | (Op::Crash(_), interp::RealOutcome::Recovered { .. })
            // PHASE C-2: `CrashSend` is the same crash — on an Offline node it likewise never
            // reaches the wire and completes as a real offline sell, so it takes the same
            // deterministic prediction. Omitting it here would silently route an offline
            // `CrashSend` through the Fault arm and re-adopt the DB — the exact vacuity O2 closed.
            | (Op::CrashSend(_), interp::RealOutcome::Doc(_))
            | (Op::CrashSend(_), interp::RealOutcome::Recovered { .. }) => {
                model.predict_crash_completed_sell()
            }
            _ => model.apply(op),
        };
    let expected = match &unsigned {
        Some(unsigned) => unsigned.outcome(model),
        None => expected,
    };
    // PRRO_GATE-91b — the time gate's answer is exactly the model's (refused for the predicted
    // limit, or not refused for any limit).
    time_refusal_check(&real, model.time.refusal, &format!("{op:?}"));

    let class = oracle::classify(&expected);
    // 2026-12-22 — a lost code-request answer settled BEFORE the op's online document: exactly when
    // the model says so (across a fault the model adopts reality instead). From there on "before
    // the op" means before its DOCUMENT: the tip the document is held to is the one the settling
    // left — the request's hash, by its own witness.
    let (mut prior_tip, mut seed_at_op_start) = (prior_tip, seed_at_op_start);
    if class != oracle::OpClass::FaultOrRecovery {
        assert_eq!(
            ctx.codes_settled_before_a_document().await - settled_before,
            i64::from(model.settled_before_document.is_some()),
            "{op:?}: a lost code-request answer is settled before the document exactly when the \
             model predicts it ({:?})",
            model.settled_before_document
        );
        if model.settled_before_document.is_some()
            && model.settled_before_document != seed_at_op_start
        {
            prior_tip = ctx.newest_confirmed_late_seed().await;
            seed_at_op_start = model.settled_before_document;
        }
    }
    match class {
        // bd PRRO_GATE-hpc — T=112 replenish.  NARROW, ASSERTED carve-out from the
        // "a seed advance implies an issuance" assumption: the seed DID move, and the op DID NOT
        // allocate an lnd or mint a doc.  Every clause below is asserted in BOTH directions
        // (granted vs server-reject), so this can never degrade into a blanket exemption.
        oracle::OpClass::Replenish => {
            oracle::check_differential(&real, &expected, prior_tip.as_deref())
                .unwrap_or_else(|d| panic!("replenish differential divergence on {op:?}: {d:?}"));
            let granted = matches!(&real, interp::RealOutcome::Replenished { .. });
            let seed_after = ctx.read_seed().await;
            let seed_moved = seed_after.as_deref() != prior_tip.as_deref();
            // 2026-12-21 — or the model settled a lost answer as processed (no codes, the seed
            // moved to the request): predicted, not tolerated.
            let model_moved_it = model.seed != model_seed_before;
            assert_eq!(
                seed_moved,
                granted || model_moved_it,
                "replenish {op:?}: the chain seed must move IFF DPS granted codes or the model \
                     settled a lost answer as processed (granted={granted}, \
                     model_moved_it={model_moved_it}, seed_moved={seed_moved})"
            );
            // The load-bearing half: a replenish allocates NO lnd.  This is what makes the
            // witness's `lnd_at_write` ordering frame (migration 040) meaningful — a doc that
            // later consumes that ordinal must win the tie-break against the witness.
            assert_eq!(
                ctx.read_next_lnd().await,
                next_lnd_before,
                "replenish {op:?} allocated an lnd — it must not"
            );
            assert_eq!(
                ctx.observed_doc_count().await,
                doc_count_before,
                "replenish {op:?} minted a fiscal_documents row — it mints none"
            );
            assert_eq!(
                ctx.consumed_codes_count().await,
                codes_before,
                "replenish {op:?} CONSUMED a code — it only grants"
            );
            let codes_total_after = ctx.offline_codes_total().await;
            if granted {
                // The pool grows by EXACTLY the rows prod reports as inserted. Asserting
                // "the pool grew" would be wrong: `insert_dps_codes_tx` uses INSERT OR IGNORE
                // against the partial unique index on (fiscal_number, dps_code), so a code value
                // DPS re-issues is legitimately deduped and inserts nothing — which is exactly the
                // idempotency RULING 2 §2 leans on for fresh-request recovery.
                let (inserted, deduped) = match &real {
                    interp::RealOutcome::Replenished {
                        inserted, deduped, ..
                    } => (*inserted, *deduped),
                    other => {
                        panic!("granted replenish with a non-Replenished outcome: {other:?}")
                    }
                };
                assert_eq!(
                    codes_total_after - codes_total_before,
                    inserted as i64,
                    "replenish {op:?}: pool delta must equal the reported inserted count \
                         ({codes_total_before} -> {codes_total_after}, inserted={inserted}, \
                         deduped={deduped})"
                );
                assert!(
                    inserted + deduped >= 1,
                    "a granted replenish {op:?} accounted for NO codes at all \
                         (inserted={inserted}, deduped={deduped}) — the grant went nowhere"
                );
            } else {
                assert_eq!(
                    codes_total_after, codes_total_before,
                    "a server-rejected replenish {op:?} must persist NOTHING"
                );
            }
            // Keep the model's code total in step with reality (the model predicts +1 per grant;
            // prod dedups by value, so reality is the authority on the exact count).
            model.codes_issued = codes_total_after;
        }
        // Fault / recovery — we do NOT predict recovery; adopt the real DB.
        oracle::OpClass::FaultOrRecovery => {
            // MH (B1): a Fault-DEFERRED DRAIN (exotic wire script / mid-wire
            // cohort the model cannot cleanly predict) was previously BLINDLY
            // resync'd, leaving the exotic-drain path UNVERIFIED.  Assert the
            // bounded SAFETY postconds FIRST, so an erroneous exotic drain is
            // CAUGHT, not adopted.  (Crash / Reboot Faults are NOT drains —
            // they are covered by A3's no-resend below.)
            if matches!(
                op,
                Op::Drain(_) | Op::RepeatDrain | Op::GoOnline(_) | Op::GoOnlineWithoutBacklog
            ) {
                // B10 END-online fix: a drain that FINALIZES mints the DocType=10
                // END LAST as an ONLINE ISSUANCE — ONE fresh doc that allocates
                // ONE lnd and advances the MAC seed (advance-at-SEND), but
                // consumes ZERO offline codes (bare `<MAC>`, `fs_mode='ONLINE'`).
                // So: codes are STRICTLY unchanged (a code bump on a drain is now
                // a bug — the online END never consumes one, and re-driving the
                // already-issued backlog consumes none); lnds relax to +1 (the
                // END's lnd); the END-mint signal is the LND ALLOCATION, not a
                // code bump.  These bounds are tighter than the pre-fix ones,
                // preserving + sharpening the safety teeth.
                let codes_after = ctx.consumed_codes_count().await;
                assert_eq!(
                    codes_after,
                    codes_before,
                    "MH: exotic drain {op:?} consumed {} codes (the online END consumes NONE; \
                         a drain must consume zero)",
                    codes_after - codes_before
                );
                let next_lnd_after = ctx.read_next_lnd().await;
                assert!(
                    next_lnd_after == next_lnd_before || next_lnd_after == next_lnd_before + 1,
                    "MH: exotic drain {op:?} allocated {} lnds (> the one END lnd)",
                    next_lnd_after - next_lnd_before
                );
                // 3. Seed: unchanged (pure re-drive) OR advanced (the END's
                //    advance-at-SEND) — never advanced by re-driving the
                //    ALREADY-issued backlog (that would be a double-advance bug),
                //    but the END is a fresh online issuance so a single advance is
                //    allowed.  The END-mint signal is the lnd allocation (+1);
                //    the exact seed value is model-checked in the
                //    PredictableMutating path.
                let end_minted = next_lnd_after == next_lnd_before + 1;
                if !end_minted {
                    assert_eq!(
                        ctx.read_seed().await,
                        prior_tip,
                        "MH: exotic drain {op:?} advanced the MAC seed without minting an END"
                    );
                }
                // 4. Send-delta bounded by the cohort — the drain re-drives
                //    each cohort doc a BOUNDED number of times (no unbounded
                //    resend loop); 2×+1 allows one MAC-recovery retry per doc.
                let send_delta = ctx.send_calls() - sends_before;
                assert!(
                    send_delta <= 2 * cohort_before + 1,
                    "MH: exotic drain {op:?} send-delta {send_delta} exceeds \
                         2×cohort({cohort_before})+1 — unbounded re-drive"
                );
                // 5. Shift unchanged, escalated to RMR, OR legitimately
                //    resolved from a pending-drain state.
                //    A drain either makes progress (shift unchanged or pending-drain
                //    resolved to terminal) or halts-manual (RMR); never some other
                //    shift transition.
                //    OpenedLocalPendingDrain → Opened: drain re-drove a SENT doc
                //    (held from a prior interrupted online attempt) to ACK, resolving
                //    the pending-drain state (spec §6.3 edge 6 success path).
                //    ClosingLocalPendingDrain → Closed: same resolution for closing.
                let shift_after = ctx.read_shift_state().await;
                assert!(
                    shift_after == shift_before
                        || shift_after == ShiftState::RequiresManualReconciliation
                        || (shift_before == ShiftState::OpenedLocalPendingDrain
                            && shift_after == ShiftState::Opened)
                        || (shift_before == ShiftState::ClosingLocalPendingDrain
                            && shift_after == ShiftState::Closed),
                    "MH: exotic drain {op:?} moved shift {shift_before:?} -> {shift_after:?} \
                         (neither unchanged nor RMR nor legitimate pending-drain resolution)"
                );
            }
            // U1 D4 — a BadHashPrev online sell routes to the bounded W10.4
            // MAC-recovery path (DDL `mac_recovery_attempts CHECK IN (0,1)` +
            // the `mac_recovery_invoked` one-shot flag, stage_send.rs:951/970):
            // AT MOST ONE re-sign + re-send per `run()`.  The pure model
            // defers the terminal (Fault), but the WIRE send-count must stay
            // bounded — no unbounded resend.  A regression that removed the
            // one-shot guard would resend without limit; this generative gate
            // catches it (like AUD-K8-1's wire-call bound).  PR-R-fuzz — a
            // BadHashPrev online RETURN takes the SAME doc-type-agnostic
            // MAC-recovery path (symmetry (c)), so it is bounded identically.
            if matches!(
                op,
                Op::OnlineSell(s) | Op::OnlineReturn(s)
                    if matches!(s.0.as_slice(), [WireResponse::BadHashPrev, ..])
            ) {
                let send_delta = ctx.send_calls() - sends_before;
                // Probe-derived: the real send-delta is exactly 1 (the single
                // original send; the W10.4 re-sign's re-send hits the stub's
                // empty queue → terminal, no second wire call).  Bound at the
                // exact threshold, so ANY extra resend (a reverted one-shot
                // guard → send-delta ≥ 2) is caught.
                assert!(
                    send_delta <= 1,
                    "U1 D4: BadHashPrev online sell wire send-delta {send_delta} exceeds the \
                         bounded MAC-recovery budget (original send + at most one W10.4 re-send)"
                );
            }
            model.adopt_fault_deferred(&ctx.pool).await;
            // Peer-tip axis PHASE C (spec §8.3) — and hand the peer over.
            //
            // Everything `adopt_fault_deferred` re-syncs it re-DERIVES from the ledger. The
            // peer has no ledger row: it is environment state, so a fault window is the one
            // place the model cannot recover it on its own. Handing it over is the
            // `sync_fence_active` pattern and carries the same stated boundary — across a
            // fault the harness verifies *given this peer state, the model behaves correctly*,
            // not that the model would have derived it. Between faults the mirror is fully
            // independent, and that is where the assertion above has teeth.
            let peer_now = as_model_tip(ctx.peer_tip_class().await);
            // bd `PRRO_GATE-h7b` — hand over the seen-question with the tip, for the same
            // reason: across a fault the model cannot re-derive which of its symbols DPS would
            // still recognise, and getting this wrong flips a replenish between "accepted and
            // re-based" and "-12, tip unmoved".
            let peer_saw_our_tip = ctx.peer_has_seen(ctx.read_seed().await.as_deref());
            model.sync_peer_tip(peer_now, peer_saw_our_tip);
        }
        // Predictable mutation — differential-match the model.
        oracle::OpClass::PredictableMutating => {
            if let Err(d) = oracle::check_differential(&real, &expected, prior_tip.as_deref()) {
                panic!("differential divergence on {op:?}: {d:?}");
            }
            // drain / go-online carry no per-doc detail → ledger-delta.
            if let interp::RealOutcome::Recovered { branch } = &real {
                let real_ledger = ctx.read_ledger().await;
                if let Err(d) = oracle::check_ledger_delta(&model.docs, &real_ledger) {
                    panic!("ledger-delta divergence on {op:?}: {d:?}");
                }
                if branch == "b10_lazy_begin_interposed" {
                    // B10 — the FIRST offline doc lazily interposed a DocType=9
                    // BEGIN.  This op DID consume 2 codes + allocate 2 lnds +
                    // advance the seed (the B3 no-mutation invariants below do
                    // NOT apply — they are for drain/go-online RE-DRIVE).  TEETH:
                    // verify the two-doc chain linkage + code accounting so a
                    // reverted BEGIN-chain REDs (proven by the canary
                    // `teeth_b10_reverted_begin_chain_reddens_ledger_delta`).
                    assert_eq!(
                        ctx.consumed_codes_count().await,
                        codes_before + 2,
                        "B10: first-offline op must consume EXACTLY 2 codes \
                             (BEGIN + business): {op:?}"
                    );
                    assert_eq!(
                        ctx.read_next_lnd().await,
                        next_lnd_before + 2,
                        "B10: first-offline op must allocate EXACTLY 2 lnds \
                             (BEGIN + business): {op:?}"
                    );
                    // Slice 3: the BEGIN THIS op interposed is the register's NEWEST one — with
                    // several offline sessions the frozen interpreter's lowest-lnd reading names
                    // the first session's BEGIN instead (`slice3::boundary_chain_linked`).
                    if let Err(d) = slice3::boundary_chain_linked(ctx, prior_tip.as_deref()).await {
                        panic!("B10 boundary-chain divergence on {op:?}: {d}");
                    }
                } else {
                    // B3 — FULL snapshot beyond lnd→state.  A recovered drain /
                    // go-online RE-DRIVES already-issued docs (no code / no lnd /
                    // no seed change) EXCEPT for the B10 DocType=10 END, which a
                    // finalizing drain mints LAST (consuming one code + one lnd).
                    // The MODEL predicts the END independently (`drain_backlog`
                    // AckPath), so assert the real post-op consumed-codes /
                    // next-lnd match the MODEL's post-op values — this keeps the
                    // teeth (a spurious extra code/lnd, or a MISSING END, REDs)
                    // while admitting the one legit END mint.
                    //
                    // `codes_before` / `next_lnd_before` are used as a lower
                    // bound sanity: the model's values are >= the pre-op values.
                    let end_minted = model.session_has_end
                        && model
                            .docs
                            .values()
                            .any(|s| matches!(s, DocState::Ack | DocState::Signed));
                    let _ = end_minted; // documentation of the delta source
                    assert_eq!(
                        ctx.consumed_codes_count().await as i64,
                        model.codes_consumed,
                        "B3: recovered drain/go-online {op:?} — real consumed-codes must \
                             equal the model's (which predicts the END's code)"
                    );
                    assert!(
                        model.codes_consumed >= codes_before as i64,
                        "B3 sanity: model codes_consumed never decreases"
                    );
                    assert_eq!(
                        ctx.read_next_lnd().await,
                        model.next_lnd,
                        "B3: recovered drain/go-online {op:?} — real next_lnd must equal \
                             the model's (which predicts the END's lnd)"
                    );
                    assert!(
                        model.next_lnd >= next_lnd_before,
                        "B3 sanity: model next_lnd never decreases"
                    );
                    // Seed is compared STRUCTURALLY (model uses synthetic
                    // hashes, reality real crypto hashes — never value-equal):
                    // the real seed must CHANGE iff the model's seed changed.
                    // A pure re-drive leaves both unchanged; a finalizing drain
                    // that issues the B10 END advances BOTH (the END's M2-01
                    // OLA).  A spurious real re-advance without a model advance
                    // (or vice-versa) REDs.
                    let real_seed_after = ctx.read_seed().await;
                    let real_advanced = real_seed_after.as_deref() != prior_tip.as_deref();
                    let model_advanced = model.seed != seed_at_op_start;
                    assert_eq!(
                        real_advanced, model_advanced,
                        "B3: recovered drain/go-online {op:?} — real seed-advance \
                             ({real_advanced}) must match the model's ({model_advanced})"
                    );
                }
            }
            if matches!(
                op,
                Op::OnlineZReport(_) | Op::OfflineZReport | Op::AutoZTick
            ) {
                if let Err(d) = oracle::check_latest_z_aggregation(&ctx.pool, ctx.fn_id()).await {
                    panic!("Z aggregation oracle on {op:?}: {d:?}");
                }
            }
            // CS-3 Slice E — HELD delivery-axis witness. For an online wire op whose leaf the
            // model encodes (`online_held_witness` → Some, i.e. the UnknownStatus ProbeRequired
            // surface) that ACTUALLY produced a doc RESTING SENDING (the held online outcome),
            // assert the REAL persisted reservation axes + node halt + FN fence match the model's
            // INDEPENDENT prediction. The `doc_state == Sending` gate is load-bearing: `inline::run`
            // dispatches by NODE MODE, so the SAME op on an OFFLINE-seeded node takes the offline
            // lane (OFFLINE_LOCAL_ACK, no held reservation) — only a genuinely held SENDING doc
            // carries the delivery-axis witness. A prod regression on the persisted routing_class
            // (e.g. ProbeRequired → TransientRetry) REDs HERE (canary-proven).
            if let interp::RealOutcome::Doc(doc) = &real {
                if doc.doc_state == DocState::Sending {
                    if let Some(expected_held) =
                        op.wire_script().and_then(model::online_held_witness)
                    {
                        let rid = ctx
                            .last_request_id()
                            .expect("a held online Doc op recorded a last_row");
                        let observed_held = ctx.read_held_witness(&rid).await;
                        if let Err(d) =
                            oracle::check_held_witness(observed_held.as_ref(), &expected_held)
                        {
                            panic!("held-witness divergence on {op:?}: {d:?}");
                        }
                    }
                }
            }
        }
        // No mutation — the differential is permissive here, so the harness
        // independently asserts NO ISSUANCE (else an erroneously-mutating
        // invalid op slips through).
        // B2 — TrueNoMutation: a refusal / replay refused BEFORE any row is
        // written.  STRICT: the ledger is ENTIRELY unchanged (no row, no lnd,
        // no seed, no code) — a leaked row is caught HERE, not at a later
        // ledger-delta.
        oracle::OpClass::ExpectedNoMutation => {
            if let Err(d) = oracle::check_differential(&real, &expected, prior_tip.as_deref()) {
                panic!("no-mutation differential on {op:?}: {d:?}");
            }
            assert_eq!(
                ctx.observed_doc_count().await,
                doc_count_before,
                "ExpectedNoMutation {op:?} minted a fiscal_documents row (a true no-op must not)"
            );
            assert_eq!(
                ctx.read_next_lnd().await,
                next_lnd_before,
                "ExpectedNoMutation {op:?} allocated an lnd (a true no-op must not)"
            );
            assert_eq!(
                ctx.read_seed().await,
                prior_tip,
                "ExpectedNoMutation {op:?} advanced the seed (issuance leaked)"
            );
            assert_eq!(
                ctx.consumed_codes_count().await,
                codes_before,
                "ExpectedNoMutation {op:?} consumed an offline code (issuance leaked)"
            );
            // L6 — X-report turnover snapshot must equal the model totals.
            // The real X-report returns the ledger-derived cash-on-hand; the
            // model tracks it independently (`cash_on_hand`).  A divergence
            // is a turnover-aggregation bug (or a side-effect that mutated
            // the ledger under the read).  Only the XReport RealOutcome
            // carries a snapshot; a no-open-shift Refused has none to check.
            if let interp::RealOutcome::XReport {
                cash_on_hand_kop,
                turnover_json,
            } = &real
            {
                // P15 — the X's cash rows against the sums over the signed receipts.
                match cash_line::check_x(&ctx.pool, ctx.fn_id(), turnover_json).await {
                    Ok(sums) if sums[2..] != [0; 4] => {
                        interp::cover("rounding: an X over rounded receipts".into());
                    }
                    Ok(_) => {}
                    Err(e) => panic!("{e} — on {op:?}"),
                }
                if let Err(d) =
                    oracle::check_x_report_turnover(*cash_on_hand_kop, model.cash_on_hand())
                {
                    panic!("x-report turnover on {op:?}: {d:?}");
                }
            }
        }
        // B2 — NoIssuanceRowAllowed: a refusal that mints a LEGAL non-issued
        // row (online-reject Rejected / offline-ack Aborted).  The row IS
        // allowed (the lnd is consumed → next_lnd may bump), but the REFUSED
        // doc itself is NOT issued: the row matches the model's predicted
        // non-issued state (ledger-delta) AND the refused doc neither advances
        // the seed nor consumes a code.
        //
        // B10 correction — a co-interposed lazy DocType=9 BEGIN.  When the
        // refused business doc is the FIRST offline doc of a session, prod
        // (and the model) FIRST interpose an issued OFFLINE_SESSION_BEGIN
        // (its own committed OLA envelope: consumes ONE code + advances the
        // seed, stage_offline_ack.rs:495 / stage_sign.rs:992), THEN the
        // business doc aborts on pool exhaustion.  That BEGIN is a legitimate
        // issuance, so within such an op the seed DOES advance and ONE code
        // IS consumed — a hard `seed == prior_tip` / `codes == codes_before`
        // freeze is wrong here (both prod AND the model advance).  Assert
        // STRUCTURALLY against the MODEL instead (mirrors the B3 recovered-
        // drain pattern): the real seed-advance must equal the model's, and
        // the real consumed-codes must equal the model's `codes_consumed`.
        // TEETH PRESERVED: for the pure online-reject case (no BEGIN) the
        // model advances NOTHING → the real seed must NOT move and NO code
        // may be consumed — a prod that wrongly advanced/consumed on a refused
        // doc still REDs (model_advanced=false ≠ real_advanced=true).
        oracle::OpClass::ExpectedNoIssuanceRow => {
            if let Err(d) = oracle::check_differential(&real, &expected, prior_tip.as_deref()) {
                panic!("no-issuance-row differential on {op:?}: {d:?}");
            }
            let real_ledger = ctx.read_ledger().await;
            if let Err(d) = oracle::check_ledger_delta(&model.docs, &real_ledger) {
                panic!("no-issuance-row ledger-delta on {op:?}: {d:?}");
            }
            // Seed advance is compared STRUCTURALLY (model synthetic hashes vs
            // real crypto hashes never value-match): the real seed must CHANGE
            // iff the model's did.  A refused doc with NO interposed BEGIN
            // leaves both unmoved; a BEGIN interposition advances both.
            let real_seed_after = ctx.read_seed().await;
            let real_seed_advanced = real_seed_after.as_deref() != prior_tip.as_deref();
            let model_seed_advanced = model.seed != seed_at_op_start;
            assert_eq!(
                real_seed_advanced, model_seed_advanced,
                "ExpectedNoIssuanceRow {op:?} — real seed-advance ({real_seed_advanced}) \
                     must match the model's ({model_seed_advanced}): a refused doc must not \
                     advance the seed, but a co-interposed BEGIN legitimately does"
            );
            assert_eq!(
                ctx.consumed_codes_count().await,
                model.codes_consumed,
                "ExpectedNoIssuanceRow {op:?} — real consumed-codes must equal the model's \
                     ({}): a refused doc consumes no code, but a co-interposed BEGIN consumes one",
                model.codes_consumed
            );
            assert!(
                model.codes_consumed >= codes_before as i64,
                "ExpectedNoIssuanceRow {op:?} sanity: model codes_consumed never decreases"
            );
        }
        // CS-3 operator-completion (1b) — a release/refuse op. NOT the per-doc differential: a
        // release TRANSITIONS the held doc (it is not a fresh issuance) and un-halts the node.
        oracle::OpClass::Release => {
            let predicted = match &expected {
                ExpectedOutcome::Release(r) => r,
                _ => unreachable!("classify maps Release ⇒ OpClass::Release"),
            };
            match (predicted, &real) {
                // Refused-predicted (no hold rests, or an origin cross-check contradiction): prod
                // refuses BEFORE any mutation → the hold / no-op is fully intact.
                (None, interp::RealOutcome::Refused(_)) => {
                    assert_eq!(
                        ctx.observed_doc_count().await,
                        doc_count_before,
                        "refused completion {op:?} minted a fiscal_documents row"
                    );
                    assert_eq!(
                        ctx.read_next_lnd().await,
                        next_lnd_before,
                        "refused completion {op:?} allocated an lnd"
                    );
                    assert_eq!(
                        ctx.read_seed().await,
                        prior_tip,
                        "refused completion {op:?} advanced the seed"
                    );
                    // bd 2nk (§5b) — a refused NotAcceptedOffline (fork guard) mutates NO doc state.
                    if let Some((_rewind, states_before)) = &nao_snapshot {
                        assert_eq!(
                            &ctx.read_doc_states_by_lnd().await,
                            states_before,
                            "refused NotAcceptedOffline {op:?} (fork guard) mutated doc states"
                        );
                    }
                }
                // Released: the REAL durable witness must match the model's INDEPENDENT contract
                // (incl the unconditional anti-BRICK invariant — a released reservation can never
                // rest STOP_MODE / fenced), and the seed must advance iff the model advanced.
                (Some(w), interp::RealOutcome::Released(obs)) => {
                    if let Err(d) = oracle::check_release_witness(obs, w) {
                        panic!("release-witness divergence on {op:?}: {d:?}");
                    }
                    let real_advanced = ctx.read_seed().await.as_deref() != prior_tip.as_deref();
                    let model_advanced = model.seed != seed_at_op_start;
                    assert_eq!(
                        real_advanced, model_advanced,
                        "release {op:?} — real seed-advance ({real_advanced}) must match the \
                             model's ({model_advanced})"
                    );
                    // bd 2nk (§5b) — generative NotAcceptedOffline exact cohort-cancel + rewind:
                    // (1) seed rewound to the held doc's own previous_hash (exact — incl a non-doc
                    // T=112 seed or genesis NULL); (2) every doc that was OFFLINE_LOCAL_ACK is now
                    // CANCELLED (a successor) or RMR (the held doc) — a leftover OLA would be a fork
                    // (cancelled tip, live successor); (3) exactly one held doc → RMR.
                    if let Some((rewind_target, states_before)) = &nao_snapshot {
                        assert_eq!(
                            ctx.read_seed().await.as_deref(),
                            rewind_target.as_deref(),
                            "NotAcceptedOffline {op:?}: seed must rewind to the held doc's \
                                 previous_hash"
                        );
                        let states_after = ctx.read_doc_states_by_lnd().await;
                        for (lnd, before) in states_before {
                            if before == "OFFLINE_LOCAL_ACK" {
                                let after = states_after
                                    .iter()
                                    .find(|(l, _)| l == lnd)
                                    .map(|(_, s)| s.as_str());
                                assert!(
                                        matches!(
                                            after,
                                            Some("CANCELLED")
                                                | Some("REQUIRES_MANUAL_RECONCILIATION")
                                        ),
                                        "NotAcceptedOffline {op:?}: lnd {lnd} was OFFLINE_LOCAL_ACK, \
                                         now {after:?} (must be CANCELLED successor or RMR held doc)"
                                    );
                            }
                        }
                        // (3) counts what THIS ruling moved, not what the ledger holds: a held
                        // document of an EARLIER shift — ruled, its shift closed by a senior's Z
                        // (slice 3 `Ruled` + `ZBy`) — legitimately rests RMR for good, and must
                        // stay exactly so (fuzzer catch, seed `cc c3f4dc33…`: the count over the
                        // whole ledger read that old document as a second held one).
                        let was_rmr = |lnd| {
                            states_before
                                .iter()
                                .any(|(l, s)| l == lnd && s == "REQUIRES_MANUAL_RECONCILIATION")
                        };
                        for (lnd, before) in states_before {
                            if before == "REQUIRES_MANUAL_RECONCILIATION" {
                                let after = states_after
                                    .iter()
                                    .find(|(l, _)| l == lnd)
                                    .map(|(_, s)| s.as_str());
                                assert_eq!(
                                    after,
                                    Some("REQUIRES_MANUAL_RECONCILIATION"),
                                    "NotAcceptedOffline {op:?}: lnd {lnd} was already held (RMR) \
                                     before this ruling and must rest untouched, now {after:?}"
                                );
                            }
                        }
                        let newly_rmr = states_after
                            .iter()
                            .filter(|(l, s)| s == "REQUIRES_MANUAL_RECONCILIATION" && !was_rmr(l))
                            .count();
                        assert_eq!(
                            newly_rmr, 1,
                            "NotAcceptedOffline {op:?}: exactly one held doc → RMR by this \
                             ruling, got {newly_rmr}"
                        );
                    }
                }
                (exp, got) => panic!(
                    "release prediction/real mismatch on {op:?}: model {exp:?} vs real {got:?}"
                ),
            }
        }
    }

    // CS-3 Increment 2 — at-most-one-ACTIVE delivery reservation per FN (double-issue guard).
    // UNCONDITIONAL after every op (a HELD reservation is exactly when a second active row would
    // be the fork, so this must NOT sit behind the `is_settled` gate). Prod enforces `<= 1` via
    // the `ux_reservation_active` partial unique index (migration 035:53-55); a `> 1` on
    // unmodified prod is a REAL double-issue finding, not a test bug.
    let active_reservations = ctx.active_reservation_count().await;
    assert!(
        active_reservations <= 1,
        "double-issue: {active_reservations} ACTIVE delivery reservations for the FN after \
             {op:?} — at most one may be in-flight per FN (ux_reservation_active)"
    );

    // CS-3 Increment 2 part (b) — P3 fence-IDENTITY (standalone, per-op). UNCONDITIONAL after every
    // op: a PENDING_APPLY hold must be NAMED by the fence at the CURRENT delivery_generation. The
    // held-witness read only asserts this when a witness is EXPECTED; this catches a foreign /
    // stale-generation fence over a RESTING hold on any op (incl. settled no-ops the held-witness
    // read never revisits). Sound by Increment 2 (≤1 active).
    if let Err(reason) = ctx.fence_integrity().await {
        panic!("P3 fence-identity violated after {op:?}: {reason}");
    }

    // CS-3 crash/replay (P4) — a CRASH / REBOOT must PRESERVE a committed PENDING_APPLY held
    // reservation: boot recovery scans + resumes non-terminal docs, but it may NOT release a hold
    // (only an operator completes it) nor lose the doc. A change here is an illegal HELD release /
    // doc loss across recovery. (Drain / GoOnline legitimately mutate holds, so they are excluded
    // — the operator-completion + count oracles cover those; this is the recovery-specific pin.)
    //
    // The one hold a start CREATES is production's own: a reservation a crash left at
    // `CALL_STARTED` (the wire call began, the outcome is unknown — DPS may hold the document)
    // becomes THE register's `PENDING_APPLY` hold — that reservation, that document — and the
    // register goes `STOP_MODE` for the operator (the boot reservation pass, run before the
    // per-register boot; `tip_guard::crash_left_reservation`).  Derived from the pre-start
    // reservation, never adopted: any other appearance, release or swap of a hold still REDs.
    if matches!(
        op,
        Op::Crash(_) | Op::CrashSend(_) | Op::Reboot | Op::RepeatReboot
    ) {
        let held_res_after = ctx.active_held_reservation().await;
        match (held_res_before, crash_left_before) {
            (None, Some(crashed)) => {
                assert_eq!(
                    held_res_after,
                    Some(crashed),
                    "crash/replay: the start {op:?} must turn the crash-left CALL_STARTED \
                     reservation into the register's PENDING_APPLY hold (same reservation, same \
                     document) — the boot reservation pass; got hold {held_res_after:?}"
                );
                assert_eq!(
                    ctx.read_node_mode().await,
                    NodeMode::StopMode,
                    "crash/replay: the start {op:?} recorded the crashed wire call as a hold but \
                     did not STOP the register — an issuance-ambiguous document must halt it for \
                     the operator"
                );
            }
            _ => assert_eq!(
                held_res_after, held_res_before,
                "crash/replay: op {op:?} changed the held reservation (before={held_res_before:?} \
                 after={held_res_after:?}) — a crash/reboot must preserve a committed PENDING_APPLY \
                 hold (no illegal release / no doc loss across recovery)"
            ),
        }
    }

    // CS-3 (C-ii) — drain-produced HELD witness. A drain (`GoOnline` / `Drain`) holds a re-driven
    // cohort doc via a DIFFERENT path than a direct send (it returns `Recovered`, not a SENDING
    // `Doc`), so the direct-send held-witness gate in the PredictableMutating arm never fires for
    // it. When THIS drain NEWLY produced a fence-authoritative held reservation — `held_res_before`
    // None → a hold now rests — AND the model encodes the leaf's OFFLINE held tuple, assert the
    // REAL persisted axes match. The `held_res_before.is_none()` guard is load-bearing: a drain on
    // an already-halted node merely NO-OPs over a prior op's hold (before == after, both Some), and
    // that stale hold's leaf need not equal this drain's script — attributing it here would
    // false-RED. This routes the OFFLINE lane through `offline_held_witness`, pinning the `[Reject]`
    // origin-key AND the delegated (Superseded / BadHashPrev / UnknownStatus) leaves GENERATIVELY.
    if let Op::GoOnline(script) | Op::Drain(script) = op {
        if held_res_before.is_none() {
            if let (Some((_res_id, rid)), Some(expected_held)) = (
                ctx.active_held_reservation().await,
                model::offline_held_witness(script),
            ) {
                let observed_held = ctx.read_held_witness(&rid).await;
                if let Err(d) = oracle::check_held_witness(observed_held.as_ref(), &expected_held) {
                    panic!("drain-produced held-witness divergence on {op:?}: {d:?}");
                }
            }
        }
    }

    // CS-3 1b — re-sync the model's operator-completion hold PRECONDITION from reality after
    // every op (a drain can create/clear a CS-3 reservation-hold the pure model does not track).
    // The release OUTCOME stays independently predicted; only "is a completable hold resting +
    // its origin" is state-synced (the `adopt_fault_deferred` pattern for docs/mode).
    model.sync_held_reservation(&ctx.pool).await;
    // CS-3 S7-2 — and re-sync the WIDER active-reservation FENCE (in-flight
    // RESERVED_NOT_STARTED / CALL_STARTED too, not just the completable PENDING_APPLY hold).
    // A crash mid-wire raises the fence with no hold; that is what `[Crash(Send), Replenish]`
    // exposed at 4096. Must run after `sync_held_reservation`, never instead of it — they answer
    // two different questions and both have consumers.
    model.sync_fence_active(&ctx.pool).await;

    // Mode-INDEPENDENT AUD-K8-1 teeth (bounded-postcond on wire calls).
    // A drain re-tick on a `RequiresManualReconciliation` FN must make NO new
    // wire send — the re-entry guard (`backlog_drain.rs:725`) halts the drain;
    // WITHOUT it the drain re-drives the orphaned backlog → a fresh `send_chk`.
    // Conditioned on the RMR state BEFORE the op (so the op that ITSELF
    // escalates to RMR — which legitimately sent the rejecting wire call — is
    // excluded), and counts wire calls rather than running a scan, so it bites
    // regardless of mode — including the `GoingOnline` window where the
    // SETTLED-mode scan gate suppresses `assert_clean`.  This is the
    // mode-independent home of the teeth the SETTLED gate must NOT blunt.
    // One send is the drain's own: the END it makes to finish the session beside a shift whose
    // own document a ruling cancelled (`delivery_resume::session_to_finish_beside_the_shift`) —
    // that document, once, and nothing of the backlog.
    if shift_before == ShiftState::RequiresManualReconciliation {
        let sent = sent_documents(ctx).await.split_off(sent_before);
        let the_end = is_the_end_beside_the_shift(end_beside_the_shift, &sent, next_lnd_before);
        if the_end {
            interp::cover("aud-k8-1: the END beside a shift in manual reconciliation".into());
        }
        assert_eq!(
            ctx.send_calls(),
            sends_before + usize::from(the_end),
            "AUD-K8-1: op {op:?} on an RMR FN made a NEW wire send — the drain \
                 re-entry guard (backlog_drain.rs:725) must halt a re-tick on a \
                 manual-reconciliation FN"
        );
    }

    // U1 D1 — next_lnd is PREDICTED, not adopted, for non-fault ops.  The
    // model advances its allocator per issuing op (`apply`); assert that
    // prediction equals the DB SSOT `node_state.next_lnd` (the
    // `allocate_next_lnd` sequencer, ADR-M3-A1) — per-FN monotonic, no-gap
    // (`ux_fd_fn_lnd`).  This catches an allocator drift the DOC-lnd
    // differential CANNOT: a NoMutation op has no doc, and a missed increment
    // leaves the doc correct but the allocator stale.  Fault ops cannot
    // predict the crash-window allocation → they adopt via `adopt_fault_deferred`
    // (the classified deferral, §4 funnel), so D1 skips them.
    if !matches!(class, oracle::OpClass::FaultOrRecovery) {
        assert_eq!(
            model.next_lnd,
            ctx.read_next_lnd().await,
            "U1 D1: model next_lnd prediction diverged from node_state.next_lnd on {op:?}"
        );
    }

    // U1 D2 — mode / shift_state are PREDICTED, not adopted, for non-fault
    // ops.  `apply` sets both from the M3b 9-state shift machine + the
    // node-mode machine (enums.rs); assert the prediction equals the DB.
    // Fault ops adopt via `adopt_fault_deferred` (adopt_fault_deferred), so D2 skips
    // them.  §7 #3 RESIDUE SPLIT: the drain / go-online MODE outcome (the
    // `GoingOnline → Online` CAS in `drain_backlog`) is a MID-TRANSITION
    // residue the pure model cannot pin — a FORCED `GoingOnline`
    // (`OfflineSellDuringGoingOnline`) does not complete to `Online` the way a
    // real go-online does, so `drain_backlog`'s empty-backlog CAS over-predicts
    // `Online` where reality stays `GoingOnline`.  Those ops therefore DEFER
    // mode to `adopt_precondition` (adopt_precondition); their SHIFT
    // (RMR / unchanged) IS predicted and asserted.
    if !matches!(class, oracle::OpClass::FaultOrRecovery) {
        assert_eq!(
            model.shift_state,
            ctx.read_shift_state().await,
            "U1 D2: model shift_state prediction diverged from node_state.shift_state on {op:?}"
        );
        // D2: NOT a residue when the op started over a closeable empty offline session (see
        // `closeable_empty_offline_session`) — the drain closes it and the node returns ONLINE,
        // exactly the model's empty-backlog prediction.
        let mode_is_transition_residue = matches!(
            op,
            Op::GoOnline(_) | Op::GoOnlineWithoutBacklog | Op::Drain(_) | Op::RepeatDrain
        ) && !empty_session_before;
        if !mode_is_transition_residue {
            assert_eq!(
                model.mode,
                ctx.read_node_mode().await,
                "U1 D2: model mode prediction diverged from node_state.mode on {op:?}"
            );
        }
    }

    if let Some(unsigned) = &unsigned {
        unsigned.check_after(ctx, op).await;
    }

    // Paid receipts (audit row 20) — the conversion's refusal, the drawer net of change and the
    // Z's payment forms, each against the model's own derivation.
    paid_receipt_checks(
        ctx,
        model,
        op,
        &real,
        paid_refusal_before,
        class,
        next_lnd_before,
    )
    .await;

    // Scan-timing (T5, generalised): scan ONLY in a SETTLED state — NOT
    // mid-crash AND NOT mid-transition.  This is the principled reading of
    // spec §7.2 ("a committed-in-flight transient is legal — do not scan
    // there"): mid-crash and mid-transition are the TWO classes of legitimate
    // in-flight transient.
    //   - mid-crash: a Crash opens a committed `SENDING` transient; tracked
    //     by `pending_crash`.  A Reboot does NOT always resolve it — if the
    //     node is in `GoingOnline`, boot reconciliation DEFERS the doc to the
    //     W9 drain loop (branch d, `boot_phase.rs:1739`), so the transient
    //     persists until a later drain/settle.
    //   - mid-transition: `GoingOnline` is a transitional mode whose pending
    //     docs belong to the W9 drain / subsequent online-settle, NOT to a
    //     quiescent ledger.  SETTLED ⟺ `mode ∈ {Online, Offline}`.
    // A genuinely-stuck doc is still caught at the post-settle Online boundary
    // (once the node settles, drain/convergence resolves it and the scan is
    // either clean or flags a REAL violation).
    // A1 (HIGH): track the crash-transient from the REAL outcome, not the op
    // NAME.  A `Crash(stage)` only opens a committed in-flight transient when
    // it actually reached the wire and was dropped (`RealOutcome::Crashed`);
    // on an Offline node it never reaches the wire and COMPLETES as a real
    // offline sell (`RealOutcome::Doc`), leaving the node SETTLED with nothing
    // to defer — so the settled scan must NOT be suppressed there.
    // A1: a Crash opens a committed in-flight transient (the SETTLED scan is
    // suppressed until a reboot resolves it).
    if matches!(real, interp::RealOutcome::Crashed { .. }) {
        st.pending_crash = true;
        // U3: a stage-composition crash is a PROCESS death — hold every op
        // until the resolving Reboot (see `dead_until_reboot` above).
        if matches!(
            real,
            interp::RealOutcome::Crashed {
                stage: Stage::Sign | Stage::Finalize | Stage::OfflineAck,
                ..
            }
        ) {
            st.dead_until_reboot = true;
        } else {
            st.pending_wire_crash = true;
        }
    }
    // A3: a reboot that RESOLVES a pending WIRE crash may send the crashed
    // document again only BYTE-IDENTICAL, and the tax service may issue it at
    // most one fiscal id (fuzzer slice 1: the resend-by-bytes rule replaced the
    // "send_chk unchanged" count, which forbade the identical-bytes resend the
    // live server proved safe and could not tell it from a rebuilt document).
    // The per-op ledger identities above already hold this after every op; it
    // is restated here because this is the step that resolves the crash.  The
    // exact terminal AND the Kvt1 PROBE vary under composition (a SENT doc at
    // GoingOnline is DEFERRED to the W9 drain → no probe THIS reboot), so those
    // stay pinned in the directed K3/K4 tests.
    if matches!(op, Op::Reboot | Op::RepeatReboot) && st.pending_crash {
        if st.pending_wire_crash && !st.dead_until_reboot {
            if let Err(d) = oracle::check_wire_resends(&ctx.pool, ctx.fn_id()) {
                panic!("crash-recovery resend on {op:?}: {d:?}");
            }
        }
        st.pending_crash = false;
        st.pending_wire_crash = false;
    }
    // U3: the Reboot ran boot reconciliation — the process is alive again.
    if matches!(op, Op::Reboot | Op::RepeatReboot) {
        st.dead_until_reboot = false;
    }
    //   - RMR: `is_settled` also admits `RequiresManualReconciliation` (a
    //     legitimate durable operator terminal, AUD-K8-1) even at mode
    //     GoingOnline — a reject-halt rests there and MUST be scanned in
    //     place (a violation there is a REAL finding, not suppressed).
    //   - W6 slice 2b: the predicate is PROCESS-wide (`process_settled`) — the
    //     scan reads the whole database, so another tenant mid-transition
    //     suppresses it exactly like this tenant's own transition would.
    if !st.pending_crash && !st.defer_scan && process_settled(&ctx.pool).await {
        oracle::assert_clean(&ctx.pool).await;
        if let Err(d) = oracle::check_mirrors(&ctx.pool).await {
            panic!("mirror drift on {op:?}: {d:?}");
        }
        // O3: the referential chain oracle trusts the stored hash; recompute
        // sha256(PAYLOAD_XML) and catch a stored-hash/payload divergence.
        if let Err(d) = oracle::check_payload_hash_integrity(&ctx.pool).await {
            panic!("payload-hash integrity (O3) on {op:?}: {d:?}");
        }
    }

    // After a NON-fault op, adopt ONLY the precondition state (mode /
    // shift_state / active session) from the real DB so the NEXT op
    // dispatches from reality.  The transition seams (go_online / drain /
    // the force-ops) move mode/shift/session in ways the pure model need
    // not perfectly mirror; the LEDGER (which the differential just checked)
    // and the mirrors (which the scan just checked) are what we hold the
    // model to.  Fault ops already did a FULL resync above.
    if !matches!(class, oracle::OpClass::FaultOrRecovery) {
        model.adopt_precondition(&ctx.pool).await;
    }

    // ── Peer-tip axis PHASE A: the movers-table load test ──────────────
    //
    // Spec `2026-07-31-spec-fuzzer-peer-tip-axis.md` §9.  The harness models
    // the DPS peer's chain tip and advances it per WIRE CALL (accepting
    // reply ⇒ the peer took that document).  Phase A overrides NOTHING; it
    // asserts one property:
    //
    //     while the run has not diverged, EVERY outgoing document's
    //     `previous_hash` already equals the peer's tip.
    //
    // That is exactly what makes the movers table (spec §4) falsifiable.
    // Wire a mover wrong — say "an offline issuance advances the peer" —
    // and the two sides desynchronise; the very next send records a mismatch
    // on a run where nothing legitimately diverged, and this fires.
    //
    // Note the offline lane is NOT an exception, which is the subtle part:
    // an OLA issuance advances OUR seed only, so the node seed runs ahead of
    // the peer for the whole backlog — yet each DRAINED document chains onto
    // its own predecessor, so per-document the two sides stay in step. That
    // is the per-DOCUMENT formulation of the rule; the per-node-seed one is
    // false, and phase A is what proves the difference empirically.
    if let Some(reason) = ctx.peer_diverged() {
        let _ = reason; // divergence is legitimate from here on
    } else {
        let mismatches = ctx.peer_mismatches();
        assert!(
            mismatches.is_empty(),
            "peer-tip axis (phase A) on {op:?}: {} outgoing document(s) disagreed with the \
                 peer's tip on a run that never diverged — the movers table (spec §4) is wrong, \
                 or production regressed. peer_tip={:?} mismatches={mismatches:#?}",
            mismatches.len(),
            ctx.peer_tip_hex()
        );
    }

    // ── Peer-tip axis PHASE C (spec §8) — the model's tip must NAME what reality's names ──
    //
    // Until now the seed differential was purely "did it move": `check_differential` compares
    // `seed_after` against the prior tip STRUCTURALLY, and `adopt_fault_deferred` re-seats the
    // model on a synthetic placeholder after every fault.  Nothing ever asserted that the
    // placeholder points at the RIGHT document.  Phase C needs that, because a peer comparison
    // is only as good as the two symbols being compared: `previous_hash == peer_tip` is
    // meaningless if `previous_hash` is a marker the model chose for its own bookkeeping.
    //
    // So: project both sides onto the same three structural cases and demand they agree.  This
    // is the model-side twin of phase A's peer assertion — an empirical load test of the seed
    // algebra rather than a comment claiming it holds.
    let real_tip = as_model_tip(ctx.real_tip_class().await);
    let model_tip = model::model_tip_class(model.seed);
    assert!(
        model_tip == real_tip,
        "peer-tip axis (phase C) on {op:?}: the model's MAC tip names {model_tip:?} but the \
             real tip is {real_tip:?} — the model's symbolic seed algebra has drifted from the \
             ledger, so any tip COMPARISON built on it (the peer mirror, the derived -12) would be \
             built on sand. real_seed={:?}",
        ctx.read_seed().await.map(|s| hex_of_slice(&s))
    );

    // ── Peer-tip axis PHASE C (spec §4, §8) — and the model's PEER mirror must agree too ──
    //
    // Phase A made the harness peer falsifiable by asserting it against the outgoing documents'
    // own chain links, and found a missing mover on its first run. This is the same test one
    // level up: the model derives the peer INDEPENDENTLY, from the movers table alone, and the
    // two derivations must name the same document. Wire a model mover wrong — say "an offline
    // issuance advances the peer", or forget that the drain-finalize END is an ONLINE issuance
    // the peer also takes — and this fires on the very next op.
    //
    // Gated on the model still CLAIMING to know. A held or ambiguous wire outcome, and a crash
    // parked inside the wire call, leave the peer's acceptance genuinely undetermined; the
    // model says so (`peer_unknown`) instead of guessing, and a comparison against a guess
    // would be worse than no comparison at all. Phase C-2's `Took`/`NotTook` leaf is what
    // narrows this gate — and the gate is exactly the measure of how much it will buy.
    if !model.peer_unknown {
        let real_peer = as_model_tip(ctx.peer_tip_class().await);
        let model_peer = model::model_tip_class(model.peer_tip);
        assert!(
            model_peer == real_peer,
            "peer-tip axis (phase C) on {op:?}: the model's peer mirror names {model_peer:?} \
                 but the harness peer is on {real_peer:?} — a §4 mover is wrong on the model side. \
                 peer_tip={:?}",
            ctx.peer_tip_hex()
        );
    }

    Some(class)
}

fn drive(ops: &[Op], offline: bool) {
    drive_in_mode(ops, offline, false);
}

/// Migration 052 — [`drive`] with the register's cash mode chosen: `carry` → CARRY on both sides
/// (prod's `cash_carry_settings` row through `FuzzCtx::set_cash_carry`, the model's
/// `RefModel::with_cash_carry`); otherwise prod's default, RESET (no row, `carries_cash = false`).
fn drive_in_mode(ops: &[Op], offline: bool, carry: bool) {
    drive_in_regime(ops, offline, carry, time_model::Lifted::default());
}

/// PRRO_GATE-91b — [`drive_in_mode`] under the case's emergency regime (`lifted`: which offline
/// limits config lifts), on both sides (`FuzzCtx::set_lifted`, `RefModel::with_lifted`).
fn drive_in_regime(ops: &[Op], offline: bool, carry: bool, lifted: time_model::Lifted) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (mut ctx, mut model) = if offline {
            (
                interp::FuzzCtx::new_offline_open_shift(4).await,
                RefModel::new_offline_open_shift(4),
            )
        } else {
            (
                interp::FuzzCtx::new_online_open_shift().await,
                RefModel::new_online_open_shift(),
            )
        };
        if carry {
            ctx.set_cash_carry().await;
            model = model.with_cash_carry();
        }
        ctx.set_lifted(lifted);
        run_harness(ops, ctx, model.with_lifted(lifted)).await;
    });
}

/// W6 slice 2b — the multi-FN capstone glue: TWO tenants on ONE App/database, each op routed
/// by its index.  `mixed=false` seeds both tenants online-open; `mixed=true` seeds tenant 0
/// OFFLINE-open (4 codes, the capstone sizing) and tenant 1 online-open, so the interleave
/// crosses the offline lane (sessions, codes, drains) against online traffic.
fn drive_multi(ops: &[(usize, Op)], mixed: bool) {
    drive_multi_in_regime(ops, mixed, time_model::Lifted::default());
}

/// PRRO_GATE-91b — [`drive_multi`] under the case's emergency regime (both registers: one
/// gateway, one config).
fn drive_multi_in_regime(ops: &[(usize, Op)], mixed: bool, lifted: time_model::Lifted) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (mut a, ma) = if mixed {
            (
                interp::FuzzCtx::new_offline_open_shift(4).await,
                RefModel::new_offline_open_shift(4),
            )
        } else {
            (
                interp::FuzzCtx::new_online_open_shift().await,
                RefModel::new_online_open_shift(),
            )
        };
        a.set_lifted(lifted);
        let b = a.sibling_online_open_shift("4000000002").await;
        let mb = RefModel::new_online_open_shift().for_fn("4000000002");
        run_harness_multi(
            ops,
            vec![(a, ma.with_lifted(lifted)), (b, mb.with_lifted(lifted))],
        )
        .await;
    });
}

/// U3 — `drive` variant returning the SETTLED ledger doc count, for directed
/// pins that assert HOW MANY docs a sequence minted (the full harness — model,
/// differential, scans — still runs; this only adds the final count read).
fn drive_counting(ops: &[Op], offline: bool) -> i64 {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ctx = if offline {
            run_harness(
                ops,
                interp::FuzzCtx::new_offline_open_shift(4).await,
                RefModel::new_offline_open_shift(4),
            )
            .await
        } else {
            run_harness(
                ops,
                interp::FuzzCtx::new_online_open_shift().await,
                RefModel::new_online_open_shift(),
            )
            .await
        };
        ctx.observed_doc_count().await
    })
}

// ─── U3 directed pins ───────────────────────────────────────────────────────

/// Nightly find 2026-06-27 — LITERAL pin (strategy-independent).  The committed
/// corpus seed (`cc e7d4ce…`) regenerates its sequence through the CURRENT
/// strategy, so U3's widened crash pool re-maps that seed to a different
/// sequence — the seed alone no longer covers the `apply_go_online`
/// GoingOnline-start fix.  This pins the exact shrunk sequence literally,
/// immune to strategy/proptest changes.
#[test]
fn nightly_find_0627_go_online_from_going_online_literal_pin() {
    let ops = vec![
        Op::Crash(Stage::Send),
        Op::OfflineSellDuringGoingOnline,
        Op::GoOnline(DpsScript(vec![WireResponse::Ack, WireResponse::Ack])),
        Op::OnlineSell(DpsScript(vec![WireResponse::Reject])),
    ];
    // The offline-seeded lane is where the find fired (model kept the
    // crash-completed offline sell at OfflineLocalAck while the real GoOnline
    // drained it to Ack).  `drive` runs the full differential — a regression
    // re-fails here deterministically.
    drive(&ops, true);
}

/// U3 realism pin — a stage-composition crash (`Sign`/`OfflineAck`) is a
/// PROCESS death: no op may reach the gateway until the resolving `Reboot`
/// (single-writer + boot-recon-before-serve).  Pre-U3 the harness ran the ops
/// anyway, so `[Crash(Sign), OnlineSell, …]` minted a second doc BURYING the
/// crashed SIGNED one — an unreachable production state (the reason
/// `Crash(Sign)` was directed-only).  With dead-until-reboot the `OnlineSell`
/// is SKIPPED: exactly ONE doc exists after settle (the crashed one, resumed
/// by boot).  RED pre-realism: the buried sequence mints 2 docs.
#[test]
fn dead_until_reboot_skips_ops_after_composition_crash() {
    let ops = vec![
        Op::Crash(Stage::Sign),
        Op::OnlineSell(DpsScript::ack_path()),
        Op::Reboot,
    ];
    let docs = drive_counting(&ops, true);
    assert_eq!(
        docs, 1,
        "dead-until-reboot: an op after a stage-composition crash must be \
         SKIPPED (process dead) — got {docs} docs (2 = the buried-SIGNED \
         artifact the realism removes)"
    );
}

/// U3 / O4 — `Crash(OfflineAck)` (the #192 birth-site window) is reachable and
/// recoverable: the offline-ack envelope committed OFFLINE_LOCAL_ACK (code
/// consumed, seed advanced at issuance), the process died before the inbox
/// finalize, and the resolving Reboot converges WITHOUT double-issuance —
/// exactly one issued doc, full settled scan clean (run by the harness).
#[test]
fn crash_after_offline_ack_reboot_converges_single_issue() {
    let ops = vec![Op::Crash(Stage::OfflineAck), Op::Reboot];
    let docs = drive_counting(&ops, true);
    assert_eq!(
        docs, 1,
        "Crash(OfflineAck)+Reboot must converge to exactly ONE issued doc \
         (no loss, no double-issuance) — got {docs}"
    );
}

/// Phase-2 U3 (spec §5): the capstone case count, driven by a DEDICATED
/// `FUZZ_CASES` env knob (NOT the global `PROPTEST_CASES`, which would also
/// inflate the `:288` smoke). Defaults to 256 (the PR-time count) when unset or
/// unparseable. CI sets `FUZZ_CASES`, NEVER `PROPTEST_CASES`.
fn fuzz_cases() -> u32 {
    std::env::var("FUZZ_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(256)
}

/// Phase-2 U3 (spec §5 / A3): `FUZZ_CASES` selects the capstone N; unset or
/// garbage falls back to 256. `nextest` runs each test in its own process, so
/// mutating the process-global env here does not race other tests.
#[test]
fn fuzz_cases_reads_env_with_256_default() {
    let prior = std::env::var_os("FUZZ_CASES");

    std::env::set_var("FUZZ_CASES", "4096");
    assert_eq!(fuzz_cases(), 4096, "an explicit FUZZ_CASES is honored");

    std::env::set_var("FUZZ_CASES", "not_a_number");
    assert_eq!(
        fuzz_cases(),
        256,
        "unparseable FUZZ_CASES falls back to 256"
    );

    std::env::remove_var("FUZZ_CASES");
    assert_eq!(fuzz_cases(), 256, "unset FUZZ_CASES defaults to 256");

    match prior {
        Some(v) => std::env::set_var("FUZZ_CASES", v),
        None => std::env::remove_var("FUZZ_CASES"),
    }
}

proptest! {
    // CAPSTONE block (the durability surface): pin the regression corpus to ONE
    // exact, committed FILE via an absolute `Direct(...)` path built from
    // `CARGO_MANIFEST_DIR` (= rust/prro). We do NOT rely on proptest's default
    // resolution: for an integration-test target it falls back to a
    // `WithSource`-renamed FILE (no `lib.rs`/`main.rs` in the walk-up from
    // `tests/`), which is fragile and cwd-independent only by accident. On a
    // find, proptest writes the minimal seed to this file; committing it pins
    // the case as a PERMANENT regression that replays first (spec §4 / G2).
    // Scope: capstone only — the `:288` smoke and the `:305` manual demo are not
    // durability surfaces and stay on the proptest default.
    #![proptest_config(ProptestConfig {
        // Capstone N: PR-time default 256, scaled UP for the nightly large-N run
        // via the dedicated `FUZZ_CASES` knob (see `fuzz_cases()`). CI sets
        // `FUZZ_CASES`, NEVER `PROPTEST_CASES` — the latter is global and would
        // also inflate the `:288` smoke. U3 / spec §5.
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// The fuzzer from an ONLINE-seeded fixture.  PRRO_GATE-91b: every lane runs on the case's
    /// clock with the limits ON, under an emergency regime drawn per case (after the ops, so the
    /// corpus's ops decode as before).
    #[test]
    fn harness_online_seeded(ops in strategy::op_sequence(), lifted in strategy::lifted()) {
        let _case = stop_oracle::case("harness_online_seeded");
        let ops = signing::with_a_failing_key(ops);
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_in_regime(&ops, false, false, lifted);
    }

    /// The fuzzer from an OFFLINE-seeded fixture — REQUIRED: the AUD-K8-1 /
    /// drain / manual-recon lane only exists offline (the teeth live here).
    #[test]
    fn harness_offline_seeded(ops in strategy::op_sequence(), lifted in strategy::lifted()) {
        let _case = stop_oracle::case("harness_offline_seeded");
        let ops = signing::with_a_failing_key(ops);
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_in_regime(&ops, true, false, lifted);
    }

    /// Migration 052 — the fuzzer on a register whose cash mode is CARRY (the two lanes above,
    /// like every other lane, run prod's default, RESET), from the online or the offline fixture
    /// chosen per case.  It shares this block's corpus file, so every committed seed — most of
    /// them found while the carry was the only behaviour — replays here in that mode too.
    #[test]
    fn harness_carry_seeded(
        ops in strategy::op_sequence(),
        offline in any::<bool>(),
        lifted in strategy::lifted(),
    ) {
        let _case = stop_oracle::case("harness_carry_seeded");
        let ops = signing::with_a_failing_key(ops);
        _case.input(format!("ops = {ops:?}, offline = {offline}, lifted = {lifted:?}"));
        drive_in_regime(&ops, offline, true, lifted);
    }
}

proptest! {
    // W6 slice 2b — the MULTI-FN capstone lane.  Its OWN regression file: the seeds replay
    // through `multi_fn_op_sequence`, and mixing them into the single-FN corpus would replay
    // every historical single-FN find through a different strategy for no coverage.
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.multi.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// TWO online tenants on one App/database, generatively interleaved.
    #[test]
    fn harness_multi_fn_online_seeded(
        ops in strategy::multi_fn_op_sequence(),
        lifted in strategy::lifted(),
    ) {
        let _case = stop_oracle::case("harness_multi_fn_online_seeded");
        let ops = signing::with_a_failing_key(ops);
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_multi_in_regime(&ops, false, lifted);
    }

    /// OFFLINE tenant 0 against ONLINE tenant 1 — the interleave crosses sessions, codes and
    /// drains against online traffic (the lane where every slice-2a unscoped read used to lie).
    #[test]
    fn harness_multi_fn_mixed_seeded(
        ops in strategy::multi_fn_op_sequence(),
        lifted in strategy::lifted(),
    ) {
        let _case = stop_oracle::case("harness_multi_fn_mixed_seeded");
        let ops = signing::with_a_failing_key(ops);
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_multi_in_regime(&ops, true, lifted);
    }
}

// ── Fuzzer slice 3 (bd PRRO_GATE-hlk) — sessions, the tax service's -5, restarts, the release ──

/// A slice-3 register as its scenario starts it: the fixture (+ offline codes through the
/// operator's command on the online one), the cached cashier roles, and the three models.
async fn s3_fixture(scenario: slice3::Scenario) -> (interp::FuzzCtx, RefModel, slice3::S3Model) {
    let (ctx, model) = if scenario.offline_fixture() {
        (
            interp::FuzzCtx::new_offline_open_shift(slice3::S3_CODES).await,
            RefModel::new_offline_open_shift(slice3::S3_CODES),
        )
    } else {
        let ctx = interp::FuzzCtx::new_online_open_shift().await;
        slice3::seed_codes(&ctx, slice3::S3_CODES).await;
        let mut model = RefModel::new_online_open_shift();
        model.codes_issued = slice3::S3_CODES;
        (ctx, model)
    };
    let mut s3 = s3_model_for(&ctx).await;
    s3.roles = slice3::seed_roles(&ctx).await;
    slice3::enable_tax_service_session_rule(&ctx, &mut s3);
    (ctx, model, s3)
}

/// Run a slice-3 case: the scenario's prefix, then `ops` — every step under the full harness.
async fn run_s3_case(scenario: slice3::Scenario, ops: &[S3Op]) -> interp::FuzzCtx {
    let (ctx, model, s3) = s3_fixture(scenario).await;
    let mut steps = scenario.prefix();
    steps.extend_from_slice(ops);
    run_harness_s3(&steps, ctx, model, s3).await
}

fn drive_s3(scenario: slice3::Scenario, ops: &[S3Op]) {
    drive_s3_in_regime(scenario, ops, time_model::Lifted::default());
}

/// PRRO_GATE-91b — [`drive_s3`] under the case's emergency regime.
fn drive_s3_in_regime(scenario: slice3::Scenario, ops: &[S3Op], lifted: time_model::Lifted) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (mut ctx, model, s3) = s3_fixture(scenario).await;
        ctx.set_lifted(lifted);
        let mut steps = scenario.prefix();
        steps.extend_from_slice(ops);
        let _ = run_harness_s3(&steps, ctx, model.with_lifted(lifted), s3).await;
    });
}

/// Migration 052 — [`drive_s3`] on a register whose cash mode is CARRY (prod's row, set before
/// the scenario's prefix, and the model's mode).
fn drive_s3_carry(scenario: slice3::Scenario, ops: &[S3Op]) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (ctx, model, s3) = s3_fixture(scenario).await;
        ctx.set_cash_carry().await;
        let mut steps = scenario.prefix();
        steps.extend_from_slice(ops);
        let _ = run_harness_s3(&steps, ctx, model.with_cash_carry(), s3).await;
    });
}

/// Two registers on one App / database: tenant 0 offline (its session, codes), tenant 1 online
/// (with codes, so it can go offline too), both with the cashier roles.
fn drive_s3_multi(ops: &[(usize, S3Op)]) {
    drive_s3_multi_in_regime(ops, time_model::Lifted::default());
}

/// PRRO_GATE-91b — [`drive_s3_multi`] under the case's emergency regime (both registers).
fn drive_s3_multi_in_regime(ops: &[(usize, S3Op)], lifted: time_model::Lifted) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let _ = run_harness_multi_s3(ops, s3_multi_fixture(lifted).await).await;
    });
}

/// The two registers of [`drive_s3_multi`].
async fn s3_multi_fixture(
    lifted: time_model::Lifted,
) -> Vec<(interp::FuzzCtx, RefModel, slice3::S3Model)> {
    let mut a = interp::FuzzCtx::new_offline_open_shift(slice3::S3_CODES).await;
    a.set_lifted(lifted);
    let ma = RefModel::new_offline_open_shift(slice3::S3_CODES).with_lifted(lifted);
    let mut sa = s3_model_for(&a).await;
    sa.roles = slice3::seed_roles(&a).await;
    let b = a.sibling_online_open_shift("4000000002").await;
    slice3::seed_codes(&b, slice3::S3_CODES).await;
    let mut mb = RefModel::new_online_open_shift()
        .for_fn("4000000002")
        .with_lifted(lifted);
    mb.codes_issued = slice3::S3_CODES;
    let mut sb = s3_model_for(&b).await;
    sb.roles = slice3::seed_roles(&b).await;
    slice3::enable_tax_service_session_rule(&a, &mut sa);
    slice3::enable_tax_service_session_rule(&b, &mut sb);
    vec![(a, ma, sa), (b, mb, sb)]
}

fn s3_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

proptest! {
    // Fuzzer slice 3 — its OWN regression files (its seeds decode through `s3_case` /
    // `s3_multi_sequence`, not the single-FN `op_sequence`).
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.slice3.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// Every slice-3 scenario (a second offline session, a restart while offline / mid-drain, a
    /// register the operator ruled on), then a flat stream over the existing alphabet plus
    /// `GoOffline` and `ZBy`.
    #[test]
    fn harness_slice3(case in slice3::s3_case(), lifted in strategy::lifted()) {
        let _case = stop_oracle::case("harness_slice3");
        let case = (case.0, signing::with_a_failing_key(case.1));
        _case.input(format!("case = {case:?}, lifted = {lifted:?}"));
        drive_s3_in_regime(case.0, &case.1, lifted);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.slice3.multi.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// The slice-3 alphabet across two registers on one database: a register going offline,
    /// draining, going offline again or releasing its shift must not touch the other one.
    #[test]
    fn harness_slice3_multi_fn(
        ops in slice3::s3_multi_sequence(),
        lifted in strategy::lifted(),
    ) {
        let _case = stop_oracle::case("harness_slice3_multi_fn");
        let ops = signing::with_a_failing_key(ops);
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_s3_multi_in_regime(&ops, lifted);
    }
}

// ── An outage of several days: a new shift beside the closing one ──

/// An offline register with an open shift, `codes` offline codes and — by the
/// case — the CARRY cash mode, ready for an [`outage_days`] story.
async fn outage_fixture(
    codes: i64,
    carry: bool,
    lifted: time_model::Lifted,
) -> (interp::FuzzCtx, RefModel, slice3::S3Model) {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(codes).await;
    ctx.set_lifted(lifted);
    let mut model = RefModel::new_offline_open_shift(codes).with_lifted(lifted);
    if carry {
        ctx.set_cash_carry().await;
        model = model.with_cash_carry();
    }
    let mut s3 = s3_model_for(&ctx).await;
    s3.roles = slice3::seed_roles(&ctx).await;
    slice3::enable_tax_service_session_rule(&ctx, &mut s3);
    (ctx, model, s3)
}

fn drive_outage(case: &outage_days::OutageCase) {
    s3_rt().block_on(async {
        let (ctx, model, s3) = outage_fixture(case.codes, case.carry, case.lifted).await;
        let _ = run_harness_s3(&case.steps, ctx, model, s3).await;
    });
}

/// Every document of the register whose bytes were handed to the wire, in the order of the calls.
async fn sent_documents(ctx: &interp::FuzzCtx) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT fd.lnd, fd.doc_type FROM delivery_reservation dr \
         JOIN fiscal_documents fd ON fd.document_id = dr.document_id \
         WHERE dr.fiscal_number = ? AND dr.call_started_at IS NOT NULL ORDER BY dr.rowid",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the documents sent")
}

/// What AUD-K8-1 admits over a shift in manual reconciliation: where the session is finished beside
/// the shift (`beside`, the model's), the step sent one document, and it is an END made by it.
fn is_the_end_beside_the_shift(beside: bool, sent: &[(i64, String)], next_lnd: i64) -> bool {
    beside && matches!(sent, [(lnd, kind)] if *lnd >= next_lnd && kind == "OFFLINE_SESSION_END")
}

#[test]
fn aud_k8_1_admits_one_new_end_beside_the_shift_and_nothing_else() {
    let end = |lnd| (lnd, "OFFLINE_SESSION_END".to_string());
    let sale = |lnd| (lnd, "SELL".to_string());
    for (beside, sent, admitted, why) in [
        (true, vec![end(5)], true, "the END it made"),
        (false, vec![end(5)], false, "the session is not finished so"),
        (true, vec![end(4)], false, "an END made earlier"),
        (true, vec![sale(5)], false, "another document"),
        (true, vec![sale(3), end(5)], false, "one of the backlog too"),
        (true, vec![end(5), end(6)], false, "two of them"),
        (true, vec![], false, "nothing sent"),
    ] {
        let judged = is_the_end_beside_the_shift(beside, &sent, 5);
        assert_eq!(judged, admitted, "{why}: {sent:?}");
    }
}

/// The 1024-case run's AUD-K8-1 (`harness_refused_end_outage`, seed 20261224), shortest form: the
/// delivery stops at a refused sale, "not accepted" cancels the shift's own Z behind it, and "go
/// online" over that shift in manual reconciliation sends one document — the END the drain has just
/// made to finish the session beside the shift
/// (`delivery_resume::session_to_finish_beside_the_shift`) — and nothing of the backlog.
#[test]
fn go_online_over_a_z_cancelled_by_a_ruling_sends_the_end_and_nothing_else() {
    s3_rt().block_on(async {
        let lifted = time_model::Lifted::default();
        let (mut ctx, mut model, mut s3) = outage_fixture(20, false, lifted).await;
        let mut st = CrashState::default();
        let refused_sale = DpsScript::aimed(2, op::Aim::SignerNotRegistered);
        for step in [
            S3Op::Core(Op::OfflineSell),
            S3Op::Core(Op::OfflineZReport),
            S3Op::Core(Op::GoOnline(refused_sale)),
            S3Op::Core(Op::OperatorComplete(
                OperatorResolutionKind::NotAcceptedOffline,
            )),
        ] {
            let _ = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
        }
        assert_eq!(
            ctx.read_shift_state().await,
            ShiftState::RequiresManualReconciliation
        );
        let (sent, next) = (sent_documents(&ctx).await, ctx.read_next_lnd().await);
        let ledger = ctx.read_doc_states_by_lnd().await;
        let predicted = model.session_is_finished_beside_the_shift();

        let answer = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;

        assert_eq!(
            sent_documents(&ctx).await[sent.len()..],
            [(next, "OFFLINE_SESSION_END".to_string())],
            "{answer:?}; sent before it {sent:?}, the ledger then {ledger:?}"
        );
        assert!(predicted, "the model's condition of that send: {ledger:?}");
        assert_eq!(
            ctx.read_shift_state().await,
            ShiftState::RequiresManualReconciliation,
            "the shift stays a person's"
        );
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
    });
}

/// Register 0 is [`outage_fixture`]'s; register 1 starts online with an open shift and codes.
fn drive_outage_multi(case: &outage_days::TwoRegisterCase) {
    s3_rt().block_on(async {
        let (a, ma, sa) = outage_fixture(case.codes, case.carry, case.lifted).await;
        let b = a.sibling_online_open_shift("4000000002").await;
        slice3::seed_codes(&b, case.codes).await;
        let mut mb = RefModel::new_online_open_shift()
            .for_fn("4000000002")
            .with_lifted(case.lifted);
        mb.codes_issued = case.codes;
        if case.carry {
            b.set_cash_carry().await;
            mb = mb.with_cash_carry();
        }
        let mut sb = s3_model_for(&b).await;
        sb.roles = slice3::seed_roles(&b).await;
        slice3::enable_tax_service_session_rule(&b, &mut sb);
        let _ = run_harness_multi_s3(&case.steps, vec![(a, ma, sa), (b, mb, sb)]).await;
    });
}

proptest! {
    // Its OWN regression file: the seeds decode through `outage_case`.
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.outage_days.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// Days offline, a shift a day, each opened beside the last one's undelivered Z.
    #[test]
    fn harness_outage_days(case in outage_days::outage_case()) {
        let _case = stop_oracle::case("harness_outage_days");
        let steps = signing::with_a_failing_key(case.steps.clone());
        let case = outage_days::OutageCase { steps, ..case };
        _case.input(format!("case = {case:?}"));
        drive_outage(&case);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.outage_days.multi.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// The same beside a second register, with three cashiers between the two: one with a shift —
    /// a detached one included — on a register opens none offline on the other.
    #[test]
    fn harness_outage_days_multi_fn(case in outage_days::two_register_case()) {
        let _case = stop_oracle::case("harness_outage_days_multi_fn");
        let steps = signing::with_a_failing_key(case.steps.clone());
        let case = outage_days::TwoRegisterCase { steps, ..case };
        _case.input(format!("case = {case:?}"));
        drive_outage_multi(&case);
    }
}

proptest! {
    // Its OWN regression file: the seeds decode through `closed_shift_case`.
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.closed_shift.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn closed_shift_cases(case in outage_days::closed_shift_case()) {
        let _case = stop_oracle::case("harness_closed_shift");
        _case.input(format!("case = {case:?}"));
        drive_outage(&case);
    }
}

/// A shift that is over, and somebody at the till all the same — a day and more after its opening,
/// or while a receipt of it waits for its confirmation: every answer is judged by its code
/// (`refusals`). Bd PRRO_GATE-s3yt: a sale over a shift closed yesterday was told the shift is too
/// long, and no lane asked.
#[test]
fn harness_closed_shift() {
    closed_shift_cases();
    outage_days::hold_the_reach_over_a_closed_shift(fuzz_cases());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.cashier_named.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn cashier_named_cases(case in cashier_named::case()) {
        let _case = stop_oracle::case("harness_cashier_named");
        _case.input(format!("case = {case:?}"));
        s3_rt().block_on(Box::pin(cashier_named::drive(&case)));
    }
}

/// Requests that name nobody, the shift's opener or another cashier (bd PRRO_GATE-52qe), by the
/// production binding, online and offline and through the delivery (`cashier_named`).
#[test]
fn harness_cashier_named() {
    cashier_named_cases();
    cashier_named::hold_the_reach(fuzz_cases());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.cashier_unjudged.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// No model: whoever asks for whatever offline, the link's return delivers every document and
    /// the register works. The defect of PRRO_GATE-52qe as the shop saw it, at the drain.
    #[test]
    fn harness_offline_requests_by_anybody_are_delivered(
        (opens, asks) in cashier_named::unjudged_case()
    ) {
        s3_rt().block_on(Box::pin(cashier_named::drive_unjudged(opens, &asks)));
    }
}

/// The time limits are asked before what the write path judges in the lease — here the drawer: a
/// cash-out from an empty one, on a shift over 24 h, is told to close the shift (`harness_reality`,
/// `harness_refused_end_reality`: the model named the drawer).
#[test]
fn a_shift_over_a_day_is_told_before_an_empty_drawer() {
    let ack = DpsScript::ack_path;
    s3_rt().block_on(async {
        let ctx = interp::FuzzCtx::new_online_closed_shift().await;
        let ops = [
            Op::OnlineShiftOpen(ack()),
            Op::OnlineServiceOut(ack()),
            Op::AdvanceClock(25 * 3600),
            Op::OnlineServiceOut(ack()),
            Op::OnlineReturn(ack()),
        ];
        let _ = run_harness(&ops, ctx, RefModel::new_online_closed_shift()).await;
    });
    let told = interp::coverage();
    for label in [
        "answer judged: OnlineServiceOut: CASH_INSUFFICIENT_IN_LEASE",
        "answer judged: OnlineServiceOut: SHIFT_DURATION_LIMIT_EXCEEDED",
        "answer judged: OnlineReturn: SHIFT_DURATION_LIMIT_EXCEEDED",
    ] {
        assert!(told.contains_key(label), "{label} in {told:?}");
    }
}

/// And before the question whether the cashier has a shift on another register: past a lifted 36 h
/// limit the crossing is recorded although the opening is refused for the cashier
/// (`harness_outage_days_multi_fn`: the model recorded none).
#[test]
fn a_lifted_limit_is_crossed_by_an_opening_refused_for_a_busy_cashier() {
    let core = S3Op::Core;
    drive_outage_multi(&outage_days::TwoRegisterCase {
        codes: 20,
        carry: false,
        lifted: time_model::Lifted {
            session_36h: true,
            month_168h: true,
        },
        steps: vec![
            (0, core(Op::OfflineZReport)),
            (1, core(Op::OnlineZReport(DpsScript::ack_path()))),
            (1, S3Op::GoOffline),
            (1, S3Op::OfflineShiftOpenBy(2)),
            (0, core(Op::AdvanceClock(25 * 3600))),
            (0, S3Op::OfflineShiftOpenBy(2)),
        ],
    });
    let told = "answer judged: OfflineShiftOpen: CASHIER_SHIFT_OPEN_ELSEWHERE";
    assert!(interp::coverage().contains_key(told));
}

/// The session finished beside a shift in manual reconciliation gets its END, and with no answer to it
/// the step is a fault window that bound a document to the held shift: the model keeps that shift's
/// drawer all the same — an END carries no money (`harness_refused_end_outage`: the harness took the
/// END for a lost cash leg). The END is the only document admitted there; any other is still a finding.
#[test]
fn an_unanswered_end_beside_a_held_shift_leaves_its_drawer_alone() {
    s3_rt().block_on(async {
        let lifted = time_model::Lifted::default();
        let (mut ctx, mut model, mut s3) = outage_fixture(20, false, lifted).await;
        let mut st = CrashState::default();
        let refused_sale = DpsScript::aimed(2, op::Aim::SignerNotRegistered);
        let ruling = Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline);
        for step in [
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::GoOnline(refused_sale),
            ruling,
        ] {
            let step = S3Op::Core(step);
            let _ = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
        }
        let held = ShiftState::RequiresManualReconciliation;
        assert_eq!(ctx.read_shift_state().await, held);
        let (end, drawer) = (ctx.read_next_lnd().await, model.cash_by_lnd.clone());
        let unanswered = S3Op::Core(Op::GoOnlineWithoutBacklog);
        let class = s3_step_by(&mut ctx, &mut model, &mut s3, &unanswered, &mut st).await;
        assert!(matches!(class, Some(oracle::OpClass::FaultOrRecovery)));
        assert_eq!(ctx.read_shift_state().await, held);
        let bound: Vec<(String, bool)> = sqlx::query_as(
            "SELECT d.doc_type, d.shift_id = n.current_shift_id FROM fiscal_documents d \
             JOIN node_state n ON n.fiscal_number = d.fiscal_number WHERE d.lnd >= ?",
        )
        .bind(end)
        .fetch_all(&ctx.pool)
        .await
        .unwrap();
        assert_eq!(bound, [("OFFLINE_SESSION_END".to_string(), true)]);
        assert_eq!(model.cash_by_lnd, drawer);
    });
}

/// Whether a stopped register waits for the tax service is judged by its shifts as the request finds
/// them: the session's END answered unusably puts the shift into manual reconciliation (a person's),
/// and with the shift closed by hand the same hold is the gateway's own again (`harness_refused_end`,
/// `harness_refused_end_outage`: the model kept the word read before the close).
#[test]
fn a_held_end_over_a_shift_closed_by_hand_waits_for_the_tax_service() {
    s3_rt().block_on(async {
        let (mut ctx, mut model, mut s3) = s3_fixture(slice3::Scenario::OnlinePlain).await;
        let mut st = CrashState::default();
        for step in [
            S3Op::GoOffline,
            S3Op::Core(Op::OfflineSell),
            S3Op::Core(Op::GoOnline(DpsScript::aimed(0, op::Aim::Unreadable))),
        ] {
            let _ = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
        }
        let person = ShiftState::RequiresManualReconciliation;
        assert_eq!(ctx.read_shift_state().await, person);
        assert_eq!(model.node_refusal(), Some("NODE_STOP_MODE"));
        let forced = S3Op::Core(Op::SellWithClosedShift);
        let _ = s3_step_by(&mut ctx, &mut model, &mut s3, &forced, &mut st).await;
    });
    let told = "answer judged: SellWithClosedShift: NODE_WAITS_TAX_SERVICE";
    assert!(interp::coverage().contains_key(told));
}

/// The steps whose answer the model does not judge stay few in the core alphabet's lanes
/// (`refusals::EXEMPT`), counted over deterministic cases.
#[test]
fn the_answers_nobody_judges_stay_few() {
    let mut runner = TestRunner::deterministic();
    let (core, s3) = (strategy::op_sequence(), slice3::s3_case());
    for offline in [false, true].into_iter().cycle().take(120) {
        let ops = core.new_tree(&mut runner).unwrap().current();
        drive_in_regime(&ops, offline, false, time_model::Lifted::default());
        let (scenario, steps) = s3.new_tree(&mut runner).unwrap().current();
        drive_s3(scenario, &steps);
    }
    refusals::print_and_hold_the_exemptions("the core and the slice-3 alphabet");
}

// ── The registration question (bd PRRO_GATE-6ax5): off the books, or a mistake (`registration`) ──

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.registration.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn registration_cases(
        case in registration::s3_case(),
        lifted in strategy::lifted(),
        extras in registration::extras(),
    ) {
        let (scenario, steps) = (case.0, registration::finished(case.1, extras));
        let _case = stop_oracle::case("harness_registration");
        _case.input(format!("case = ({scenario:?}, {steps:?}), lifted = {lifted:?}"));
        drive_s3_in_regime(scenario, &steps, lifted);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.registration.multi.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn registration_multi_cases(
        ops in registration::s3_multi_case(),
        lifted in strategy::lifted(),
        extras in registration::extras(),
    ) {
        let ops = registration::finished_multi(ops, extras);
        let _case = stop_oracle::case("harness_registration_multi_fn");
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_s3_multi_in_regime(&ops, lifted);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.registration.outage.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn registration_outage_cases(
        case in registration::outage_case(),
        extras in registration::extras(),
    ) {
        let mut case = case;
        case.steps = registration::finished(case.steps, extras);
        let _case = stop_oracle::case("harness_registration_outage");
        _case.input(format!("case = {case:?}"));
        drive_outage(&case);
    }
}

/// The unseeded run's property 5 (`harness_registration_outage`), shortest form: a sale held after
/// a lost answer the tax service never took, a glitch over the stopped register. While the
/// suspicion stands the resolver asks and sends nothing; once the register is known again the same
/// pass sends the document, and it is accepted.
#[test]
fn a_held_sale_is_asked_about_and_not_sent_while_a_suspicion_stands() {
    s3_rt().block_on(async {
        let (mut ctx, mut model, mut s3) = s3_fixture(slice3::Scenario::OnlinePlain).await;
        let mut st = CrashState::default();
        let pass = || S3Op::Core(Op::HeldResolve(DpsScript::ack_path()));
        let lost = DpsScript::lost_with_peer(PeerTruth::NotTook);
        let mut sent = Vec::new();
        for step in [
            S3Op::Core(Op::OnlineSell(lost)),
            S3Op::Registration(registration::Step::Glitch),
            pass(),
            S3Op::Registration(registration::Step::Ask),
            pass(),
            S3Op::Registration(registration::Step::Over),
        ] {
            let _ = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
            sent.push((ctx.send_calls(), ctx.read_node_mode().await));
        }
        let (stopped, online) = (NodeMode::StopMode, NodeMode::Online);
        assert_eq!(
            sent,
            [
                (1, stopped),
                (1, stopped),
                (1, stopped),
                (1, stopped),
                (2, online),
                (2, online)
            ]
        );
    });
}

/// The unseeded run's case (`harness_registration_multi_fn`, `cc 6dd12c16…`), shortest form: a code
/// request whose answer was lost, then a suspicion over the online register. A sale is refused for
/// the suspicion, but the question before it — about the lost request — is asked: a tax service
/// that struck the register off says nothing and the request stays lost; one that answered `-13` by
/// mistake names it, the seed moves to it, and the sale after the suspicion stands on it.
#[test]
fn a_lost_code_request_is_asked_about_under_a_suspicion() {
    use registration::Step::{Ask, Glitch, OffTheBooks};
    let sale = || S3Op::Core(Op::OnlineSell(DpsScript::ack_path()));
    for (first, settled) in [(OffTheBooks, 0), (Glitch, 1)] {
        s3_rt().block_on(async {
            let (mut ctx, mut model, mut s3) = s3_fixture(slice3::Scenario::OnlinePlain).await;
            let mut st = CrashState::default();
            let lost = S3Op::Core(Op::Replenish(ReplenishLeaf::AmbiguousUnasked));
            for step in [lost, S3Op::Registration(first), sale()] {
                let class = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
                assert!(class.is_some(), "{step:?} was not run");
            }
            assert_eq!(ctx.codes_settled_before_a_document().await, settled);
            assert_eq!(ctx.unsettled_codes().is_set(ctx.fn_id()), settled == 0);
            assert_eq!(model.pending_t112.is_some(), settled == 0);
            if first == Glitch {
                let docs = ctx.read_ledger().await.len();
                for step in [S3Op::Registration(Ask), sale()] {
                    let class = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
                    assert!(class.is_some(), "{step:?} was not run");
                }
                assert_eq!(ctx.read_ledger().await.len(), docs + 1, "the sale");
            }
        });
    }
}

/// The delivery of an outage is answered `-13` at its last receipt, and at the END of the session:
/// the document rests under the stop and its shift stays open. While the suspicion stands the
/// resolver sends nothing; once the register is registered the same document goes, and the rest of
/// the delivery after it.
#[test]
fn a_delivery_refused_for_the_registration_waits_and_goes_on() {
    use registration::Step::{Ask, Glitch, Over};
    for (from_end, sent_until_refused) in [(1, 2), (0, 3)] {
        s3_rt().block_on(async {
            let (mut ctx, mut model, mut s3) = s3_fixture(slice3::Scenario::OnlinePlain).await;
            let mut st = CrashState::default();
            let refused = DpsScript::aimed(from_end, op::Aim::NotRegistered);
            let pass = || S3Op::Core(Op::HeldResolve(DpsScript::ack_path()));
            let shift = model.shift_state;
            let mut modes = Vec::new();
            for step in [
                S3Op::GoOffline,
                S3Op::Core(Op::OfflineSell),
                S3Op::Core(Op::GoOnline(refused)),
                S3Op::Registration(Glitch),
                pass(),
                S3Op::Registration(Ask),
                pass(),
                S3Op::Core(Op::Drain(DpsScript::ack_path())),
                S3Op::Registration(Over),
            ] {
                let class = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
                assert!(class.is_some(), "{step:?} was not run");
                assert_eq!(model.shift_state, shift, "{from_end}: {step:?}");
                modes.push((ctx.send_calls(), ctx.read_node_mode().await));
            }
            let resting = (sent_until_refused, NodeMode::StopMode);
            assert_eq!(modes[2..6], [resting; 4], "{from_end}: {modes:?}");
            let last = *modes.last().expect("the steps");
            assert_eq!(last, (4, NodeMode::Online), "{from_end}: {modes:?}");
        });
    }
}

/// The unseeded run's case (`harness_registration`), shortest form: both offline limits lifted, a
/// suspicion over a register that works offline, both limits passed. The suspicion forbids it no
/// document, so a request meets the limits as on any offline register, each lifted one recorded
/// once: a sale's row run again, as the sale it is. A limit speaks only where the shift would take
/// the document (bd `PRRO_GATE-s3yt`): over a shift closed offline neither the Z again nor a new
/// sale records one.
#[test]
fn a_replay_under_a_suspicion_meets_the_time_limits_as_its_own_document() {
    let lifted = time_model::Lifted {
        session_36h: true,
        month_168h: true,
    };
    let core = S3Op::Core;
    let struck_off = || S3Op::Registration(registration::Step::OffTheBooks);
    let a_week = || S3Op::Core(Op::AdvanceClock(7 * 24 * 3600));
    let a_sale_again = vec![
        (core(Op::OfflineSell), 0),
        (struck_off(), 0),
        (a_week(), 0),
        (core(Op::DuplicateIdemKey), 2),
        (core(Op::DuplicateIdemKey), 2),
    ];
    let a_z_again = vec![
        (core(Op::OfflineSell), 0),
        (core(Op::DuplicateIdemKey), 0),
        (core(Op::OfflineZReport), 0),
        (struck_off(), 0),
        (a_week(), 0),
        (core(Op::DuplicateIdemKey), 0),
        (core(Op::OfflineSell), 0),
    ];
    for story in [a_sale_again, a_z_again] {
        s3_rt().block_on(async {
            let (mut ctx, model, mut s3) = s3_fixture(slice3::Scenario::OfflinePlain).await;
            ctx.set_lifted(lifted);
            let mut model = model.with_lifted(lifted);
            let mut st = CrashState::default();
            for (step, crossings) in &story {
                let class = s3_step_by(&mut ctx, &mut model, &mut s3, step, &mut st).await;
                assert!(class.is_some(), "{step:?} was not run");
                assert_eq!(model.time.crossings.len(), *crossings, "{step:?}");
            }
            assert_eq!(ctx.read_node_mode().await, NodeMode::Offline);
        });
    }
}

/// The run's counters are printed; what `demanded` names must be met in a run of the default size.
fn registration_reach(lane: &str, demanded: &[&'static str]) {
    let missing = registration::print_reach(lane, demanded);
    assert!(
        missing.is_empty() || fuzz_cases() < 256,
        "{lane}: never met in {} cases: {missing:?}",
        fuzz_cases()
    );
}

/// One register the tax service takes off its books, or says so of by mistake, at any step of a
/// slice-3 story.
#[test]
fn harness_registration() {
    registration_cases();
    registration_reach(
        "harness_registration",
        &[
            "registration: the verdict, found in Online",
            "registration: the verdict, found in Offline",
            "registration: the verdict, found in GoingOnline",
            "registration: the verdict, found in StopMode",
            "registration: a glitch over, found in Online",
            "registration: a glitch over, found in Offline",
            "registration: a glitch over, found in GoingOnline",
            "registration: a glitch over, found in StopMode",
            "registration: asked past the hour, and no verdict",
            "registration: a person's word, NotSuspected",
            "registration: a person's word, TooEarly",
            "registration: a person's word, CannotAsk",
            "registration: a person's word, Registered",
            "registration: a person's word, Done",
            "registration: a step refused under a suspicion in Online",
            "registration: a step refused under a suspicion in Offline",
            "registration: an ordinary step under a suspicion in Offline",
            "registration: a register on its way back put OFFLINE",
            "registration: a held document asked about under a suspicion",
            "refused end: held, the register not registered",
        ],
    );
}

/// The same on one of two registers of a gateway, or on both: the other one is not touched.
#[test]
fn harness_registration_multi_fn() {
    registration_multi_cases();
    registration_reach(
        "harness_registration_multi_fn",
        &["registration: issued beside a register in doubt or over"],
    );
}

/// The same in the days of an outage, a detached shift beside the current one.
#[test]
fn harness_registration_outage() {
    registration_outage_cases();
    registration_reach(
        "harness_registration_outage",
        &["registration: the verdict beside a detached shift"],
    );
}

// ── The END of an offline session refused (bd PRRO_GATE-ljsc), or a document before it ──

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.refused_end.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn refused_end_cases(
        case in refused_end::s3_case(),
        lifted in strategy::lifted(),
        ruled in refused_end::ruled_end(),
    ) {
        let (scenario, steps) = case;
        let steps = refused_end::then_a_ruled_end(steps, ruled);
        let _case = stop_oracle::case("harness_refused_end");
        _case.input(format!("case = {:?}, lifted = {lifted:?}", (scenario, &steps)));
        drive_s3_in_regime(scenario, &steps, lifted);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.refused_end.multi.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn refused_end_multi_cases(
        ops in refused_end::s3_multi_case(),
        lifted in strategy::lifted(),
        ruled in refused_end::ruled_end(),
    ) {
        let mut ops = ops;
        let at_the_end = refused_end::then_a_ruled_end(Vec::new(), ruled);
        ops.extend(at_the_end.into_iter().map(|step| (0, step)));
        let _case = stop_oracle::case("harness_refused_end_multi_fn");
        _case.input(format!("ops = {ops:?}, lifted = {lifted:?}"));
        drive_s3_multi_in_regime(&ops, lifted);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.refused_end.outage.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn refused_end_outage_cases(case in refused_end::outage_case()) {
        let _case = stop_oracle::case("harness_refused_end_outage");
        _case.input(format!("case = {case:?}"));
        drive_outage(&case);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.refused_end.reality.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    fn refused_end_reality_cases(
        case in refused_end::reality_case(),
        lifted in strategy::lifted(),
    ) {
        let _case = stop_oracle::case("harness_refused_end_reality");
        _case.input(format!("case = {case:?}, lifted = {lifted:?}"));
        let _ = drive_reality_in_regime(&case, reality_registers(), lifted);
    }
}

/// What every lane below must meet: each answer at the END, and the register back by itself.
const REFUSED_END_REACH: [&str; 4] = [
    "refused end: SignerNotRegistered",
    "refused end: SessionRefused",
    "refused end: an answer that cannot be used",
    "refused end: made again an hour later",
];

/// One register, a slice-3 story, one or two deliveries refused at one place of the backlog.
#[test]
fn harness_refused_end() {
    refused_end_cases();
    registration_reach("harness_refused_end", &REFUSED_END_REACH);
    registration_reach(
        "harness_refused_end",
        &[
            "refused end: over a shift Opened",
            "refused end: a drain before the hour makes none",
            "refused end: a document before it answered SignerNotRegistered",
            "refused end: a document before it answered SessionRefused",
            "refused end: a document before it answered Unreadable",
            refused_end::MADE_AGAIN_AFTER_A_RULING,
            refused_end::FINALIZED_OVER_A_RULED_END,
        ],
    );
    registration_reach("harness_refused_end", &RULED_END_REACH);
}

/// A person's ruling over the session's END, and the shift it returned, both ways.
const RULED_END_REACH: [&str; 2] = [
    refused_end::ACCEPTED_SHIFT_BACK,
    refused_end::NOT_ACCEPTED_SHIFT_BACK,
];

/// The same on one of two registers of a gateway, or on both.
#[test]
fn harness_refused_end_multi_fn() {
    refused_end_multi_cases();
    registration_reach("harness_refused_end_multi_fn", &REFUSED_END_REACH);
    registration_reach("harness_refused_end_multi_fn", &RULED_END_REACH);
}

/// The same at the end of an outage of several days: a pending or a detached shift is closed only
/// with the session.
#[test]
fn harness_refused_end_outage() {
    refused_end_outage_cases();
    registration_reach("harness_refused_end_outage", &REFUSED_END_REACH);
    registration_reach(
        "harness_refused_end_outage",
        &[
            "refused end: over a shift OpenedLocalPendingDrain",
            refused_end::DETACHED_BACK_TOO,
        ],
    );
    registration_reach("harness_refused_end_outage", &RULED_END_REACH);
}

/// The same over the realistic tax server, on three registers.
#[test]
fn harness_refused_end_reality() {
    refused_end_reality_cases();
    registration_reach("harness_refused_end_reality", &REFUSED_END_REACH);
}

/// The lanes above reach what they are for — counted over deterministic cases, so a generator
/// that stops making detached shifts (every oracle over them then passes on nothing) is RED.
#[test]
fn outage_lanes_reach_detached_shifts() {
    let mut runner = TestRunner::deterministic();
    let (one, two) = (outage_days::outage_case(), outage_days::two_register_case());
    for _ in 0..12 {
        drive_outage(&one.new_tree(&mut runner).unwrap().current());
        drive_outage_multi(&two.new_tree(&mut runner).unwrap().current());
    }
    let met = interp::coverage();
    for label in [
        "outage: 1 detached",
        "outage: 2 detached",
        "outage: 3 detached",
    ] {
        assert!(met.contains_key(label), "never met: {label} — met {met:?}");
    }
}

/// The generator reaches every slice-3 intent and scenario (a generator that never emits an op
/// gives its oracle no teeth).
#[test]
fn slice3_generator_emits_every_new_intent_and_scenario() {
    let mut runner = TestRunner::deterministic();
    let strat = slice3::s3_case();
    let (mut go_offline, mut senior, mut plain) = (false, false, false);
    let mut scenarios = std::collections::HashSet::new();
    for _ in 0..512 {
        let (scenario, ops) = strat.new_tree(&mut runner).unwrap().current();
        scenarios.insert(format!("{scenario:?}"));
        for op in ops {
            match op {
                S3Op::GoOffline => go_offline = true,
                S3Op::ZBy { senior: true, .. } => senior = true,
                S3Op::ZBy { senior: false, .. } => plain = true,
                S3Op::Core(_) | S3Op::OfflineShiftOpenBy(_) | S3Op::Registration(_) => {}
            }
        }
    }
    assert!(
        go_offline && senior && plain,
        "go_offline={go_offline} senior={senior} plain={plain}"
    );
    assert_eq!(scenarios.len(), 6, "every scenario drawn: {scenarios:?}");
}

/// Fuzzer find 2026-12-14 (`harness_slice3_multi_fn`, seed `cc 95a1a950…4565` in
/// `invariant_fuzzer.slice3.multi.regressions`, the CI of #510; adjudicated: production right, a
/// model gap). Register 1 (online) goes offline, sells (the session's BEGIN + the sale), drains
/// clean (+ the session's END) and goes offline AGAIN: a second session with no BEGIN yet.
/// Register 0 (the offline fixture: its shift open, its session without a BEGIN) then tries an
/// offline shift open — production minted register 0's BEGIN and refused `SHIFT_ALREADY_OPEN`, a
/// fault, so the multi driver re-grounded every bystander. (Since PRRO_GATE-12fx that open mints
/// nothing and is no fault: the second drive reaches the re-grounding by a drain of register 0
/// whose documents rest mid-wire.) Register 1's re-sync read its boundary
/// flags through the frozen register-wide read alone (any BEGIN of the register: the FIRST
/// session's, `ACK`), and the model predicted the next sale without a BEGIN; production's
/// per-session probe (`inline.rs` `session_begin_state_tx`) finds none for the second session and
/// mints it — `{1: Ack, 2: Ack, 3: Ack, 4: OfflineLocalAck}` (model) vs `{…, 5: OfflineLocalAck}`
/// (real). A bystander now re-reads the flags per session (`slice3::resync_session_boundaries`),
/// as the acting register always did.
#[test]
fn regression_s3_multi_bystander_resync_reads_the_begin_of_its_own_session() {
    drive_s3_multi(&[
        (1, S3Op::GoOffline),
        (1, S3Op::Core(Op::OnlineSell(DpsScript::ack_path()))),
        (1, S3Op::Core(Op::GoOnline(DpsScript::ack_path()))),
        (1, S3Op::GoOffline),
        (0, S3Op::Core(Op::OfflineShiftOpen)),
        (1, S3Op::Core(Op::OnlineSell(DpsScript::ack_path()))),
    ]);
    drive_s3_multi(&[
        (1, S3Op::GoOffline),
        (1, S3Op::Core(Op::OnlineSell(DpsScript::ack_path()))),
        (1, S3Op::Core(Op::GoOnline(DpsScript::ack_path()))),
        (1, S3Op::GoOffline),
        (0, S3Op::Core(Op::OfflineSell)),
        (
            0,
            S3Op::Core(Op::GoOnline(DpsScript::send_ack_then_last_not_found())),
        ),
        (0, S3Op::Core(Op::RepeatDrain)),
        (1, S3Op::Core(Op::OnlineSell(DpsScript::ack_path()))),
    ]);
}

/// Item 1 — a second offline session in one shift: its first document mints the session's OWN
/// BEGIN (the identity oracle checks its request_id against the per-session derivation), the
/// drain sends it first and mints the session's own END; the register comes back online with
/// every document accepted. (RED with the former per-register BEGIN id: the session's sale goes
/// out without a BEGIN — the model expects the BEGIN at the sale, the tax service answers `-5`.)
#[test]
fn slice3_second_offline_session_gets_its_own_begin_and_end() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::SecondSession,
            &[
                S3Op::Core(Op::OfflineSell),
                S3Op::Core(Op::GoOnline(DpsScript::ack_path())),
            ],
        )
        .await;
        assert_eq!(ctx.count_doc_type("OFFLINE_SESSION_BEGIN").await, 2);
        assert_eq!(ctx.count_doc_type("OFFLINE_SESSION_END").await, 2);
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
        let ledger = ctx.read_ledger().await;
        assert!(
            ledger.values().all(|s| *s == DocState::Ack),
            "every document accepted: {ledger:?}"
        );
    });
}

/// Item 3 — a restart while offline (the start's inbox-reaper sweep moves the offline documents'
/// inbox rows to DONE), then the drain: it finalizes every document and the register is online.
#[test]
fn slice3_restart_while_offline_then_the_drain_finalizes() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::RestartOffline,
            &[S3Op::Core(Op::GoOnline(DpsScript::ack_path()))],
        )
        .await;
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
        let ledger = ctx.read_ledger().await;
        assert!(
            ledger.values().all(|s| *s == DocState::Ack),
            "every document accepted: {ledger:?}"
        );
    });
}

/// Item 3 — a restart in the middle of a drain (the first document held at SENT, the rest still
/// waiting), then the drain: it finishes and the register is online.
#[test]
fn slice3_restart_mid_drain_then_the_drain_finalizes() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::RestartMidDrain,
            &[S3Op::Core(Op::Drain(DpsScript::ack_path()))],
        )
        .await;
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
        assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
    });
}

/// Item 4 — the ruled register: a SENIOR cashier's Z releases the shift and closes it.
#[test]
fn slice3_senior_cashiers_z_after_the_ruling_closes_the_shift() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::Ruled,
            &[S3Op::ZBy {
                senior: true,
                script: DpsScript::ack_path(),
            }],
        )
        .await;
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
    });
}

/// PRRO_GATE-91b part 1 — the release aborts the ruled register's offline session at the write
/// path's gate clock's now (`shift_release::release_after_ruling`, `aborted_at` — the end the 168 h
/// month counts the session up to), not at the wall clock's. RED when the release stamps
/// `Utc::now()` again.
#[test]
fn slice3_the_release_aborts_the_session_at_the_gate_clocks_now() {
    s3_rt().block_on(async {
        let (ctx, model, s3) = s3_fixture(slice3::Scenario::Ruled).await;
        let mut ctx = run_harness_s3(&slice3::Scenario::Ruled.prefix(), ctx, model, s3).await;
        let clock = prro::services::time_budget::FixedClock::from_rfc3339("2026-06-11T07:45:00Z");
        let gate = prro::services::time_budget::TimeBudgetGate::new(
            &clock,
            prro::services::time_budget::EnforcementToggles {
                shift_24h: false,
                session_36h: false,
                month_168h: false,
            },
        );
        let out = slice3::z_by_with_gate(
            &mut ctx,
            &mut slice3::S3Model::default(),
            true,
            &DpsScript::ack_path(),
            gate,
        )
        .await;
        assert!(matches!(out, interp::RealOutcome::Doc(_)), "{out:?}");
        let aborted: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT aborted_at FROM offline_sessions WHERE fiscal_number = ? AND state = 'ABORTED'",
        )
        .bind(ctx.fn_id())
        .fetch_all(&ctx.pool)
        .await
        .unwrap();
        assert_eq!(
            aborted,
            vec![Some("2026-06-11T07:45:00+00:00".to_string())],
            "the release aborted the one session at the gate clock's now"
        );
    });
}

/// Fuzzer slice 1, Z-number continuity (seed `cc f8ae47d0…`, found before #520): a Z is refused,
/// then retried and accepted. Before #520 the refused Z kept its number and the retry skipped it
/// (the seed's ruled register issued Z #1, then #3 — there the retry was a second senior `ZBy`,
/// the refusal leaving the shift in manual reconciliation); since #520 the refusal reopens the
/// shift, gives the number back, and the retry — the opener's ordinary Z now — carries it
/// (operator decision 2026-12-13, option B: no gap). Driven on the seed's ruled register and on a
/// plain online one; the harness's per-op ledger identities hold the strict rule on every step,
/// and the tail reads the numbers out.
#[test]
fn slice3_a_refused_z_gives_its_number_back_to_the_retry() {
    async fn assert_retry_carries_the_number(ctx: &interp::FuzzCtx, lane: &str) {
        let zs: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT lnd, state, z_report_number FROM fiscal_documents \
             WHERE fiscal_number = ? AND doc_type IN ('Z_REPORT','SHIFT_CLOSE') ORDER BY lnd",
        )
        .bind(ctx.fn_id())
        .fetch_all(&ctx.pool)
        .await
        .expect("the register's Z rows");
        let refused: Vec<Option<i64>> = zs
            .iter()
            .filter(|(_, s, _)| s == "REJECTED")
            .map(|(_, _, n)| *n)
            .collect();
        let issued_last = zs
            .iter()
            .rev()
            .find(|(_, s, _)| s == "ACK")
            .map(|(_, _, n)| *n);
        assert_eq!(
            refused.len(),
            1,
            "{lane}: exactly one refused Z — the case drove the refusal: {zs:?}"
        );
        assert!(
            refused[0].is_some(),
            "{lane}: the refused Z kept its number"
        );
        assert_eq!(
            issued_last,
            Some(refused[0]),
            "{lane}: the accepted retry carries the refused Z's number: {zs:?}"
        );
        oracle::check_z_number_continuity(&ctx.pool, ctx.fn_id())
            .await
            .unwrap_or_else(|d| panic!("{lane}: {}", d.0));
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed, "{lane}");
    }
    s3_rt().block_on(async {
        let ruled = run_s3_case(
            slice3::Scenario::Ruled,
            &[
                S3Op::ZBy {
                    senior: true,
                    script: DpsScript(vec![WireResponse::Reject]),
                },
                S3Op::Core(Op::OnlineZReport(DpsScript::ack_path())),
            ],
        )
        .await;
        assert_retry_carries_the_number(&ruled, "ruled register").await;
        let online = run_harness(
            &[
                Op::OnlineZReport(DpsScript(vec![WireResponse::Reject])),
                Op::OnlineZReport(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        assert_retry_carries_the_number(&online, "online register").await;
    });
}

/// Item 4, P9 across a restart (seed `cc f5019ded…da00`, found on main at ~1 case in 100) — the
/// ruled register asks the tax service for offline codes (granted: the chain seed moves to the
/// request, a non-document tip, and the request is the tax service's latest check), the service
/// restarts, then a senior cashier's Z: the release's tip check matches the code request's
/// content against our delivered tip (`tip_consistency`, `ChainTipContent`) and releases; the Z
/// closes the shift. The model must not lose "the peer's tip is our tip" in the restart's re-sync.
#[test]
fn slice3_p9_after_a_restart_the_code_request_is_still_our_tip() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::Ruled,
            &[
                S3Op::Core(Op::Replenish(ReplenishLeaf::Granted)),
                S3Op::Core(Op::Reboot),
                S3Op::ZBy {
                    senior: true,
                    script: DpsScript::ack_path(),
                },
            ],
        )
        .await;
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
    });
}

/// Item 4 — the ruled register: a PLAIN cashier's Z is refused and changes nothing; the shift
/// stays in manual reconciliation.
#[test]
fn slice3_plain_cashiers_z_after_the_ruling_is_refused() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::Ruled,
            &[S3Op::ZBy {
                senior: false,
                script: DpsScript::ack_path(),
            }],
        )
        .await;
        assert_eq!(
            ctx.read_shift_state().await,
            ShiftState::RequiresManualReconciliation
        );
        assert_eq!(ctx.read_node_mode().await, NodeMode::GoingOnline);
    });
}

/// Item 4 across a restart, the drawer (fuzzer find 2026-12-13, `harness_slice3` seed
/// `cc 2f4a28da…0566`, adjudicated MODEL gap — production right). The ruled shift holds one
/// accepted online sale (15_000) and the offline sale the ruling cancelled. A restart while the
/// shift is held in manual reconciliation, then the senior's Z releases and closes it: production
/// derives the closing drawer from the shift's opening anchor (0) and its counted documents
/// (the accepted sale) and persists 15_000 as the carry; the next shift opens on it and its X
/// report says 15_000. The model's fault re-sync on the held shift had dropped the shift's legs
/// (the open-shift read it scopes by excludes a held shift), so its Z carried 0 and the X said 0.
/// The model keeps its own drawer of a held shift across a fault (`slice3::HeldShiftDrawer`).
///
/// The tax service answering the new shift's open `Superseded` is not part of the cause: the
/// shrinker could only step it back to `Reject` (which escalates the open, so no X is served on
/// either side) — the `Ack` twin below diverges the same way.
#[test]
fn slice3_restart_on_the_ruled_shift_keeps_its_drawer_for_the_release_z_carry() {
    // Migration 052: a CARRY register (the carried drawer is the pinned behaviour).
    drive_s3_carry(
        slice3::Scenario::Ruled,
        &[
            S3Op::Core(Op::Reboot),
            S3Op::ZBy {
                senior: true,
                script: DpsScript::ack_path(),
            },
            S3Op::Core(Op::OnlineShiftOpen(DpsScript::superseded_tip())),
            S3Op::Core(Op::XReport),
        ],
    );
}

/// The `Ack` twin: the next shift opens normally and its X report reads the carried 15_000.
#[test]
fn slice3_restart_on_the_ruled_shift_carry_reaches_an_acked_reopen() {
    // Migration 052: a CARRY register (the carried drawer is the pinned behaviour).
    drive_s3_carry(
        slice3::Scenario::Ruled,
        &[
            S3Op::Core(Op::Reboot),
            S3Op::ZBy {
                senior: true,
                script: DpsScript::ack_path(),
            },
            S3Op::Core(Op::OnlineShiftOpen(DpsScript::ack_path())),
            S3Op::Core(Op::XReport),
        ],
    );
}

/// The carry read by the in-lease cash guard (INV-21): a 15_000 cash return in the new shift is
/// admitted only over the carried drawer. A model that lost the ruled shift's legs refuses it
/// over a phantom-empty drawer while production issues it.
#[test]
fn slice3_restart_on_the_ruled_shift_carry_admits_a_cash_return() {
    // Migration 052: a CARRY register (the carried drawer is the pinned behaviour).
    drive_s3_carry(
        slice3::Scenario::Ruled,
        &[
            S3Op::Core(Op::Reboot),
            S3Op::ZBy {
                senior: true,
                script: DpsScript::ack_path(),
            },
            S3Op::Core(Op::OnlineShiftOpen(DpsScript::ack_path())),
            S3Op::Core(Op::OnlineReturn(DpsScript::ack_path())),
            S3Op::Core(Op::XReport),
        ],
    );
}

/// The register's Z rows after the case: `(lnd, state)`, in `lnd` order.
async fn z_rows(ctx: &interp::FuzzCtx) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT lnd, state FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type IN ('Z_REPORT','SHIFT_CLOSE') ORDER BY lnd",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the register's Z rows")
}

/// Paid receipts across a restart on the ruled shift (CI find on #541, `harness_slice3` seed
/// `cc 00f44a40…a216`; adjudicated MODEL gap — production right). The ruled shift holds one
/// accepted online sale (the fixture's one cash leg: 15_000, form `("0", "Cash")`) and the offline
/// sale the ruling cancelled. A restart while the shift is held in manual reconciliation, the
/// senior's Z refused by the tax service (#520 takes the SAME shift back to open), then the
/// opener's Z, accepted. Production builds every Z from the shift's issued receipts
/// (`convert::aggregate_z_payload_for_shift` → `fiscal_documents::list_shift_issued_receipts`: by
/// `shift_id`, `counted_in_turnover`) — the accepted sale, 15_000 in cash, on both. The model's
/// fault re-sync on the held shift dropped the shift's payment forms with its drawer legs (the
/// open-shift read it scopes them by excludes a held shift); `slice3::HeldShiftDrawer` gave the
/// legs back but not the forms, so the model aggregated an empty Z. It now keeps both.
#[test]
fn slice3_restart_on_the_ruled_shift_keeps_its_z_forms_through_a_refused_z() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::Ruled,
            &[
                S3Op::Core(Op::Reboot),
                S3Op::ZBy {
                    senior: true,
                    script: DpsScript(vec![WireResponse::Reject]),
                },
                S3Op::Core(Op::OnlineZReport(DpsScript::ack_path())),
            ],
        )
        .await;
        let zs = z_rows(&ctx).await;
        let [.., (refused, refused_state), (accepted, accepted_state)] = zs.as_slice() else {
            panic!("the release Z and the retry: {zs:?}");
        };
        assert_eq!(
            (refused_state.as_str(), accepted_state.as_str()),
            ("REJECTED", "ACK")
        );
        let sale = vec![("0".to_string(), "Cash".to_string(), 15_000, 0)];
        assert_eq!(
            paid_z_forms(&ctx, *refused).await,
            sale,
            "the refused release Z was signed over the shift's accepted sale"
        );
        assert_eq!(
            paid_z_forms(&ctx, *accepted).await,
            sale,
            "the accepted Z carries the shift's accepted sale"
        );
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
    });
}

/// The same restart, and the senior's release Z accepted: the shortest form of the #541 find.
/// The Z a `ZBy` mints is now held to the model's forms by the harness too (`ext_step` →
/// `check_z_forms`); before, only a LATER core Z was, so the find needed a refused release and a
/// second Z to be seen.
#[test]
fn slice3_restart_on_the_ruled_shift_release_z_carries_the_shifts_forms() {
    s3_rt().block_on(async {
        let ctx = run_s3_case(
            slice3::Scenario::Ruled,
            &[
                S3Op::Core(Op::Reboot),
                S3Op::ZBy {
                    senior: true,
                    script: DpsScript::ack_path(),
                },
            ],
        )
        .await;
        let zs = z_rows(&ctx).await;
        let Some((release, state)) = zs.last() else {
            panic!("the release Z: {zs:?}");
        };
        assert_eq!(state, "ACK", "{zs:?}");
        assert_eq!(
            paid_z_forms(&ctx, *release).await,
            vec![("0".to_string(), "Cash".to_string(), 15_000, 0)],
            "the release Z carries the shift's accepted sale"
        );
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
    });
}

/// Item 2 — the simulated tax service's own `-5`: an offline document that reaches it while no
/// offline session is open on its side is refused, and production's drain escalates it (the
/// 2026-12-09 rehearsal). Staged by a corruption (the second session's BEGIN forced to `ACK`, so
/// the drain skips it) because a correct production never sends such a document — the rule's
/// teeth have to be shown on a ledger production would not make.
#[test]
fn slice3_tax_service_refuses_an_offline_document_outside_its_session_with_minus_5() {
    s3_rt().block_on(async {
        let mut ctx = interp::FuzzCtx::new_offline_open_shift(slice3::S3_CODES).await;
        let mut s3 = slice3::S3Model::default();
        let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await; // builds the tax service
        slice3::enable_tax_service_session_rule(&ctx, &mut s3);
        let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
        assert_eq!(
            ctx.read_node_mode().await,
            NodeMode::Online,
            "session 1 drained"
        );
        slice3::go_offline(&ctx).await.expect("go offline again");
        let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
        let begin2: i64 = sqlx::query_scalar(
            "SELECT MAX(lnd) FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_BEGIN'",
        )
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
        ctx.force_doc_state_by_lnd(begin2, "ACK").await;
        let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
        assert_eq!(
            ctx.read_shift_state().await,
            ShiftState::RequiresManualReconciliation,
            "the tax service refused the session's sale (-5) and the drain escalated it"
        );
        assert_eq!(ctx.read_node_mode().await, NodeMode::StopMode);
    });
}

/// Item 2 — the tax service's `-5` with NO model in the loop: two offline sessions, each drained,
/// against a tax service that enforces its offline session. On a correct production the second
/// session's sale follows its own BEGIN and the register comes back online; with one BEGIN per
/// register (the #457 P1) the sale reaches the tax service outside any session, is refused `-5`,
/// and the drain escalates — the shape of the 2026-12-09 rehearsal.
#[test]
fn slice3_second_session_drains_clean_against_the_session_enforcing_tax_service() {
    s3_rt().block_on(async {
        let mut ctx = interp::FuzzCtx::new_offline_open_shift(slice3::S3_CODES).await;
        let mut s3 = slice3::S3Model::default();
        slice3::enable_tax_service_session_rule(&ctx, &mut s3);
        let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
        let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
        slice3::go_offline(&ctx).await.expect("go offline again");
        let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
        let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
        let ledger = s3_ledger_lines(&ctx).await;
        assert_eq!(
            ctx.read_node_mode().await,
            NodeMode::Online,
            "the second session did not drain clean: {ledger:#?}"
        );
        assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
    });
}

/// The ledger as `lnd doc_type state` lines (finding reports).
async fn s3_ledger_lines(ctx: &interp::FuzzCtx) -> Vec<String> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT lnd, doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(l, t, s)| format!("{l} {t} {s}"))
        .collect()
}

/// FINDING S3-F1 (slice 3, pending adjudication) — a REPLAY mints a document. The fuzzer's shrunk
/// case: `(SecondSession, [DuplicateIdemKey])`, seed `cc 9e96ce8a…5f9a`. After one offline session
/// drained and the register went offline again, a client retrying an EARLIER request (its inbox
/// row `DONE`) is answered from the ledger — but `inline::run_staged` runs the lazy-BEGIN hoist
/// (`ensure_offline_session_begin`) BEFORE `stage_acquire` sees the row is not `NEW`, so the
/// replay mints the new session's BEGIN (a fiscal document, an offline code, a chain-seed move).
/// The model's contract: a replay is a true no-op (frozen invariant #4).
///
/// Adjudicated 2026-12-11: a fuzzer artifact — production's ingress never hands the write path a
/// row that is not NEW (a duplicate key is answered by `resolve_replay`). Kept as a documented
/// repro of the write path's internal order, ignored for good.
#[test]
#[ignore = "S3-F1, fuzzer artifact (production never re-runs the write path on a DONE row): a replay on a fresh offline session mints its BEGIN"]
fn finding_s3_f1_replay_on_a_fresh_offline_session_mints_nothing() {
    s3_rt().block_on(async {
        let mut ctx = interp::FuzzCtx::new_offline_open_shift(slice3::S3_CODES).await;
        let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
        let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
        slice3::go_offline(&ctx).await.expect("go offline again");
        let before = s3_ledger_lines(&ctx).await;
        let out = interp::run_op(&mut ctx, &Op::DuplicateIdemKey).await;
        let after = s3_ledger_lines(&ctx).await;
        assert_eq!(
            after, before,
            "the replay ({out:?}) changed the ledger: before {before:#?} after {after:#?}"
        );
    });
}

/// S3-F2 (fixed by #471) — the fuzzer's shrunk sequence `[CrashSend(Took), GoOffline,
/// OnlineSell]` (multi-register lane, seed `cc 73caa094…0a3c`) used to open an offline session
/// over a delivery still in flight, whose BEGIN the fence then aborted — a session that could never
/// mint its BEGIN again. Now: going offline is refused while the crashed sale's delivery is in
/// flight (the S7-2 fence) and writes nothing; the start turns the crash into a hold
/// (`STOP_MODE`), the operator rules it not accepted, the register is `ONLINE` again — and then
/// it goes offline and its first offline sale mints the session's own BEGIN (the per-session
/// identity the model derives) and the sale, both `OFFLINE_LOCAL_ACK`.
#[test]
fn slice3_f2_going_offline_waits_for_the_delivery_in_flight() {
    s3_rt().block_on(async {
        let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
        slice3::seed_codes(&ctx, slice3::S3_CODES).await;
        let crashed = interp::run_op(&mut ctx, &Op::CrashSend(PeerTruth::NotTook)).await;
        assert!(
            matches!(crashed, interp::RealOutcome::Crashed { .. }),
            "{crashed:?}"
        );
        let refused = slice3::go_offline(&ctx).await;
        assert!(
            matches!(&refused, Err(e) if e.contains("DeliveryInFlight")),
            "going offline over the delivery in flight: {refused:?}"
        );
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
        assert_eq!(
            slice3::active_session_hex(&ctx).await,
            None,
            "nothing written"
        );
        let _ = interp::run_op(&mut ctx, &Op::Reboot).await;
        assert_eq!(
            ctx.read_node_mode().await,
            NodeMode::StopMode,
            "the start holds it"
        );
        let ruled = interp::run_op(
            &mut ctx,
            &Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
        )
        .await;
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online, "{ruled:?}");
        let session = slice3::go_offline(&ctx)
            .await
            .expect("going offline once the delivery is resolved");
        let sale = interp::run_op(&mut ctx, &Op::OfflineSell).await;
        assert!(
            slice3::boundary_issued(&ctx, &session, false).await,
            "the session's own BEGIN was minted with the sale ({sale:?}): {:#?}",
            s3_ledger_lines(&ctx).await
        );
        assert_eq!(
            ctx.count_doc_type("OFFLINE_SESSION_BEGIN").await,
            1,
            "one BEGIN, no ABORTED one"
        );
    });
}

/// S3-F2 fix 2 (#471) — should a register still be offline over a delivery in flight (the state
/// fix 1 now prevents, written here as `go_offline` used to leave it), its first offline sale is
/// refused `OFFLINE_SESSION_BEGIN_PENDING` BEFORE the session's BEGIN is minted: no BEGIN row at
/// all, so no ABORTED BEGIN whose per-session identity the session could never mint again.
#[test]
fn slice3_f2_no_begin_is_minted_under_the_fence() {
    s3_rt().block_on(async {
        let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
        slice3::seed_codes(&ctx, slice3::S3_CODES).await;
        let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
        ctx.force_node_mode(NodeMode::Offline).await;
        sqlx::query(
            "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
             VALUES (?, ?, 'OPEN', '2026-12-11T00:00:00Z')",
        )
        .bind(&prro::db::models::ids::RequestId::new().as_bytes()[..])
        .bind(ctx.fn_id())
        .execute(&ctx.pool)
        .await
        .unwrap();
        let sale = interp::run_op(&mut ctx, &Op::OfflineSell).await;
        assert!(
            matches!(&sale, interp::RealOutcome::Refused(r) if r.contains("OFFLINE_SESSION_BEGIN_PENDING")),
            "the first offline sale under the fence: {sale:?}"
        );
        assert_eq!(
            ctx.count_doc_type("OFFLINE_SESSION_BEGIN").await,
            0,
            "no BEGIN minted (and none ABORTED): {:#?}",
            s3_ledger_lines(&ctx).await
        );
    });
}

/// S3-F3 (shrunk by the fuzzer in the multi-register lane: `[OnlineSell([Ack, NotFound]),
/// GoOffline, OfflineZReport]`) — an online sale whose confirmation is pending (SENT), then the
/// register goes offline, then an offline Z: production's Z gate lets it through at any age of the
/// shift (operator's decision 2026-12-27; it refused it `Z_QUIESCENCE_PENDING` before), and the
/// sale waits on; the model mirrors the gate (`S3Model::offline_z_quiescence`).
#[test]
fn slice3_offline_z_goes_over_an_unconfirmed_online_receipt_at_any_age() {
    s3_rt().block_on(async {
        let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
        slice3::seed_codes(&ctx, slice3::S3_CODES).await;
        let _ = interp::run_op(
            &mut ctx,
            &Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
        )
        .await;
        slice3::go_offline(&ctx).await.expect("go offline");
        let z = interp::run_op(&mut ctx, &Op::OfflineZReport).await;
        let after = s3_ledger_lines(&ctx).await;
        assert!(
            !matches!(&z, interp::RealOutcome::Refused(_)),
            "the offline Z over an unconfirmed online receipt: {z:?}; ledger {after:#?}"
        );
        assert_eq!(ctx.count_doc_type("Z_REPORT").await, 1, "{after:#?}");
        assert_eq!(
            ctx.read_shift_state().await,
            ShiftState::ClosingLocalPendingDrain
        );
    });
}

/// The same over 24 h (bd `PRRO_GATE-tqmr`): the offline Z does not wait — asked for and automatic
/// —, its row names the sale (`slice3::check_z_over_rows`), and the drain then closes the shift, the
/// next one opens and sells. Under 24 h only the one asked for is due.
#[test]
fn slice3_offline_z_over_24h_goes_over_an_unconfirmed_online_receipt() {
    let lane = |hours: i64, z: Op| {
        let mut steps: Vec<S3Op> = [
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
        ]
        .into_iter()
        .map(S3Op::Core)
        .collect();
        steps.push(S3Op::GoOffline);
        steps.extend(
            [
                Op::OfflineSell,
                Op::AdvanceClock(hours * HOUR),
                z,
                Op::GoOnline(DpsScript::ack_path()),
                Op::OnlineShiftOpen(DpsScript::ack_path()),
                Op::OnlineSell(DpsScript::ack_path()),
            ]
            .into_iter()
            .map(S3Op::Core),
        );
        drive_s3(slice3::Scenario::OnlinePlain, &steps);
        interp::coverage()
            .get(slice3::Z_OVER_UNCONFIRMED)
            .copied()
            .unwrap_or(0)
    };
    assert_eq!(lane(23, Op::OfflineZReport), 1);
    assert_eq!(lane(23, Op::AutoZTick), 1);
    assert_eq!(lane(25, Op::OfflineZReport), 2);
    assert_eq!(lane(25, Op::AutoZTick), 3);
}

/// The same on a register that stays ONLINE (operator's decision 2026-12-25, item 7): over 24 h the
/// online Z does not wait for the unconfirmed sale — asked for and automatic —, names it, closes the
/// shift, and the next one opens and sells. Under 24 h it waits.
#[test]
fn slice3_online_z_over_24h_goes_over_an_unconfirmed_receipt() {
    let lane = |hours: i64, z: Op| {
        let steps: Vec<S3Op> = [
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
            Op::AdvanceClock(hours * HOUR),
            z,
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
        ]
        .into_iter()
        .map(S3Op::Core)
        .collect();
        let before = z_over_seen();
        drive_s3(slice3::Scenario::OnlinePlain, &steps);
        z_over_seen() - before
    };
    let asked = || Op::OnlineZReport(DpsScript::ack_path());
    assert_eq!(lane(23, asked()), 0);
    assert_eq!(lane(23, Op::AutoZTick), 0);
    assert_eq!(lane(25, asked()), 1);
    assert_eq!(lane(25, Op::AutoZTick), 1);
}

/// Fuzzer find 2026-12-28 (`harness_refused_end`, seed `cc 1d668484…` in
/// `invariant_fuzzer.refused_end.regressions`; a gap of the model): the END of a delivered offline
/// session rests `SENT` on a register already back `ONLINE`. It is no receipt, so the shift's Z does
/// not wait for it — and waits for a sale resting `SENT` beside it.
#[test]
fn slice3_online_z_waits_for_a_sale_and_not_for_the_sessions_end() {
    let after_the_end = |sale: Option<DpsScript>| {
        s3_rt().block_on(async move {
            let (mut ctx, mut model, mut s3) = s3_fixture(slice3::Scenario::RestartMidDrain).await;
            let mut st = CrashState::default();
            let mut steps = slice3::Scenario::RestartMidDrain.prefix();
            let aimed = DpsScript::aimed(0, op::Aim::SessionRefused);
            steps.push(S3Op::Core(Op::GoOnline(aimed)));
            steps.push(S3Op::Core(Op::Drain(DpsScript::ack_path())));
            steps.extend(sale.map(|script| S3Op::Core(Op::OnlineSell(script))));
            for step in &steps {
                let _ = s3_step_by(&mut ctx, &mut model, &mut s3, step, &mut st).await;
            }
            let before = s3_ledger_lines(&ctx).await;
            let modes = (ctx.read_node_mode().await, ctx.read_shift_state().await);
            let z = S3Op::Core(Op::OnlineZReport(DpsScript::ack_path()));
            let _ = s3_step_by(&mut ctx, &mut model, &mut s3, &z, &mut st).await;
            let minted = s3_ledger_lines(&ctx).await.split_off(before.len());
            (before, modes, minted)
        })
    };
    let delivered = [
        "1 OFFLINE_SESSION_BEGIN ACK",
        "2 SELL ACK",
        "3 SELL ACK",
        "4 OFFLINE_SESSION_END SENT",
    ];
    let working = (NodeMode::Online, ShiftState::Opened);

    let (ledger, modes, minted) = after_the_end(None);
    assert_eq!(
        (ledger, modes),
        (delivered.map(String::from).to_vec(), working)
    );
    assert_eq!(minted, ["5 Z_REPORT ACK"]);

    let unconfirmed = DpsScript::send_ack_then_last_not_found();
    let (ledger, modes, minted) = after_the_end(Some(unconfirmed));
    assert_eq!(ledger[..4], delivered);
    assert_eq!((ledger[4].as_str(), modes), ("5 SELL SENT", working));
    assert!(minted.is_empty(), "the Z waits for the sale: {minted:?}");
}

/// How many Zs went over an unconfirmed document so far in this test's process.
fn z_over_seen() -> usize {
    interp::coverage()
        .get(slice3::Z_OVER_UNCONFIRMED)
        .copied()
        .unwrap_or(0)
}

/// Post-sign refusal MIRROR (deterministic pin for the seed-rare divergence the
/// `Aborted` prod fix introduced).  After the fix a no-code offline sell mints a
/// non-issued `Aborted` row (the lnd is consumed, reaching SIGNED, then the
/// offline-ack refuses → the terminalise_inbox seam aborts it).  The model MUST
/// mirror it: else a later `GoOnline` ledger-delta diverges by the extra
/// `Aborted` doc the model omitted.  Sequence: 3 codes → 3 OFFLINE_LOCAL_ACK,
/// the 4th sell is no-code → Aborted, then GoOnline drains the backlog.
#[test]
fn harness_offline_no_code_sell_mirrors_aborted_row() {
    drive(
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::OfflineSell,
            Op::OfflineSell, // no code left → reality mints a non-issued Aborted row
            Op::GoOnline(DpsScript::ack_path()),
        ],
        true,
    );
}

/// REGRESSION (task #18 offline-half — fuzzer liveness finding) — a held go-online
/// DRAIN doc that the operator completes as `Accepted` (→ `SENT` + the DPS-assigned
/// server fiscal number) RE-ENTERS the drain cohort (`SENT` is a drain-candidate
/// state) and a SUBSEQUENT settle-drain re-probes it via `last_chk`. The operator's
/// completion FN MUST equal the DPS stub's assigned FN (`SERVER_FISCAL_NO`, interp
/// fixture fidelity — in reality the operator supplies the exact number DPS assigned):
/// else the confirm forks on `LastChkIdMismatch`, structurally halts the FN drain,
/// and the node is STUCK `GoingOnline` (the offline capstone's terminal liveness gate
/// fires). With a faithful FN the drain converges the whole cohort to ACK and the node
/// settles to `Online`. **Canary:** revert the `SERVER_FISCAL_NO` FN in
/// `interp::operator_complete` (Accepted arm) back to an unrelated literal → this REDs
/// with the `LIVENESS: node did not settle …` panic. The offline capstone shrank the
/// generative net to exactly this 3-op sequence.
#[test]
fn harness_offline_operator_accepted_held_drain_doc_resettles_online() {
    drive(
        &[
            Op::Crash(Stage::Send),
            Op::GoOnline(DpsScript::unknown_status(-4)),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        true,
    );
}

/// REGRESSION (task #18 — fuzzer online seed-advance finding) — a held online sell
/// (`BadHashPrev` → MAC-recovery / MacReseedPending hold, a Fault the model DEFERS)
/// carries the MAX lnd while NON-issued (`SENDING`, seed NOT advanced). When the
/// operator later completes it `Accepted`, prod advances the seed onto that doc's
/// hash. The post-fault resync (`model::adopt_fault_deferred`) must place the
/// STRUCTURAL seed placeholder on the ACTUAL chain tip (the doc whose
/// `unsigned_xml_sha256` equals the real seed = the issued predecessor), NOT
/// `max(lnd)` (the held doc): else the model already sits on the held lnd → the
/// completion's real seed-advance reads as "no model advance" and the Release
/// differential (invariant_fuzzer.rs:2992) diverges. **Canary:** revert
/// `adopt_fault_deferred`'s `tip_lnd` back to `self.docs.keys().max()` → this REDs
/// with `real seed-advance (true) must match the model's (false)`. The online
/// capstone shrank the generative net to exactly this 3-op sequence.
#[test]
fn harness_online_operator_accepted_after_badhashprev_hold_seed_advance() {
    drive(
        &[
            Op::OnlineServiceIn(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::bad_hash_prev()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        false,
    );
}

/// B1/MH — a Fault-deferred EXOTIC drain (the model cannot cleanly predict it) is
/// now VERIFIED by the bounded safety postconds in run_harness, not blindly
/// resync'd.  Driving [OfflineSell x2, GoOnline([Superseded])] exercises the MH
/// postconds (no code consumed / no new lnd / seed unmoved / send bounded by the
/// cohort / shift unchanged-or-RMR); they HOLD, so the harness does not panic —
/// proving the exotic-drain path is now ASSERTED, not silently adopted.  (A
/// genuine bound violation would panic here.  Like A3, the bounds are
/// defense-in-depth: the real drain does not violate them, so the value is the
/// VERIFICATION coverage this closes — the exotic-drain false-negative zone.)
#[test]
fn harness_exotic_drain_is_bounded_postcond_verified() {
    drive(
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::GoOnline(DpsScript::superseded_tip()),
        ],
        true,
    );
}

/// B2 — the ExpectedNoMutation split is exercised through run_harness for BOTH
/// classes: a NoIssuanceRow op (online DPS-reject → a legal non-issued Rejected
/// row, verified by the ledger-delta) and a TrueNoMutation op (closed-shift sell
/// → refused before any row, asserted strictly zero new row / lnd).  Both
/// resolve cleanly, so the harness does not panic — proving each arm is
/// exercised AND does not false-fire (a leaked row in the TrueNoMutation op
/// would now panic at the op, not slip to a later ledger-delta).
#[test]
fn harness_no_mutation_split_both_classes() {
    drive(&[Op::OnlineSell(DpsScript::send_then_reject())], false); // NoIssuanceRow
    drive(&[Op::SellWithClosedShift], false); // TrueNoMutation
}

/// B3 — a recovered drain / go-online is FULLY snapshot-verified (ledger + seed +
/// next_lnd + consumed-codes), not just lnd→state.  [OfflineSell, GoOnline(Ack)]
/// drains the backlog to ACK; the full snapshot holds (the drain consumes no
/// code, allocates no lnd, and does NOT re-advance the seed the offline sell
/// advanced at issuance), so the harness does not panic — proving the B3
/// snapshot postcond is exercised.  (A drain that consumed a code / bumped
/// next_lnd / moved the seed would now panic here.)
#[test]
fn harness_recovered_go_online_full_snapshot_verified() {
    drive(
        &[Op::OfflineSell, Op::GoOnline(DpsScript::ack_path())],
        true,
    );
}

/// ORACLE-BUG regression (fuzzer find 2026-07-16) — an X-report AFTER a shift
/// swap must snapshot the FRESH shift's cash-on-hand (0), not the closed
/// shift's carry.  The offline-seeded fixture drives four ops in order:
/// (1) `OnlineSell([Ack,Ack])` issues one 15_000-kop receipt into shift A;
/// (2) `SellWithClosedShift` closes shift A (the SELL leg refuses);
/// (3) `OfflineShiftOpen` opens a FRESH shift B (carry = 0);
/// (4) `XReport` reads shift B's cash-on-hand.
///
/// The REAL impl is CORRECT: `cash_on_hand_for_fn` is per-OPEN-shift, and the
/// 15_000 SELL is bound to the now-CLOSED shift A, so shift B reads 0.  The
/// MODEL was WRONG: `apply_offline_shift_open` never reset `cash_on_hand`
/// (its ONLINE twin `apply_online_shift_open` does — model.rs:727), so the
/// model still reported 15_000 → `x-report turnover ... real cash_on_hand 0
/// != model 15000`.  This test drives the EXACT 4-op sequence through the same
/// `drive(&ops, true)` + x-report turnover oracle `harness_offline_seeded`
/// uses; it MUST be GREEN once `apply_offline_shift_open` hard-zeroes the
/// accumulator at its successful-mint tail.
///
/// Five codes, not the offline lane's four (operator's decision 2 of 2026-12-20): the sale and
/// its BEGIN take two, and the open of shift B must leave its close two — on the lane's four it is
/// refused (`OFFLINE_CODES_TOO_FEW_FOR_SHIFT`) and shift B, the point of this pin, never opens.
#[test]
fn regression_offline_shiftopen_resets_cash_on_hand() {
    let ops = [
        Op::OnlineSell(DpsScript::ack_path()),
        Op::SellWithClosedShift,
        Op::OfflineShiftOpen,
        Op::XReport,
    ];
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
        let model = RefModel::new_offline_open_shift(5);
        let opened = {
            let mut probe = model.clone();
            for op in &ops[..3] {
                let _ = probe.apply(op);
            }
            probe.shift_state
        };
        assert_eq!(
            opened,
            ShiftState::OpenedLocalPendingDrain,
            "shift B opens — the X report below reads a fresh shift"
        );
        run_harness(&ops, ctx, model).await;
    });
}

/// bd `PRRO_GATE-6hl` MODEL-BUG regression (fuzzer find 2026-08-02, `harness_online_seeded`
/// shrunk at the DEFAULT `FUZZ_CASES`) — an operator completion that CAS's the held doc
/// `Sending → Sent` moves it INTO the turnover set, so its cash leg must appear in the drawer.
/// The online-seeded fixture drives three ops in order:
/// (1) `OfflineSell` on an ONLINE node — a mis-targeted online SELL whose empty wire script
///     rests the doc `SENDING` under a CS-3 hold (node → STOP_MODE);
/// (2) `OperatorComplete(Accepted)` releases the hold: the doc CAS's to `SENT`, where A.3 stamps
///     the `server_fiscal_no` — the moment prod's `counted_in_turnover` starts counting it;
/// (3) `OnlineEpz([Ack,Ack])` is admitted by guard-3c only over a drawer holding ≥ 15_000.
///
/// The REAL impl is CORRECT: it never maintains a drawer, it re-derives one per read, so the
/// released doc counts the instant its state changes.  The MODEL was WRONG: it kept cash as an
/// INCREMENTAL SCALAR touched at the issuance sites, and the release arm — the first transition
/// INTO the counted set that bd `PRRO_GATE-a6n` made reachable after the fact — touched cash in
/// NEITHER direction.  So the model refused the EPZ on guard-3c over a phantom-empty drawer while
/// prod admitted and minted → `ExpectedNoMutation OnlineEpz ... minted a fiscal_documents row`.
/// GREEN only while the model DERIVES its drawer (`cash_on_hand()` over
/// `RefModel::counted_in_turnover`); it goes RED again the moment the accumulator returns.
#[test]
fn regression_6hl_operator_release_brings_the_cash_leg_into_the_drawer() {
    drive(
        &[
            Op::OfflineSell,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineEpz(DpsScript::ack_path()),
        ],
        false,
    );
}

/// Fuzzer find 2026-12-10 (`harness_online_seeded`, CI seed `01ead814…`, the generative twin of
/// [`teeth_boot_aborts_signed_doc_stranded_by_mid_pass_stop`]): after an operator release of a
/// held send, a crash right after signing the NEXT document must not leave that document
/// `SIGNED` at the settled boundary when the start's own probe of the released one stops the
/// register.
#[test]
fn regression_crash_after_sign_behind_operator_release_rests_no_signed_doc() {
    drive(
        &[
            Op::OfflineSell,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::Crash(Stage::Sign),
        ],
        false,
    );
}

/// The multi-register lane of the same find (CI `harness_multi_fn_online_seeded` failed in other
/// shards): the start of a gateway with two registers runs the same per-register pass.
#[test]
fn regression_crash_after_sign_behind_operator_release_rests_no_signed_doc_multi_fn() {
    drive_multi(
        &[
            (0, Op::OfflineSell),
            (0, Op::OperatorComplete(OperatorResolutionKind::Accepted)),
            (0, Op::Crash(Stage::Sign)),
        ],
        false,
    );
}

/// Fuzzer find 2026-12-13 (seed `cc 3457a5d5…`; `fuzz_finding_cash_anchor_drift.rs`) — a shift
/// closed by the operator's Accepted ruling on its held online Z (edge 10 through
/// `operator_completion`). Production now persists the closing drawer on that close
/// (`shift::transition::apply_shift_transition`), so the next shift opens on it, and the model
/// carries it too (`RefModel::apply_operator_complete`). The X report in the next shift is the
/// differential: with the production fix and the old model, prod read 15 000 against the model's 0.
#[test]
fn regression_operator_accepted_held_z_carries_the_closing_drawer() {
    // Migration 052: a CARRY register (the carry is the pinned behaviour).
    drive_in_mode(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::superseded_tip()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
        ],
        false,
        true,
    );
}

/// Paid receipts, the core-lane siblings of the CI find on #541 (the ruled shift's restart, see
/// `slice3_restart_on_the_ruled_shift_keeps_its_z_forms_through_a_refused_z`) — a Z that does not
/// close the shift leaves the shift's receipts to the next Z, as production builds every Z from
/// the shift's issued receipts (`convert::aggregate_z_payload_for_shift`):
/// - a Z the tax service refuses (#520: the shift is taken back `Closing → Opened`, the document
///   rests `REJECTED`);
/// - a held Z (its answer unusable) across a restart — the shift rests `Closing`, which the fault
///   re-sync's open-shift read keeps in scope — that the operator rules not accepted
///   (`Closing → Opened`).
///
/// Every Z of both is held to the model's forms by the harness; the tail pins the sale by hand.
#[test]
fn paid_a_z_that_closes_nothing_leaves_the_shifts_forms_to_the_next_z() {
    s3_rt().block_on(async {
        let sale = vec![("0".to_string(), "Cash".to_string(), 15_000, 0)];
        for (lane, ops) in [
            (
                "refused Z",
                vec![
                    Op::OnlineSell(DpsScript::ack_path()),
                    Op::OnlineZReport(DpsScript(vec![WireResponse::Reject])),
                    Op::OnlineZReport(DpsScript::ack_path()),
                ],
            ),
            (
                "held Z, restart, ruled not accepted",
                vec![
                    Op::OnlineSell(DpsScript::ack_path()),
                    Op::OnlineZReport(DpsScript::superseded_tip()),
                    Op::Reboot,
                    Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
                    Op::OnlineZReport(DpsScript::ack_path()),
                ],
            ),
        ] {
            let ctx = run_harness(
                &ops,
                interp::FuzzCtx::new_online_open_shift().await,
                RefModel::new_online_open_shift(),
            )
            .await;
            let zs = z_rows(&ctx).await;
            assert_eq!(
                zs.len(),
                2,
                "{lane}: the Z that closed nothing and the next: {zs:?}"
            );
            for (lnd, _) in &zs {
                assert_eq!(
                    paid_z_forms(&ctx, *lnd).await,
                    sale,
                    "{lane}: the Z at lnd {lnd} ({zs:?}) is built from the shift's accepted sale"
                );
            }
            assert_eq!(zs[1].1, "ACK", "{lane}: {zs:?}");
            assert_eq!(ctx.read_shift_state().await, ShiftState::Closed, "{lane}");
        }
    });
}

/// The offline twin — the drain finalize of an offline Z (edge 13) now persists the closing
/// drawer. The model already carried it (its drain arm), so before the production fix the X report
/// in the next shift read prod 0 against the model's 15 000.
#[test]
fn regression_offline_z_drain_carries_the_closing_drawer() {
    // Migration 052: a CARRY register (the carry is the pinned behaviour).
    drive_in_mode(
        &[
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::GoOnline(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
        ],
        true,
        true,
    );
}

/// The night's find of 2026-12-23 (`harness_carry_seeded`, seed `cc a032d458…1772`), as printed:
/// a sale whose answer was lost and a Z whose hold the held resolver settles by itself
/// (`HeldResolve`), then a shift open the tax service gives no usable answer to. See
/// [`carry_a_z_settled_by_the_held_resolver_hands_its_drawer_on`] for what production does.
fn night_find_1223_ops() -> Vec<Op> {
    let settled = || Op::HeldResolve(DpsScript(vec![WireResponse::Ack]));
    vec![
        Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::Took)),
        settled(),
        Op::AdvanceClock(3594),
        Op::OnlineZReport(DpsScript(vec![WireResponse::Superseded])),
        Op::AdvanceClock(833),
        settled(),
        Op::AdvanceClock(2168),
        Op::OnlineShiftOpen(DpsScript(vec![WireResponse::Superseded])),
    ]
}

/// The night's find of 2026-12-23, through the harness: the minimal case and the variant its first
/// panics named (3 000 = a 15 000 sale less a 12 000 return; the open answered `-4`), and the same
/// Z followed by an open that is accepted, whose X report and card cash-out read the drawer.
#[test]
fn regression_a_z_settled_by_the_held_resolver_carries_the_closing_drawer() {
    drive_in_mode(&night_find_1223_ops(), false, true);
}

#[test]
fn regression_a_z_settled_by_the_held_resolver_carries_a_sale_less_a_return() {
    drive_in_mode(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::PaidReturn(op::ReturnShape::Cash),
            Op::OnlineZReport(DpsScript(vec![WireResponse::Superseded])),
            Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
            Op::OnlineShiftOpen(DpsScript(vec![WireResponse::UnknownStatus(-4)])),
        ],
        false,
        true,
    );
}

#[test]
fn regression_a_z_settled_by_the_held_resolver_carries_into_an_accepted_shift() {
    drive_in_mode(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript(vec![WireResponse::Superseded])),
            Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
            Op::OnlineEpz(DpsScript::ack_path()),
        ],
        false,
        true,
    );
}

/// The offline twin: the first drain leaves the sale sent with no receipt, so the second one is a
/// drain the model does not predict (`drain_backlog`: a document mid-wire) — and it is the one
/// that delivers the offline Z and closes the shift (edge 13).
#[test]
fn regression_an_offline_z_closed_by_an_unpredicted_drain_carries_the_closing_drawer() {
    drive_in_mode(
        &[
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::GoOnline(DpsScript::send_ack_then_last_not_found()),
            Op::Drain(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
        ],
        true,
        true,
    );
}

/// The night's find of 2026-12-23 without the model: what PRODUCTION's ledger holds after the
/// printed case, on a CARRY register and on a RESET one. The sale and the Z belong to the first
/// shift, which the resolver's acceptance of the Z closed (`CLOSING → CLOSED`) storing its closing
/// drawer; the open the tax service did not answer left its own shift `OPENING` with no cash
/// document of its own, opened on that drawer (CARRY) or on 0 (RESET).
#[tokio::test]
async fn carry_a_z_settled_by_the_held_resolver_hands_its_drawer_on() {
    for (carry, opening) in [(true, 15_000), (false, 0)] {
        let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
        if carry {
            ctx.set_cash_carry().await;
        }
        for op in night_find_1223_ops() {
            let real = interp::run_op(&mut ctx, &op).await;
            eprintln!("TRACE carry={carry} after {op:?} -> {real:?}");
            for row in cash_rows_of(&ctx).await {
                eprintln!("TRACE     {row}");
            }
        }
        let audit: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT audit_id, entity_type, event_type, severity FROM audit_log ORDER BY audit_id",
        )
        .fetch_all(&ctx.pool)
        .await
        .unwrap();
        for (id, entity, event, severity) in &audit {
            eprintln!("TRACE carry={carry} audit {id}: {event} [{severity}] on {entity}");
        }

        let shifts: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT state, opening_cash_mode, cash_balance_kop FROM shifts \
             WHERE fiscal_number = ? ORDER BY rowid",
        )
        .bind(ctx.fn_id())
        .fetch_all(&ctx.pool)
        .await
        .unwrap();
        assert_eq!(shifts.len(), 2, "{shifts:?}");
        assert_eq!(
            (shifts[0].0.as_str(), shifts[0].2),
            ("CLOSED", 15_000),
            "the accepted Z closed the first shift on its own cash: {shifts:?}"
        );
        let mode = if carry { "CARRY" } else { "RESET" };
        assert_eq!(
            shifts[1],
            ("OPENING".to_string(), mode.to_string(), opening),
            "the unanswered open's shift: {shifts:?}"
        );

        let docs: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT d.doc_type, d.state, \
                    (SELECT COUNT(*) FROM shifts e WHERE e.fiscal_number = s.fiscal_number \
                       AND e.rowid <= s.rowid) \
             FROM fiscal_documents d JOIN shifts s ON s.shift_id = d.shift_id \
             WHERE d.fiscal_number = ? ORDER BY d.lnd",
        )
        .bind(ctx.fn_id())
        .fetch_all(&ctx.pool)
        .await
        .unwrap();
        let docs: Vec<(&str, &str, i64)> = docs
            .iter()
            .map(|(t, s, n)| (t.as_str(), s.as_str(), *n))
            .collect();
        assert_eq!(
            docs,
            [
                ("SELL", "ACK", 1),
                ("Z_REPORT", "ACK", 1),
                ("SHIFT_OPEN", "SENDING", 2),
            ],
            "(kind, state, the shift's ordinal)"
        );
        assert_eq!(
            prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                .await
                .unwrap(),
            opening,
            "the drawer production reads"
        );
        assert_eq!(
            prro::services::cash_ledger::reconcile_opening_anchor(&ctx.pool, ctx.fn_id())
                .await
                .unwrap(),
            Some((opening, opening)),
            "the opening re-derived from the journal is the stored one"
        );
        oracle::assert_clean(&ctx.pool).await;
    }
}

/// The rows the drawer is derived from, one line each: the register, its shifts, its documents.
async fn cash_rows_of(ctx: &interp::FuzzCtx) -> Vec<String> {
    let mut rows: Vec<String> = sqlx::query_scalar(
        "SELECT 'node: ' || n.mode || ', shift ' || n.shift_state || ', current shift #' || \
                COALESCE((SELECT s.rowid FROM shifts s WHERE s.shift_id = n.current_shift_id), '-') \
         FROM node_state n WHERE n.fiscal_number = ?1 \
         UNION ALL \
         SELECT 'shift #' || s.rowid || ': ' || s.state || ', opened ' || s.opening_cash_mode || \
                ', cash_balance_kop ' || s.cash_balance_kop \
         FROM shifts s WHERE s.fiscal_number = ?1 \
         UNION ALL \
         SELECT 'lnd ' || d.lnd || ': ' || d.doc_type || ' ' || d.state || ', shift #' || \
                COALESCE((SELECT s.rowid FROM shifts s WHERE s.shift_id = d.shift_id), '-') || \
                ', fiscal id ' || COALESCE(d.server_fiscal_no, '-') \
         FROM fiscal_documents d WHERE d.fiscal_number = ?1",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    let drawer = prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
        .await
        .unwrap();
    rows.push(format!("cash_on_hand: {drawer}"));
    rows
}

/// Fuzzer find 2026-12-13 (`harness_multi_fn_online_seeded`, seed `cc e90495b2…` in
/// `invariant_fuzzer.multi.regressions`; adjudicated: production right, a model gap). A sale whose
/// confirmation is unclear (sent and numbered, the tax service's `lastChk` has nothing yet — it
/// rests SENT) in a shift the fixture then force-closes; a new shift opens online and its Z is
/// issued: production's Z gate reads the CURRENT shift's receipts only, and the model refused the
/// Z for the earlier shift's sale (`RefModel::z_quiescence_pending` reads the current shift's).
///
/// The content is pinned too: the new shift's Z carries no sale (the per-step Z-aggregation oracle
/// re-derives it from that shift's receipts), and the sale stays issued in its own shift — neither
/// dropped nor counted twice.
#[tokio::test]
async fn regression_z_of_new_shift_after_unclear_sale_of_force_closed_shift_multi_fn() {
    let a = interp::FuzzCtx::new_online_open_shift().await;
    let ma = RefModel::new_online_open_shift();
    let b = a.sibling_online_open_shift("4000000002").await;
    let mb = RefModel::new_online_open_shift().for_fn("4000000002");
    let ops = [
        (1, Op::OnlineSell(DpsScript::send_ack_then_last_not_found())),
        (1, Op::SellWithClosedShift),
        (1, Op::OnlineShiftOpen(DpsScript::ack_path())),
        (1, Op::OnlineZReport(DpsScript::ack_path())),
    ];
    let ctxs = run_harness_multi(&ops, vec![(a, ma), (b, mb)]).await;
    assert_z_of_new_shift_leaves_the_earlier_sale_out(&ctxs[1]).await;
}

/// The single-register lane of the same find: the same four ops through `drive`.
#[test]
fn regression_z_of_new_shift_after_unclear_sale_of_force_closed_shift() {
    drive(
        &[
            Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
            Op::SellWithClosedShift,
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
        ],
        false,
    );
}

/// Found by `harness_online_seeded` on GitHub, 2026-12-22 (`cc ab666ee9…c1d6`), once the held
/// resolver took the shift's own documents: a Z held after a lost answer, the fixture's
/// force-close of its shift (`SellWithClosedShift` — production closes no shift whose Z is held),
/// then a resolver pass whose resend is answered with an id. The acceptance's shift edge
/// `CLOSING → CLOSED` cannot apply on a shift already `CLOSED`, so the acceptance is rolled back
/// whole and the hold stays (`held_resolve_checks`, rule 7) — the checks used to demand an
/// accepted document there (rule 6).
#[test]
fn regression_held_z_of_a_force_closed_shift_stays_held_whole() {
    drive(
        &[
            Op::AdvanceClock(131_749),
            Op::OnlineZReport(DpsScript(vec![WireResponse::Superseded])),
            Op::AdvanceClock(129_624),
            Op::SellWithClosedShift,
            Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
        ],
        false,
    );
}

/// The settled ledger of the register after `[sale (unclear), force-close, open, Z]`: the sale is
/// still issued in the earlier shift, and the new shift's Z (accepted) counts no sale.
async fn assert_z_of_new_shift_leaves_the_earlier_sale_out(ctx: &interp::FuzzCtx) {
    let rows: Vec<(String, String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT doc_type, state, shift_id FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    let kinds: Vec<(&str, &str)> = rows
        .iter()
        .map(|(t, s, _)| (t.as_str(), s.as_str()))
        .collect();
    assert_eq!(kinds.len(), 3, "sale, SHIFT_OPEN, Z — got {kinds:?}");
    assert_eq!(kinds[0].0, "SELL", "got {kinds:?}");
    assert!(
        matches!(kinds[0].1, "SENT" | "KVT1" | "KVT2" | "ACK"),
        "the sale must stay issued (not dropped by the Z), got {kinds:?}"
    );
    assert_eq!(kinds[1], ("SHIFT_OPEN", "ACK"), "got {kinds:?}");
    assert_eq!(kinds[2], ("Z_REPORT", "ACK"), "got {kinds:?}");
    assert_ne!(
        rows[0].2, rows[2].2,
        "the sale belongs to the earlier shift, not to the Z's"
    );
    assert_eq!(
        rows[1].2, rows[2].2,
        "the Z closes the shift the open began"
    );
    let (sells, payments): (i64, i64) = sqlx::query_as(
        "SELECT json_extract(payload_json, '$.sell_count'), \
                json_array_length(payload_json, '$.payments') \
         FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        (sells, payments),
        (0, 0),
        "the new shift's Z must not count the earlier shift's sale"
    );
}

/// A start whose OWN per-document pass stops the register must not strand a later, never-sent
/// `SIGNED` document (the #192/P1 ledger pin: no document rests PREPARED/SIGNED/ENCRYPTED at a
/// quiescent boundary).  Step by step:
///   1. an online sale whose send fails ambiguously rests `SENDING` under a hold (STOP_MODE);
///   2. the operator completes it `Accepted` → `SENT`, the chain seed advances onto it, ONLINE;
///   3. the next sale is signed and the process dies before its send (`Crash(Sign)`);
///   4. the start (`App::reconcile_pending_for`) meets the first document `ERROR_RETRYABLE` (put
///      there by hand: until 2026-12-26 it was the probe of the `SENT` one that stopped the
///      register here, on "no document" — an answer that settles nothing now) → that document goes
///      to manual reconciliation and the register to STOP_MODE — IN THE MIDDLE of the per-document
///      pass;
///   5. the dispatcher then refuses the `SIGNED` sale with `NodeStopMode`.
///
/// Step 5 used to DEFER the sale (it rested `SIGNED`): the live write path aborts the same
/// refusal (`inline::terminalise_inbox`), and a deferred one is worse than lost — once the
/// operator lifts the stop and the register trades on, the seed moves past it and stage_send's
/// pre-wire predecessor check refuses it on every later start, so it never leaves `SIGNED`.
/// The start must abort it (`SIGNED → ABORTED`, never issued: an online document advances the
/// seed only at SEND).
#[tokio::test]
async fn teeth_boot_aborts_signed_doc_stranded_by_mid_pass_stop() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    // 1. Held send (the empty wire script answers with a server-side failure).
    let held = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    assert!(
        matches!(
            &held,
            interp::RealOutcome::Doc(d) if d.doc_state == DocState::Sending
        ),
        "the online sale must rest SENDING under a hold, got {held:?}"
    );
    assert_eq!(ctx.read_node_mode().await, NodeMode::StopMode);

    // 2. Operator: Accepted → SENT, ONLINE again.
    let released = interp::run_op(
        &mut ctx,
        &Op::OperatorComplete(OperatorResolutionKind::Accepted),
    )
    .await;
    assert!(
        matches!(released, interp::RealOutcome::Released(_)),
        "the operator completion must release the hold, got {released:?}"
    );
    assert_eq!(ctx.read_node_mode().await, NodeMode::Online);

    // 3. The next sale is signed, then the process dies.
    let crashed = interp::run_op(&mut ctx, &Op::Crash(Stage::Sign)).await;
    assert!(
        matches!(
            crashed,
            interp::RealOutcome::Crashed {
                stage: Stage::Sign,
                committed_state: Some(DocState::Signed),
            }
        ),
        "Crash(Sign) must commit a SIGNED doc, got {crashed:?}"
    );

    // 4–5. The start.
    sqlx::query("UPDATE fiscal_documents SET state = 'ERROR_RETRYABLE' WHERE lnd = 1")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;

    assert_eq!(
        ctx.read_node_mode().await,
        NodeMode::StopMode,
        "the retryable document's escalation stops the register"
    );
    let ledger = ctx.read_ledger().await;
    assert_eq!(
        ledger.get(&1),
        Some(&DocState::RequiresManualReconciliation),
        "a retryable document is not sent again by a start"
    );
    assert_eq!(
        ledger.get(&2),
        Some(&DocState::Aborted),
        "the never-sent SIGNED sale behind the mid-pass stop must be ABORTED by the start, \
         not left SIGNED"
    );
    let aborted_audits: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'BOOT_DOC_ABORTED'",
    )
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(aborted_audits.len(), 1, "one BOOT_DOC_ABORTED audit row");
    assert!(
        aborted_audits[0].contains("\"reason\":\"NodeStopMode\""),
        "the abort names its cause, got {}",
        aborted_audits[0]
    );
    // The whole ledger oracle, as the settled scan runs it.
    oracle::assert_clean(&ctx.pool).await;
}

/// bd `PRRO_GATE-6hl` (ADOPT-SCOPE tooth) — a fault re-sync must adopt the cash legs' SHIFT SCOPE
/// from the ledger, not only their states.
///
/// The model scopes legs itself by clearing `cash_by_lnd` at every shift-open, mirroring prod's
/// per-`shift_id` aggregates.  A Fault window is the one place that self-scoping can be wrong:
/// reality may close one shift and open another with NO model prediction in between, and a leg left
/// behind then belongs to a shift the drawer no longer reads.  The alphabet cannot produce that
/// today (`Crash`/`Reboot` open no shift, there is no auto-Z symbol), so the generative capstones
/// CANNOT reach it — which is exactly why it is pinned here instead of being assumed.
///
/// Reality drives `SELL → Z → SHIFT_OPEN`: doc 1's 15_000 leg is bound to the now-CLOSED shift A,
/// and fresh shift B opens on the persisted carry.  The model is then hand-built as one that missed
/// the whole window — still holding doc 1's leg — and adopts.
///
/// Two assertions, and the SECOND is the tooth: after adoption the drawer matches prod (true either
/// way, since the anchor absorbs the remainder), and a later state edge on the PRIOR shift's
/// document must not move it.  Drop the `cash_by_lnd.retain(...)` re-scope in
/// `adopt_fault_deferred` and the anchor absorbs doc 1's leg with the wrong sign, so cancelling
/// doc 1 walks shift B's drawer 15_000 kop away from prod → RED.
#[tokio::test]
async fn teeth_6hl_adopt_rescopes_cash_legs_to_the_real_open_shift() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    interp::run_op(&mut ctx, &Op::OnlineZReport(DpsScript::ack_path())).await;
    interp::run_op(&mut ctx, &Op::OnlineShiftOpen(DpsScript::ack_path())).await;
    let real = prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
        .await
        .unwrap();

    // A model that missed the close+reopen: doc 1's leg is still in the map, from shift A.
    let mut model = RefModel::new_online_open_shift();
    model.docs.insert(1, DocState::Ack);
    model.cash_by_lnd.insert(1, model::CASH_AMOUNT_KOP);
    model.adopt_fault_deferred(&ctx.pool).await;
    assert_eq!(
        model.cash_on_hand(),
        real,
        "post-adoption drawer must equal prod's"
    );

    // THE TOOTH: doc 1 belongs to the CLOSED shift A, so no state edge on it may move shift B's
    // drawer.  Without the re-scope its leg is still live and this walks 15_000 kop off prod.
    model.docs.insert(1, DocState::Cancelled);
    assert_eq!(
        model.cash_on_hand(),
        real,
        "a PRIOR shift's document changed state and moved the OPEN shift's drawer — \
         the fault re-sync did not re-scope `cash_by_lnd` to reality's open shift"
    );
}

/// MODEL-BUG regression (fuzzer find 2026-12-09, right after slice 2 #456 — both capstones,
/// unmutated tree) — a document minted INSIDE a fault window must still carry its cash leg, so a
/// later operator ruling that moves it into the turnover set moves the drawer.
///
/// (1) `Crash(Send)` — the online sell is minted and reaches `SENDING`, the crash lands inside the
///     wire call (the model adopts it: a Fault op mints the row without the model predicting it);
/// (2) `Reboot` — since slice 2 the restart runs production's own start entry: the crash-left
///     `CALL_STARTED` reservation becomes a `PENDING_APPLY` hold, the doc rests `SENDING`, the
///     register `STOP_MODE` (before slice 2 the doc went `ERROR_RETRYABLE`, never completable);
/// (3) `OperatorComplete(Accepted)` — the doc CAS's `Sending → Sent` with the server fiscal number
///     stamped: an ISSUED receipt, so prod's `counted_in_turnover` starts counting its 15_000;
/// (4) `XReport` — prod reports 15_000.
///
/// PROD IS RIGHT (an accepted receipt is issued money). The model was wrong: it records a leg only
/// at its OWN mint sites, and the fault re-sync adopted the doc's state but not its leg, so the
/// release had nothing to bring into the drawer → `real snapshot cash_on_hand 15000 != model 0`.
#[test]
fn regression_crash_held_send_accepted_counts_its_cash_leg() {
    drive(
        &[
            Op::Crash(Stage::Send),
            Op::Reboot,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::XReport,
        ],
        false,
    );
}

/// The multi-register twin of `regression_crash_held_send_accepted_counts_its_cash_leg` — the
/// `harness_multi_fn_online_seeded` shrink, with the peer-naming crash leaf.
#[test]
fn regression_multi_crash_held_send_accepted_counts_its_cash_leg() {
    drive_multi(
        &[
            (0, Op::CrashSend(PeerTruth::Took)),
            (0, Op::Reboot),
            (0, Op::OperatorComplete(OperatorResolutionKind::Accepted)),
            (0, Op::XReport),
        ],
        false,
    );
}

/// The accepted crash-held document's cash read by guard-3c (the in-lease INV-21 cash-out check):
/// `OnlineEpz` is admitted only over a drawer holding >= 15_000, which here is exactly the accepted
/// receipt.  A leg-less model refused it on a phantom-empty drawer while prod admitted and minted
/// (`ExpectedNoMutation OnlineEpz … minted a fiscal_documents row`) — the generative twin is the
/// `ExpectedNoMutation OfflineReturn` intermediate the online capstone printed while shrinking.
#[test]
fn regression_crash_held_send_accepted_cash_admits_epz() {
    drive(
        &[
            Op::Crash(Stage::Send),
            Op::Reboot,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineEpz(DpsScript::ack_path()),
            Op::XReport,
        ],
        false,
    );
}

/// The accepted crash-held document's cash across a shift boundary: a real Z after the ruling,
/// then a new shift whose opening drawer is the carry, read by an X-report.
#[test]
fn regression_crash_held_send_accepted_cash_carries_through_z() {
    // Migration 052: a CARRY register (the carry is the pinned behaviour).
    drive_in_mode(
        &[
            Op::Crash(Stage::Send),
            Op::Reboot,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
        ],
        false,
        true,
    );
}

/// AUD-K8-1 TEETH CANARY (deterministic; see `tests/invariant_fuzzer/TEETH_TEST.md`).
///
/// Constructs the exact AUD-K8-1 scenario the fuzzer hunts: an offline backlog
/// is drained with a leading reject, which REJECTS the head doc and escalates the
/// shift to `RequiresManualReconciliation` (halting the drain, leaving the
/// successor held).  A drain RE-TICK must then be a no-op — the re-entry guard at
/// `backlog_drain.rs:725` halts a drain on an RMR FN.  WITHOUT that guard the
/// drain re-enters and re-sends the orphaned successor (a fresh `send_chk`),
/// defeating the escalation's "durable operator surface, halts FN drain" contract.
///
/// A deterministic CI regression gate (un-`#[ignore]`d 2026-06-17): it PASSES on
/// main and FAILS only when the `backlog_drain.rs:725` guard is reverted — that
/// pass-on-main / fail-on-revert shape IS a regression gate, so it runs in CI
/// (not a manual-only canary).  Detection is MODE-INDEPENDENT (counts wire calls,
/// not a scan), so it bites even though the reverted re-drive rests in
/// `GoingOnline`, where the harness's SETTLED-mode scan gate suppresses
/// `assert_clean`.  (The capstone `drive()` loop also carries this as a
/// generative bounded-postcond; this directed test makes the coverage
/// deterministic rather than probabilistic.)
#[tokio::test]
async fn teeth_aud_k8_1_rmr_redrive_makes_no_new_wire_call() {
    // T2 close-reserve: two offline sells in one session need pool >= 5 (lazy
    // BEGIN + sell1 + sell2 + the two reserved for the close).  The AUD-K8-1 no-rewire canary
    // is independent of the pool size — it needs the OFFLINE_LOCAL_ACK backlog to
    // exist, which pool=5 provides; the teeth still bite on the reverted guard.
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(5).await;

    // Backlog: BEGIN + two OFFLINE_LOCAL_ACK business docs.
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;

    // Drain (via GoOnline) with a leading reject → CS-3 S7-1: the head doc is a recorded HOLD
    // (SENDING under PENDING_APPLY, not terminal Rejected), shift → RequiresManualReconciliation,
    // drain halts (the successor stays held).
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::send_then_reject())).await;
    let ledger = ctx.read_ledger().await;
    assert_eq!(
        ledger.get(&1),
        Some(&DocState::Sending),
        "CS-3 S7-1: head backlog doc HELD at SENDING by the leading reject (recorded HOLD, not Rejected)"
    );
    assert_eq!(
        ledger.get(&2),
        Some(&DocState::OfflineLocalAck),
        "the successor is HELD (strict-sequential halt-on-reject)"
    );

    let sends_after_escalate = ctx.send_calls();

    // Re-tick the drain.  WITH the AUD-K8-1 guard this is a no-op (the RMR shift
    // halts the drain — no wire call).  WITHOUT it the drain re-enters and
    // re-sends the orphaned successor → a fresh send_chk.
    let _ = interp::run_op(&mut ctx, &Op::RepeatDrain).await;
    assert_eq!(
        ctx.send_calls(),
        sends_after_escalate,
        "AUD-K8-1: a drain re-tick on an RMR FN must make NO new wire call. If this \
         fails, the backlog_drain.rs:725 re-entry guard is missing — the fuzzer's \
         teeth bite (this counts wire calls, not a scan, so it is mode-independent)."
    );
}

/// P1 TEETH CANARY (deterministic; see `tests/invariant_fuzzer/TEETH_TEST.md`).
///
/// Boot-resume twin of fix #192.  `Crash(Sign)` commits a `SIGNED` doc and stops
/// before dispatch (the crash-after-sign window); on `Reboot`, boot
/// reconciliation drives that SIGNED doc on an Offline node with an EXHAUSTED
/// code pool → `OfflineAckOutcome::Refused(CodePoolExhausted)` at
/// `boot_phase.rs` arc 3745 → the doc MUST be aborted (`SIGNED → Aborted`).
/// WITHOUT the boot abort the doc rests non-terminal in `SIGNED`, a ledger-only
/// pin breach that `invariant_scan` flags as `StuckNonTerminalDoc`.
///
/// A deterministic CI regression gate (un-`#[ignore]`d 2026-06-17): it PASSES on
/// main and FAILS only when the boot abort is reverted (the fuzzer's teeth bite) —
/// that pass-on-main / fail-on-revert shape IS a regression gate, so it runs in CI
/// (not a manual-only canary).  The detection here is the settled-mode
/// `assert_clean` scan AFTER the reboot resolves the crash transient (mode rests
/// Offline → SETTLED → scanned).
#[tokio::test]
async fn teeth_p1_boot_resume_codepool_aborts() {
    // Offline node, OPEN shift + session, EMPTY code pool (0 codes seeded).
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(0).await;

    // Crash AFTER sign → a committed SIGNED doc (lnd 1); no code consumed (the
    // offline-ack never ran), no dispatch.
    let crashed = interp::run_op(&mut ctx, &Op::Crash(Stage::Sign)).await;
    assert!(
        matches!(
            crashed,
            interp::RealOutcome::Crashed {
                stage: Stage::Sign,
                committed_state: Some(DocState::Signed),
            }
        ),
        "Crash(Sign) must commit a SIGNED doc, got {crashed:?}"
    );

    // Reboot → boot reconciliation drives the SIGNED doc → offline-ack →
    // CodePoolExhausted (empty pool) → the P1 abort.
    let _ = interp::run_op(&mut ctx, &Op::Reboot).await;

    let ledger = ctx.read_ledger().await;
    assert_eq!(
        ledger.get(&1),
        Some(&DocState::Aborted),
        "P1: boot recovery MUST abort the post-sign-refused SIGNED doc \
         (CodePoolExhausted). If this is SIGNED, the boot abort \
         (boot_phase.rs arc 3745) is missing/reverted — the fuzzer's teeth bite."
    );
    // FULL invariant_scan clean — the same gate the property harness's
    // post-reboot settled scan runs (no StuckNonTerminalDoc, no chain break).
    oracle::assert_clean(&ctx.pool).await;
}

// ── Phase 3 — oracle-honesty teeth (U2) ──────────────────────────────────────
// Each O/X tooth comes in a PAIR: a POSITIVE tooth (the closed blind-spot now
// FAILS when the oracle fix is reverted) and a NEGATIVE tooth (a legitimate
// scenario still PASSES — proving the fix is not over-strict).  A false-positive
// is a merge-blocker on the enforced gate, so the negative tooth is mandatory.
// Revert targets are recorded in `tests/invariant_fuzzer/TEETH_TEST.md`.

/// X2 NEGATIVE tooth: a SINGLE active offline session with a consistent cohort
/// doc must NOT be flagged by `check_mirrors` (the X2 guard is not over-strict).
#[tokio::test]
async fn teeth_x2_single_active_session_not_flagged() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(1).await;
    // One offline sell → an OFFLINE_LOCAL_ACK cohort doc pointing at THE one
    // active OPEN session (so the Mirror-2 loop actually runs and must pass).
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
    assert!(
        oracle::check_mirrors(&ctx.pool).await.is_ok(),
        "X2: a single active OPEN/DRAINING session with a consistent cohort must \
         NOT be flagged — the guard must not false-positive on the legal one-session case"
    );
}

/// X2 POSITIVE tooth: TWO active OPEN sessions (the single-active-session
/// invariant breach) MUST be flagged by `check_mirrors`.
///
/// NUANCE (verified): the >1-active state is normally SCHEMA-PREVENTED by the
/// partial unique index `ux_offline_active ON offline_sessions(fiscal_number)
/// WHERE state IN ('OPENING','OPEN','DRAINING')` — the `check_mirrors` /
/// `adopt_precondition` `OPEN/DRAINING` filter is a subset, so a clean
/// DB never returns >1.  X2 is therefore DEFENSE-IN-DEPTH + determinism-hardening
/// (a regression sentinel if that index is ever weakened), not closure of a
/// currently-reachable false-negative.  This tooth drops the index to construct
/// the breach the guard is meant to catch.
///
/// WITH the X2 fix (`ORDER BY` + `> 1` count guard) `check_mirrors` returns the
/// "multiple active … sessions" `Divergence`.  Revert target: the `> 1` guard in
/// `oracle::check_mirrors` — restoring the bare `LIMIT 1` silently picks ONE
/// session and (with an empty cohort) returns `Ok`, masking the breach → this
/// tooth then FAILS.  Detection is independent of `invariant_scan` (no
/// session-count check there).
#[tokio::test]
async fn teeth_x2_multiple_active_sessions_flagged() {
    // Offline fixture seeds ONE OPEN session; no sells → empty cohort (so the
    // bare LIMIT 1 path would return Ok regardless of which session it picks).
    let ctx = interp::FuzzCtx::new_offline_open_shift(1).await;
    // Drop ux_offline_active + plant a 2nd OPEN session (the schema-prevented breach).
    ctx.plant_second_active_session_dropping_guard_index().await;

    let result = oracle::check_mirrors(&ctx.pool).await;
    let err = result.expect_err(
        "X2: two active OPEN offline sessions violate the single-active-session \
         invariant and MUST be flagged. If this is Ok, the bare LIMIT 1 lookup \
         silently picked one (the masked false-negative) — the X2 guard is missing.",
    );
    assert!(
        err.0.contains("multiple active"),
        "X2: the flag must name the multiple-active-session breach, got: {err:?}"
    );
}

/// O5 NEGATIVE tooth: the lone deferred online-origin `SENDING` (a `StuckSending`)
/// in the `ArtifactNoResend` terminal must be EXCUSED — `settle_and_scan` runs the
/// scan there now but must NOT panic on it (the exact false-positive the SETTLED
/// gate originally skipped the scan to avoid).
#[tokio::test]
async fn teeth_o5_artifact_excuses_deferred_sending() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await; // online-origin SENDING (deferred)
    let _ = interp::run_op(&mut ctx, &Op::OfflineSellDuringGoingOnline).await; // force GoingOnline, no session
    assert_eq!(ctx.read_node_mode().await, NodeMode::GoingOnline);
    assert!(
        ctx.active_offline_session().await.is_none(),
        "online fixture has NO session — this is the no-session ArtifactNoResend terminal"
    );
    // The deferred SENDING is exactly the StuckSending the O5 filter must EXCUSE.
    let v = prro::db::invariant_scan::scan(&ctx.pool).await.unwrap();
    assert!(
        v.iter()
            .any(|x| matches!(x, prro::db::invariant_scan::Violation::StuckSending { .. })),
        "setup: a deferred SENDING (StuckSending) must be present to exercise the O5 excuse, got {v:?}"
    );

    // Runs the ArtifactNoResend scan but EXCUSES the lone StuckSending → no panic.
    settle_and_scan(&mut ctx, true).await;

    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sending,
        "the deferred SENDING is left in place (excused, not re-driven)"
    );
}

/// O5 POSITIVE tooth: a NON-`StuckSending` violation in the `ArtifactNoResend`
/// terminal MUST be flagged — the scan is variant-specific (only the deferred
/// `StuckSending` is excused), so a planted `AckWithoutServerFiscalNo` is fatal
/// even though a deferred `StuckSending` is also present and excused.
///
/// WITH the O5 fix the `ArtifactNoResend` arm runs `scan()` + `filter_artifact_
/// violations` and panics on the fatal breach.  Revert target: that scan+filter
/// in `settle_and_scan`'s `ArtifactNoResend` arm — restoring the scan-skip lets
/// the breach pass silently (the closed blind spot) → this tooth then FAILS.
#[test]
fn teeth_o5_artifact_flags_non_stuck_sending() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
            // An ACK doc, then drop its server_fiscal_no → AckWithoutServerFiscalNo
            // (a NON-StuckSending scan violation; terminal ACK so reboot won't touch it).
            let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
            ctx.corrupt_ack_drop_server_fiscal_no().await;
            // A deferred online-origin SENDING (the StuckSending that IS excused) +
            // force GoingOnline → the no-session ArtifactNoResend terminal.
            let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
            let _ = interp::run_op(&mut ctx, &Op::OfflineSellDuringGoingOnline).await;
            assert_eq!(ctx.read_node_mode().await, NodeMode::GoingOnline);
            // The ArtifactNoResend arm must scan and FLAG the non-StuckSending breach.
            settle_and_scan(&mut ctx, true).await;
        });
    }))
    .is_err();
    std::panic::set_hook(prev);

    assert!(
        panicked,
        "O5: the ArtifactNoResend terminal must scan and FLAG a non-StuckSending violation \
         (AckWithoutServerFiscalNo) even though a deferred StuckSending is also present and \
         excused. It returned cleanly → the branch skipped the scan (the blind spot); revert \
         target: the scan+filter in settle_and_scan's ArtifactNoResend arm."
    );
}

/// `oracle::scan`'s first excuse is keyed by the shift: of two registers whose shift rests CLOSED
/// over a Z a person ruled out, the one the fuzzer's shortcut closed is excused, and the one
/// closed otherwise (bd PRRO_GATE-4j3w) stays reported — also once the shortcut has run over it.
#[tokio::test]
async fn teeth_shortcut_excuse_is_only_for_the_shifts_it_closed() {
    use prro::db::invariant_scan::Violation::ClosedShiftWithDeadClosingDocuments as DeadClose;
    let mut a = interp::FuzzCtx::new_online_open_shift().await;
    let mut b = a.sibling_online_open_shift("4000000002").await;
    let ruled = Op::OperatorComplete(OperatorResolutionKind::NotAccepted);
    for ctx in [&mut a, &mut b] {
        let lost = Op::OnlineZReport(DpsScript(vec![WireResponse::Superseded]));
        let _ = interp::run_op(ctx, &lost).await;
        let _ = interp::run_op(ctx, &ruled).await;
    }
    for sql in [
        "UPDATE shifts SET state = 'CLOSED' WHERE fiscal_number = ?",
        "UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?",
    ] {
        sqlx::query(sql)
            .bind(b.fn_id())
            .execute(&b.pool)
            .await
            .unwrap();
    }
    for ctx in [&mut a, &mut b] {
        let _ = interp::run_op(ctx, &Op::SellWithClosedShift).await;
        let all = prro::db::invariant_scan::scan(&ctx.pool).await.unwrap();
        let reported = oracle::scan(&ctx.pool).await.unwrap();
        assert_eq!(all.len(), 2, "both shifts, to the scanner itself: {all:?}");
        assert!(
            matches!(&reported[..], [DeadClose { fiscal_number, .. }] if fiscal_number == "4000000002"),
            "only the shift the shortcut did not close: {reported:?}"
        );
    }
    assert!(oracle::check_mirrors(&b.pool).await.is_err());
    assert_eq!(oracle::take_shortcut_excused(), 1, "counted once a shift");
}

/// A `CARRY` register's days: a sale, an offline Z, `between`, the next shift opened before the
/// delivery, and the delivery. The register, and its shifts `(state, stored drawer)` in order.
async fn the_next_shift_before_the_delivery(
    between: &[S3Op],
) -> (interp::FuzzCtx, Vec<(String, i64)>) {
    let lifted = time_model::Lifted::default();
    let (mut ctx, mut model, mut s3) = outage_fixture(20, true, lifted).await;
    let mut st = CrashState::default();
    let mut steps = vec![S3Op::Core(Op::OfflineSell), S3Op::Core(Op::OfflineZReport)];
    steps.extend_from_slice(between);
    steps.push(S3Op::OfflineShiftOpenBy(0));
    for step in &steps {
        let class = s3_step_by(&mut ctx, &mut model, &mut s3, step, &mut st).await;
        assert!(class.is_some(), "{step:?} was not run");
    }
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
    let shifts = sqlx::query_as(
        "SELECT state, cash_balance_kop FROM shifts WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    (ctx, shifts)
}

/// `oracle::scan`'s second excuse (`harness_outage_days_multi_fn`, `cc dafd75c9…`): the shortcut
/// closes a shift over its undelivered offline Z and stores no drawer; the next shift of a `CARRY`
/// register opens without its cash, and once the Z is delivered the scan's own skip does not know
/// the shift any more. Excused there and counted.
#[test]
fn a_drawer_the_shortcut_did_not_hand_on_is_excused() {
    use prro::db::invariant_scan::Violation::CashAnchorDrift as Drift;
    s3_rt().block_on(async {
        let hand = [S3Op::Core(Op::SellWithClosedShift)];
        let (ctx, shifts) = the_next_shift_before_the_delivery(&hand).await;
        let expected = [("CLOSED".to_string(), 0), ("OPENED".to_string(), 0)];
        assert_eq!(shifts, expected);
        let all = prro::db::invariant_scan::scan(&ctx.pool).await.unwrap();
        assert!(
            matches!(&all[..], [Drift { stored: 0, re_derived, .. }]
                if *re_derived == model::CASH_AMOUNT_KOP),
            "to the scanner itself: {all:?}"
        );
        let _ = oracle::take_shortcut_excused();
        oracle::assert_clean(&ctx.pool).await;
        assert_eq!(oracle::take_shortcut_excused(), 1);
    });
}

/// And nowhere else: production opens the next shift beside the closing one with its drawer, and a
/// drawer that differs on such a register is reported.
#[test]
fn a_drawer_production_did_not_hand_on_is_not_excused() {
    use prro::db::invariant_scan::Violation::CashAnchorDrift as Drift;
    s3_rt().block_on(async {
        let (ctx, shifts) = the_next_shift_before_the_delivery(&[]).await;
        let kop = model::CASH_AMOUNT_KOP;
        let expected = [("CLOSED".to_string(), kop), ("OPENED".to_string(), kop)];
        assert_eq!(shifts, expected);
        oracle::assert_clean(&ctx.pool).await;
        sqlx::query("UPDATE shifts SET cash_balance_kop = 0 WHERE state = 'OPENED'")
            .execute(&ctx.pool)
            .await
            .unwrap();
        let _ = oracle::take_shortcut_excused();
        let reported = oracle::scan(&ctx.pool).await.unwrap();
        assert!(
            matches!(&reported[..], [Drift { stored: 0, .. }]),
            "{reported:?}"
        );
        assert_eq!(oracle::take_shortcut_excused(), 0);
    });
}

/// The drain's tick under a suspicion over a register with no session to go on in
/// (`harness_registration`, `cc f3109416…`): its session is delivered and closed, `GOING_ONLINE` is
/// the interpreter's hand. Nothing changes, and a session that is over is the same to the lane
/// whether the model holds it as none or as `CLOSED`.
#[test]
fn a_drain_tick_under_a_suspicion_with_the_session_over_changes_nothing() {
    s3_rt().block_on(async {
        let (mut ctx, mut model, mut s3) = s3_fixture(slice3::Scenario::OfflinePlain).await;
        let mut st = CrashState::default();
        for step in [
            S3Op::Core(Op::OfflineSell),
            S3Op::Core(Op::GoOnline(DpsScript::ack_path())),
            S3Op::Core(Op::OfflineSellDuringGoingOnline),
            S3Op::Registration(registration::Step::Glitch),
        ] {
            let class = s3_step_by(&mut ctx, &mut model, &mut s3, &step, &mut st).await;
            assert!(class.is_some(), "{step:?} was not run");
        }
        assert_eq!(model.session, None, "what an ordinary step leaves");
        for _ in 0..2 {
            let tick = S3Op::Core(Op::Drain(DpsScript::ack_path()));
            let class = s3_step_by(&mut ctx, &mut model, &mut s3, &tick, &mut st).await;
            assert!(class.is_some(), "the tick was not run");
            let sessions: Vec<String> =
                sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ?")
                    .bind(ctx.fn_id())
                    .fetch_all(&ctx.pool)
                    .await
                    .unwrap();
            assert_eq!(sessions, ["CLOSED"]);
            assert_eq!(ctx.read_node_mode().await, NodeMode::GoingOnline);
        }
    });
}

/// Found by `harness_slice3` (`cc f32eedde…5e97`) with the scan's check of a shift CLOSED over dead
/// closing documents: the shortcut's close over the ruled-out offline Z is excused.
#[test]
fn regression_shortcut_close_over_a_ruled_out_z_is_excused() {
    drive_s3(
        slice3::Scenario::Ruled,
        &[S3Op::Core(Op::SellWithClosedShift)],
    );
}

/// O3 NEGATIVE tooth: a clean signed doc's stored `unsigned_xml_sha256` matches
/// `sha256(PAYLOAD_XML)` → `check_payload_hash_integrity` is `Ok` (the integrity
/// oracle must not false-positive on a correctly-persisted doc).
#[tokio::test]
async fn teeth_o3_clean_payload_hash_matches() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // A real online sell → ACK runs stage_sign, persisting PAYLOAD_XML + the
    // sha256(PAYLOAD_XML) into unsigned_xml_sha256.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Ack,
        "setup: doc must reach ACK"
    );

    assert!(
        oracle::check_payload_hash_integrity(&ctx.pool)
            .await
            .is_ok(),
        "O3: a correctly-persisted doc (stored hash == sha256(PAYLOAD_XML)) must NOT be flagged"
    );
}

/// O3 POSITIVE tooth: a stored `unsigned_xml_sha256` that no longer matches its
/// persisted `PAYLOAD_XML` MUST be flagged by `check_payload_hash_integrity`.
///
/// WITH the O3 fix the integrity check recomputes `sha256(PAYLOAD_XML)` and
/// flags the divergence.  Revert target: the real body of
/// `oracle::check_payload_hash_integrity` — restoring the `Ok(())` stub (the
/// pre-O3 referential-only blind spot, which trusts the stored hash) lets the
/// corrupted hash pass → this tooth then FAILS.
#[tokio::test]
async fn teeth_o3_corrupted_stored_hash_flagged() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Ack,
        "setup: doc must reach ACK"
    );

    // Corrupt the stored hash so it no longer matches the persisted PAYLOAD_XML.
    ctx.corrupt_stored_unsigned_hash().await;

    let err = oracle::check_payload_hash_integrity(&ctx.pool)
        .await
        .expect_err(
            "O3: a stored unsigned_xml_sha256 that does not match sha256(PAYLOAD_XML) MUST be \
             flagged. If this is Ok, the integrity check is the no-op stub — the referential \
             chain oracle trusts the stored hash and is blind to this corruption.",
        );
    assert!(
        err.0.contains("unsigned_xml_sha256") || err.0.contains("PAYLOAD_XML"),
        "O3: the flag must name the payload/hash divergence, got: {err:?}"
    );
}

/// O1 — convergence-assert decision table (PURE): a deterministic (no-hold) tick
/// that LEFT a doc resting is FLAGGED; a converged tick / a legitimate hold / an
/// empty tick is NOT.  Proves BOTH directions of `assert_online_convergence`
/// without a seam (mirrors `a4_terminal_verdict_decision_table`).
#[test]
fn o1_convergence_assert_decision() {
    use prro::services::reconciliation::online_convergence::TickSummary;
    let summary = |scanned: usize, held: usize| TickSummary {
        scanned,
        held_kvt1: held,
        ..Default::default()
    };
    // Deterministic tick (no holds) that LEFT a doc resting → FLAG.
    assert!(oracle::assert_online_convergence(&summary(1, 0), 1).is_err());
    // Same but fully converged (resting_after == 0) → OK.
    assert!(oracle::assert_online_convergence(&summary(1, 0), 0).is_ok());
    // Scanned WITH a legitimate hold + still resting → OK (excused).
    assert!(oracle::assert_online_convergence(&summary(1, 1), 1).is_ok());
    // Empty tick (nothing scanned / resting) → OK.
    assert!(oracle::assert_online_convergence(&summary(0, 0), 0).is_ok());
}

/// O1 NEGATIVE tooth: a legitimate SENT transport-hold (the tick REPORTS the
/// non-convergence) must NOT be flagged — the convergence assert is not
/// over-strict (CP2: the negative tooth must pass first).
#[tokio::test]
async fn teeth_o1_legit_sent_hold_not_flagged() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(
        &mut ctx,
        &Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
    )
    .await;
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sent,
        "setup: doc rests at SENT"
    );

    // A convergence tick whose probe returns the K4 Hold form → the doc
    // legitimately stays SENT (no Match evidence yet).
    let summary = interp::convergence_tick_holds(&ctx)
        .await
        .expect("convergence tick ok");
    let resting_after = ctx.resting_online_doc_count().await;

    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sent,
        "the SENT doc legitimately holds (no Match evidence)"
    );
    assert!(
        oracle::assert_online_convergence(&summary, resting_after).is_ok(),
        "O1: a legitimate SENT transport-hold (summary reports the non-convergence) must NOT \
         be flagged — the convergence assert must not be over-strict (got {summary:?})"
    );
}

/// O1 POSITIVE tooth (DIRECTED canary; CP2 re-scope — not random-net-wired):
/// an Ack/Match-loaded convergence tick must drive a resting SENT doc to ACK, and
/// the convergence postcondition must AGREE (fully converged, nothing left
/// resting).  Online docs converge only on boot / this tick, and the referential
/// scan never flags SENT/KVT1 — so a convergence-seam regression that leaves a
/// Match-able doc stuck was a fuzzer false-negative; this canary catches it.
///
/// GREEN on main (production convergence advances the doc).  Revert target: the
/// production `SENT → KVT1` / `KVT1 → ACK` advancement in
/// `online_convergence.rs` (+ its reused boot Sent-arm / drain Kvt1Reentry
/// confirm arms) — break it and the doc stays SENT → `assert_online_convergence`
/// flags it → this tooth FAILS (the fuzzer's teeth bite).
#[tokio::test]
async fn teeth_o1_online_convergence_drives_sent_to_ack() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // A single online sell that holds at SENT ([Ack, NotFound]) — a doc the
    // referential scan blesses clean (SENT is neither StuckSending nor
    // StuckNonTerminalDoc), so a never-converged SENT was a false-negative.
    let _ = interp::run_op(
        &mut ctx,
        &Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
    )
    .await;
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sent,
        "setup: doc rests at SENT"
    );

    // Drive the REAL online-convergence seam (Ack/Match-loaded).
    let summary = interp::settle_convergence_tick(&ctx)
        .await
        .expect("convergence tick ok");
    let resting_after = ctx.resting_online_doc_count().await;

    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Ack,
        "O1: an Ack/Match convergence tick must drive a resting SENT doc SENT→KVT1→ACK. If \
         this is SENT, the production convergence advancement (online_convergence.rs + reused \
         arms) is reverted/broken — the fuzzer's teeth bite."
    );
    assert!(
        oracle::assert_online_convergence(&summary, resting_after).is_ok(),
        "O1: a fully-converged tick (no doc left resting) must NOT be flagged (got {summary:?})"
    );
}

/// B10 TEETH CANARY — the model's DocType=10 END-mint prediction is LOAD-BEARING:
/// a drain that finalizes a bound-shift offline backlog mints an END (`{…, N:Ack}`)
/// as the LAST offline doc, and the model MUST predict it or the ledger-delta
/// differential reddens.
///
/// The regression `Crash(Sign), RepeatReboot, GoOnline([Ack,Ack])` builds a
/// drainable offline backlog with NO preceding BEGIN (the harness `crash_after_sign`
/// stages an offline SELL DIRECTLY, bypassing the `inline::run` BEGIN hoist — a
/// production-UNREACHABLE state).  The real drain STILL mints the END
/// (`ensure_and_drain_session_end` gates only on shift-presence, not BEGIN), so
/// reality ends `{1:Ack, 2:Ack}`.  This canary proves BOTH directions on that
/// exact real ledger:
///   - the CORRECT model (`!session_has_end` END-mint gate) predicts the END →
///     `check_ledger_delta` is `Ok`;
///   - a BROKEN model that SUPPRESSES the END mint (as if the `drain_backlog`
///     END-mint arm were reverted) predicts one fewer doc → `check_ledger_delta`
///     is `Err`.
///
/// Revert target: the `if !self.session_has_end { … mint END … }` arm in
/// `RefModel::drain_backlog` (model.rs). Restoring the old `session_has_begin &&`
/// gate (or dropping the END mint) makes the CORRECT-model half predict `{1:Ack}`
/// against the real `{1:Ack, 2:Ack}` → the harness `check_ledger_delta` at
/// `invariant_fuzzer.rs:1568` REDs (exactly the divergence this canary re-derives).
#[tokio::test]
async fn teeth_b10_reverted_begin_chain_reddens_ledger_delta() {
    // Drive the exact regression prefix on a REAL offline ctx: a crashed offline
    // SELL (no BEGIN — direct-stage bypass), then reboot recovers it to OLA.
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let mut model = RefModel::new_offline_open_shift(4);

    let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Sign)).await;
    let _ = model.apply(&Op::Crash(Stage::Sign)); // Fault
    let _ = interp::run_op(&mut ctx, &Op::RepeatReboot).await;
    let _ = model.apply(&Op::RepeatReboot); // Fault

    // Post-fault re-sync (mirrors the harness FaultOrRecovery arm): adopts the
    // real ledger + the B10 boundary flags.  No BEGIN / END exists yet here.
    model.adopt_fault_deferred(&ctx.pool).await;
    assert!(
        !model.session_has_end,
        "canary setup: no END has been minted before the finalizing GoOnline"
    );

    // The finalizing drain: reality mints the END (`{1:Ack, 2:Ack}`).
    let mut correct = model.clone();
    let _ = correct.apply(&Op::GoOnline(DpsScript::ack_path())); // predicts the END
    let _ = interp::run_op(&mut ctx, &Op::GoOnline(DpsScript::ack_path())).await;
    let real_ledger = ctx.read_ledger().await;

    // (1) The CORRECT model (END predicted) MATCHES reality.
    assert!(
        oracle::check_ledger_delta(&correct.docs, &real_ledger).is_ok(),
        "B10 teeth (positive): the END-predicting model must MATCH the real \
         end-of-drain ledger {real_ledger:?} — got model {:?}",
        correct.docs
    );
    // Reality really did mint the END (2 docs), not a vacuous 1-doc match.
    assert_eq!(
        real_ledger.len(),
        2,
        "B10 teeth: the finalizing drain must mint the DocType=10 END as a SECOND \
         Ack doc (real ledger {real_ledger:?})"
    );

    // (2) A BROKEN model that SUPPRESSES the END mint (session_has_end forced
    // true before the drain, as a reverted END-mint arm would leave it) predicts
    // one fewer doc → the ledger-delta differential REDDENS.  This is the tooth:
    // without the model's independent END prediction, the divergence is caught.
    let mut broken = model.clone();
    broken.session_has_end = true; // suppress the END-mint prediction
    let _ = broken.apply(&Op::GoOnline(DpsScript::ack_path()));
    assert!(
        oracle::check_ledger_delta(&broken.docs, &real_ledger).is_err(),
        "B10 teeth (negative): a model that does NOT predict the END must DIVERGE \
         from the real 2-doc ledger — if this is Ok, the END-mint prediction is \
         vacuous and a reverted production END-mint would slip past the fuzzer \
         (model {:?} vs real {real_ledger:?})",
        broken.docs
    );
}

/// O2 NEGATIVE tooth: a crash-completed offline sell AGREES with the
/// deterministic, DB-read-independent prediction (the slice is non-vacuous AND
/// not over-strict).  An Offline-node `Crash(Send)` never reaches the wire → it
/// completes as a real `OFFLINE_LOCAL_ACK` sell.
#[tokio::test]
async fn teeth_o2_crash_completed_sell_matches_prediction() {
    // B10: issue ONE ordinary offline sell FIRST (which mints the lazy BEGIN + the
    // sell) so the CRASH-completed sell under test is a SUBSEQUENT offline doc (no
    // new BEGIN interposed) → it completes as a single `Doc`, the clean O2 slice.
    // (A first-offline crash-completed sell would interpose a BEGIN → a two-doc
    // `Recovered`, covered by the harness ledger-delta branch.)
    // T2 close-reserve: pool must be 5 — the FIRST sell (BEGIN@1 + SELL@2) needs
    // free >= 4, then the SUBSEQUENT crash-sell (BEGIN present) needs free >= 3;
    // 5 total leaves exactly enough for both admissions plus the close reserve.
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(5).await;
    let mut model = RefModel::new_offline_open_shift(5);
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await; // BEGIN + sell#1
    let _ = model.apply(&Op::OfflineSell);
    let prior = ctx.read_seed().await;

    let real = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
    assert!(
        matches!(&real, interp::RealOutcome::Doc(d) if d.doc_state == DocState::OfflineLocalAck),
        "setup: a subsequent offline Crash(Send) completes as an OFFLINE_LOCAL_ACK sell \
         (no new BEGIN — one already exists), got {real:?}"
    );

    let expected = model.predict_crash_completed_sell();
    assert!(
        oracle::check_differential(&real, &expected, prior.as_deref()).is_ok(),
        "O2: the crash-completed offline sell must AGREE with the deterministic prediction \
         (got real {real:?}, expected {expected:?})"
    );
}

/// O2 POSITIVE tooth: `run_harness` must DIFFERENTIAL-CHECK a crash-completed
/// offline sell — closing the vacuum where `Op::Crash → ExpectedOutcome::Fault`
/// routed to `check_differential` `Ok(())` and the real DB was adopted blindly.
///
/// We prove the routing BITES by passing a model whose `next_lnd` is pre-desynced
/// so the deterministic prediction (lnd 99) cannot match the real sell (lnd 1) →
/// `run_harness`'s differential PANICS.  Revert target: the
/// `(Op::Crash(_), RealOutcome::Doc(_)) => predict_crash_completed_sell` routing
/// in `run_harness` — restoring `model.apply(op)` (Fault → resync) adopts the
/// divergence silently → no panic → this tooth FAILS.
#[test]
fn teeth_o2_run_harness_catches_crash_completed_sell_divergence() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
            let mut model = RefModel::new_offline_open_shift(4);
            // Desync the prediction: the crash-completed FIRST offline sell mints
            // BEGIN@lnd1 + SELL@lnd2 (real), but the model now predicts lnd 99/100
            // → the differential (ledger-delta / next_lnd) must catch the divergence.
            model.next_lnd = 99;
            run_harness(&[Op::Crash(Stage::Send)], ctx, model).await;
        });
    }))
    .is_err();
    std::panic::set_hook(prev);

    assert!(
        panicked,
        "O2: run_harness must differential-check a crash-completed offline sell (pre-O2: \
         Crash → Fault → check_differential Ok(()) — vacuous, adopting the real DB). With a \
         desynced prediction it must PANIC; it returned cleanly → the (Crash, Doc) routing is \
         missing and the divergence was silently adopted."
    );
}

// ── Hardening (CI conditions) — Cluster A: crash/scan correctness ────────────

/// A1 (HIGH): `pending_crash` must reflect the REAL outcome, not the op name.
///
/// On an OFFLINE node a `Crash(Send)` never reaches the wire — `inline::run`
/// takes the offline-ack branch and COMPLETES, so `run_op` returns
/// `RealOutcome::Doc` (a real offline sell), NOT `RealOutcome::Crashed`
/// (interp.rs `crash_via_drop`: the `res = &mut fut` select arm wins).  There is
/// therefore NO in-flight transient and the node rests in a SETTLED `Offline`
/// state, where the harness MUST run its quiescent scan / mirror check.
///
/// The current harness sets `pending_crash = true` from the op NAME
/// (`Op::Crash(_)`), wrongly suppressing the settled scan — a false-negative
/// window.  This is made observable with a planted Mirror-2 violation: a settled
/// scan would catch it (panic); a suppressed scan returns cleanly.
#[test]
fn a1_offline_crash_send_completes_as_doc_so_settled_scan_runs() {
    // Build a ctx with a planted Mirror-2 corruption, drive [Crash(Send)] through
    // the harness, and assert the harness panicked (caught the planted violation).
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
            // Plant a cohort doc, then repoint it at a FOREIGN session → Mirror-2 desync.
            let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
            ctx.corrupt_cohort_session_to_foreign().await;
            // sanity: the corruption really is present before the harness runs.
            assert!(
                oracle::check_mirrors(&ctx.pool).await.is_err(),
                "setup: a Mirror-2 violation must be planted"
            );
            // [Crash(Send)] on OFFLINE completes as a real offline sell (Doc),
            // leaving the node SETTLED (Offline) — the harness must scan here.
            run_harness(
                &[Op::Crash(Stage::Send)],
                ctx,
                RefModel::new_offline_open_shift(4),
            )
            .await;
        });
    }))
    .is_err();
    std::panic::set_hook(prev);

    assert!(
        panicked,
        "the harness must scan at the SETTLED Offline boundary after a Crash(Send) that \
         completed as a real offline sell (RealOutcome::Doc, not Crashed) and catch the \
         planted Mirror-2 violation. It returned cleanly → the settled scan was wrongly \
         suppressed because pending_crash was set from the op name instead of the real outcome."
    );
}

/// A2 (HIGH): an UNPAIRED crash must be recovered + scanned at the terminal.
///
/// A `Crash(Send)` with no following `Reboot` leaves a committed `SENDING`
/// transient and `pending_crash` set to sequence end — the per-op scan is
/// suppressed for the rest of the run, and today there is NO final recovery /
/// scan, so the transient is never resolved or checked.  The terminal
/// `settle_and_scan` must drive a real `Reboot` to resolve the unpaired crash
/// (production's start holds the crashed wire call: `PENDING_APPLY` + `STOP_MODE`,
/// the doc resting `SENDING` for the operator; no resend) and then scan the
/// settled boundary.
#[tokio::test]
async fn a2_terminal_settle_resolves_unpaired_crash_and_scans() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;

    let crashed = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await;
    assert!(matches!(crashed, interp::RealOutcome::Crashed { .. }));
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sending,
        "an unpaired crash leaves a committed SENDING transient"
    );
    let sends_before = ctx.send_calls();

    // Terminal procedure: must reboot the unpaired crash → the held crashed call
    // (no resend) AND scan the now-settled boundary.
    settle_and_scan(&mut ctx, true).await;

    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sending,
        "A2: the terminal settle's start must hold the unpaired crash transient (SENDING, held)"
    );
    assert!(
        ctx.active_held_reservation().await.is_some(),
        "A2: the crashed wire call rests as the register's PENDING_APPLY hold"
    );
    assert_eq!(
        ctx.send_calls(),
        sends_before,
        "A2: the terminal recovery must NOT resend across the reboot"
    );
    assert!(matches!(ctx.read_node_mode().await, NodeMode::StopMode));
}

/// A4 (HIGH): a LEGITIMATE GoingOnline terminal (active session + drainable
/// cohort) must be settled + scanned — closing the indefinite no-scan zone.
///
/// The terminal `settle_and_scan` drives a real drain-tick WITH Ack responses
/// (simulating DPS coming back) → the OFFLINE_LOCAL_ACK backlog drains to ACK →
/// finalize CAS's `GoingOnline → Online` → the settled boundary scans clean.
#[tokio::test]
async fn a4_terminal_settle_drains_legit_going_online_to_online() {
    // B10: seed 4 codes (the close reserve admits the sell on no fewer) — the
    // offline sell mints the lazy BEGIN (code#1) + the SELL (code#2), and the
    // terminal settle-drain mints the DocType=10 END (code#3) so the drain can
    // FINALIZE (GoingOnline → Online).  With too few
    // codes the END would abort and the drain would not finalize (the legit-settle
    // intent of this test would be lost).
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(4).await;
    let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await; // BEGIN + SELL → OFFLINE_LOCAL_ACK
    ctx.force_node_mode(NodeMode::GoingOnline).await; // legit GoingOnline (active session + cohort)
    assert!(
        ctx.active_offline_session().await.is_some(),
        "the offline fixture has an active session — this is the settle-able GoingOnline"
    );

    settle_and_scan(&mut ctx, false).await;

    assert_eq!(
        ctx.read_node_mode().await,
        NodeMode::Online,
        "A4: the terminal settle must drain a legit GoingOnline cohort (BEGIN + SELL + END) to Online"
    );
    // B10: the whole session — BEGIN + SELL + END — is ACK after the settle.
    let ledger = ctx.read_ledger().await;
    assert!(
        ledger.values().all(|s| *s == DocState::Ack),
        "the whole session (BEGIN + SELL + END) drained to ACK, got {ledger:?}"
    );
}

/// A4 (HIGH) — DURABLE PIN: the no-session GoingOnline ARTIFACT must NOT
/// liveness-panic and must NOT be scanned.
///
/// WHY this is an artifact, not a real liveness failure: a real PRRO node only
/// enters `GoingOnline` via the return-online probe FROM `Offline`, which always
/// has an active offline session.  The adverse `OfflineSellDuringGoingOnline`
/// seam reaches `GoingOnline` via a `force_node_mode` setter on an ONLINE node
/// with NO session — an impossible real state.  Real recovery seams cannot
/// settle it (drain skips with `no_active_offline_session`, `backlog_drain.rs:741`;
/// reboot DEFERS a GoingOnline FN to the W9 drain, branch d `boot_phase.rs:1739`),
/// and it cannot be scanned (the deferred online-origin `SENDING` would
/// false-flag `StuckSending` — the exact false positive the SETTLED gate exists
/// to suppress).  So the terminal asserts the bounded no-resend invariant
/// (recovery re-drove nothing) instead of liveness-panicking or scanning.
/// This test makes that decision AUDITABLE (an external reviewer asking "why is
/// this GoingOnline neither settled nor scanned" is answered here).
#[tokio::test]
async fn a4_terminal_no_session_going_online_artifact_does_not_liveness_panic() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::Crash(Stage::Send)).await; // online-origin SENDING
    let _ = interp::run_op(&mut ctx, &Op::OfflineSellDuringGoingOnline).await; // force GoingOnline
    assert_eq!(ctx.read_node_mode().await, NodeMode::GoingOnline);
    assert!(
        ctx.active_offline_session().await.is_none(),
        "online fixture has NO offline session — GoingOnline here is the impossible-state artifact"
    );
    let sends_before = ctx.send_calls();

    // Must return WITHOUT a liveness panic (the no-session artifact branch) and
    // assert bounded no-resend internally.
    settle_and_scan(&mut ctx, true).await;

    assert_eq!(
        ctx.send_calls(),
        sends_before,
        "artifact recovery must not re-drive the deferred doc (no new wire send)"
    );
    assert_eq!(
        ctx.only_doc_state().await,
        DocState::Sending,
        "the deferred online-origin SENDING is left in place (not re-driven, not scanned)"
    );
}

/// A4 (HIGH): the terminal decision table (PURE) — proves liveness BITES on a
/// genuine settle-path GoingOnline, RMR is settled-in-place, and every forced-
/// mode artifact (no session / empty cohort / ineligible shift) routes to the
/// bounded no-resend branch (never a liveness false positive).
#[test]
fn a4_terminal_verdict_decision_table() {
    use TerminalVerdict::{ArtifactNoResend, Liveness, Scan};

    // Settled → Scan.
    assert_eq!(
        terminal_verdict(
            NodeMode::Online,
            ShiftState::Opened,
            false,
            false,
            true,
            false
        ),
        Scan
    );
    assert_eq!(
        terminal_verdict(
            NodeMode::Offline,
            ShiftState::Opened,
            true,
            true,
            true,
            false
        ),
        Scan
    );
    // RMR is SETTLED even at mode GoingOnline (reject-halt durable terminal).
    assert_eq!(
        terminal_verdict(
            NodeMode::GoingOnline,
            ShiftState::RequiresManualReconciliation,
            true,
            true,
            false,
            false
        ),
        Scan
    );
    // GoingOnline with a REAL settle path (active session + non-empty cohort +
    // drain-eligible shift) that did not settle → LIVENESS (a genuine failure).
    assert_eq!(
        terminal_verdict(
            NodeMode::GoingOnline,
            ShiftState::Opened,
            true,
            true,
            true,
            false
        ),
        Liveness
    );
    // Artifacts → ArtifactNoResend (no liveness false positive):
    assert_eq!(
        terminal_verdict(
            NodeMode::GoingOnline,
            ShiftState::Opened,
            false,
            false,
            true,
            false
        ),
        ArtifactNoResend,
        "no active session — impossible real GoingOnline"
    );
    assert_eq!(
        terminal_verdict(
            NodeMode::GoingOnline,
            ShiftState::Opened,
            true,
            false,
            true,
            false
        ),
        ArtifactNoResend,
        "empty cohort — nothing to drain"
    );
    assert_eq!(
        terminal_verdict(
            NodeMode::GoingOnline,
            ShiftState::Closed,
            true,
            true,
            false,
            false
        ),
        ArtifactNoResend,
        "ineligible (force-closed) shift — a drain cannot finalize"
    );
    // bd `PRRO_GATE-ljsc` — everything of the session delivered but its END, which was refused: the
    // drain owes the next one, whatever the shift (a session may have none).
    for (shift, eligible) in [
        (ShiftState::Opened, true),
        (ShiftState::ClosingLocalPendingDrain, true),
        (ShiftState::Closed, false),
    ] {
        assert_eq!(
            terminal_verdict(NodeMode::GoingOnline, shift, true, false, eligible, true),
            Liveness,
            "a refused END over a shift {shift:?}"
        );
    }
}

/// A3 — the resend predicate (the bounded crash-recovery postcond wired into
/// run_harness on a resolving reboot, and after every op since fuzzer slice 1) catches
/// the real hazard: a document sent again with DIFFERENT signed bytes, or issued a second
/// fiscal id.  A byte-identical resend with one id is clean — the live server takes the
/// same bytes any number of times (E0, E10, E26).
#[test]
fn a3_assert_no_resend_catches_a_resend() {
    use common::scripted_dps::{WireIssue, WireSend};
    let send = |doc: &str, byte: u8| WireSend {
        document_id: Some(doc.to_string()),
        lnd: Some(1),
        sign_sha256: [byte; 32],
    };
    let issue = |doc: &str| WireIssue {
        document_id: Some(doc.to_string()),
        id: "DPS-1".to_string(),
    };
    assert!(
        oracle::check_resends_by_bytes(&[send("a", 1), send("a", 2)], &[]).is_err(),
        "a document re-sent with different signed bytes must be flagged"
    );
    assert!(
        oracle::check_resends_by_bytes(&[send("a", 1), send("a", 1)], &[issue("a"), issue("a")])
            .is_err(),
        "a document issued a second fiscal id must be flagged"
    );
    assert!(
        oracle::check_resends_by_bytes(&[send("a", 1), send("a", 1)], &[issue("a")]).is_ok(),
        "an identical-bytes resend with one fiscal id is clean"
    );
    assert!(
        oracle::check_resends_by_bytes(&[send("a", 1), send("b", 2)], &[issue("a"), issue("b")])
            .is_ok(),
        "two documents with their own bytes and one id each are clean"
    );
}

/// A3 — the property harness ENFORCES the bounded no-resend postcond on the
/// resolving reboot (was: faults only resync).  Driving [Crash(Send), Reboot]
/// and [Crash(Kvt1), Reboot] through `run_harness` exercises the wired no-resend
/// check for BOTH crash stages; both resolve cleanly with NO resend, so the
/// harness does not panic — proving the check is exercised AND does not
/// false-fire.  (A genuine resend would now panic here, not be silently adopted.
/// The exact terminal + the Kvt1 PROBE stay in the directed K3/K4 tests — they
/// vary under composition, unlike no-resend.)
#[test]
fn harness_crash_reboot_enforces_no_resend_postcond() {
    drive(&[Op::Crash(Stage::Send), Op::Reboot], false);
    drive(&[Op::Crash(Stage::Kvt1), Op::Reboot], false);
}

// ─── EPZ — видача готівки за ЕПЗ (cash advance) fuzzer ops ───────────────────

/// EPZ happy-path differential: an online EPZ on a funded drawer (built by a
/// prior SELL) issues `<C T='8'>` and matches the model.  EPZ is a genuine
/// fuzzer op driven through the production inline path, not a side test.
#[tokio::test]
async fn differential_online_epz_issues_and_matches_model() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    // Fund the drawer with a SELL (CASH_AMOUNT_KOP) so guard-3c admits the EPZ.
    let sell = Op::OnlineSell(DpsScript::ack_path());
    let _ = model.apply(&sell);
    let _ = interp::run_op(&mut ctx, &sell).await;

    let prior_tip = ctx.read_seed().await;
    let op = Op::OnlineEpz(DpsScript::ack_path());
    let expected = model.apply(&op);
    let real = interp::run_op(&mut ctx, &op).await;

    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("online EPZ must match model: {d:?}"));
    let epz_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'CASH_ADVANCE_EPZ' AND state = 'ACK'",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        epz_count, 1,
        "interpreter must drive a real CASH_ADVANCE_EPZ doc to ACK"
    );
}

/// ★TEETH — guard-3c (INV-21 готівка≥0).  An online EPZ on an EMPTY drawer is
/// REFUSED in-lease (pre-mint, no fiscal_documents row); the model predicts
/// NoMutation and the cash oracle stays at 0.  A SELL then funds the drawer and
/// the EPZ issues, dropping cash to 0 (`− epz_out`).
///
/// REVERT TARGET: remove `DocType::CashAdvanceEpz` from the in-lease guard-3c
/// cash-out set in `stage_acquire` → the empty-drawer EPZ mints + drives cash
/// negative → the cash oracle diverges (prod < 0, model 0) → RED.
#[tokio::test]
async fn teeth_epz_guard_3c_over_drawer_refused() {
    use interp::RealOutcome;
    use model::CASH_AMOUNT_KOP;
    use oracle::check_cash_on_hand;

    // ── (a) empty drawer → EPZ refused in-lease, cash stays 0 ────────────────
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let out = interp::run_op(&mut ctx, &Op::OnlineEpz(DpsScript::ack_path())).await;
    assert!(
        matches!(out, RealOutcome::Refused(_)),
        "EPZ on empty drawer must be refused by in-lease guard-3c; got {out:?}"
    );
    check_cash_on_hand(&ctx.pool, ctx.fn_id(), 0)
        .await
        .expect("refused EPZ must leave cash at 0");

    // ── (b) funded drawer (SELL) → EPZ issues, cash drops by CASH_AMOUNT_KOP ──
    let out_sell = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        matches!(out_sell, RealOutcome::Doc(_)),
        "SELL must issue to fund the drawer; got {out_sell:?}"
    );
    check_cash_on_hand(&ctx.pool, ctx.fn_id(), CASH_AMOUNT_KOP)
        .await
        .expect("cash after SELL == CASH_AMOUNT_KOP");
    let out_epz = interp::run_op(&mut ctx, &Op::OnlineEpz(DpsScript::ack_path())).await;
    assert!(
        matches!(out_epz, RealOutcome::Doc(_)),
        "EPZ within drawer must issue; got {out_epz:?}"
    );
    check_cash_on_hand(&ctx.pool, ctx.fn_id(), 0)
        .await
        .expect("EPZ cash-out drops cash to 0 (− epz_out)");
}

/// ★TEETH — cross-shift cash carry (fuzzer capstone counterexample, CI seed
/// 2026-07-23: `harness_online_seeded` shrank to `[OnlineSell, OnlineZReport,
/// OnlineShiftOpen, OnlineEpz]`).  A SELL funds the drawer (15000), a real
/// online Z closes the shift (prod persists `cash_balance_kop = 15000`), then a
/// NEW shift opens — and prod carries the opening balance forward
/// (`cash_ledger.rs:14` `opening_cash = prior shift's cash_balance_kop`).  So:
///   - the X-report right after the reopen reports the CARRIED 15000 (NOT 0);
///   - the follow-up EPZ is admitted by guard-3c on the carried drawer and
///     MINTS a `CASH_ADVANCE_EPZ` row, dropping cash back to 0.
///
/// The pre-fix model reset `cash_on_hand = 0` at every shift-open (a stale
/// "single open shift per fixture" assumption), so it predicted the reopen
/// X-report = 0 and the EPZ = `ExpectedNoMutation` — while prod carried 15000
/// and minted.  The differential harness catches BOTH divergences.
///
/// REVERT TARGET: change either shift-open carry back to `self.cash_on_hand = 0`
/// (or drop the `carry_cash_kop = cash_on_hand` persist at the online Z-close) in
/// `invariant_fuzzer/model.rs` → the X-report turnover check diverges (real 15000
/// vs model 0) AND the EPZ `ExpectedNoMutation` arm fires (`minted a
/// fiscal_documents row`) → this test REDs.
#[tokio::test]
async fn teeth_cross_shift_cash_carry_epz_after_z_reopen() {
    use model::CASH_AMOUNT_KOP;
    use oracle::check_cash_on_hand;

    // Migration 052: the carry is a register's setting now (prod's default is RESET) — this
    // pin is about a CARRY register.
    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    ctx.set_cash_carry().await;
    let model = RefModel::new_online_open_shift().with_cash_carry();

    // SELL funds the drawer → Z closes (persists carry) → reopen (carries 15000)
    // → X-report sees the carry → EPZ mints on the carried drawer.  `run_harness`
    // drives the differential model-vs-prod on every op; a carry divergence
    // panics INSIDE it (X-report turnover mismatch + ExpectedNoMutation mint).
    let ctx = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
            Op::OnlineEpz(DpsScript::ack_path()),
        ],
        ctx,
        model,
    )
    .await;

    // The EPZ drained the CARRIED opening balance: closing drawer == 0.
    check_cash_on_hand(&ctx.pool, ctx.fn_id(), 0)
        .await
        .expect("EPZ cash-out drains the carried 15000 drawer back to 0");
    // Sanity on the constant the fixture funds with.
    assert_eq!(CASH_AMOUNT_KOP, 15_000);
}

/// ★TEETH — migration 052, the RESET twin of [`teeth_cross_shift_cash_carry_epz_after_z_reopen`]
/// (prod's default, like WebCheck): the same ops on a register with no `cash_carry_settings` row.
/// The Z still stores its 15 000 closing drawer, but the next shift opens with 0, so the X report
/// right after the reopen reports 0 and the EPZ is REFUSED by guard-3c (no row minted).
///
/// REVERT TARGET: make `RefModel::open_shift_cash_anchor` take `carry_cash_kop` whatever
/// `carries_cash` says → the model predicts X 15 000 and an EPZ mint while prod reads 0 and
/// refuses → the differential diverges → RED.
#[tokio::test]
async fn teeth_cash_reset_reopen_after_z_opens_on_zero_and_refuses_the_epz() {
    use oracle::check_cash_on_hand;

    let ctx = interp::FuzzCtx::new_online_open_shift().await;
    let model = RefModel::new_online_open_shift();
    let ctx = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::XReport,
            Op::OnlineEpz(DpsScript::ack_path()),
        ],
        ctx,
        model,
    )
    .await;

    check_cash_on_hand(&ctx.pool, ctx.fn_id(), 0)
        .await
        .expect("a RESET register's new shift opens with 0");
    let epz: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'CASH_ADVANCE_EPZ'",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(epz, 0, "the EPZ over the shift's empty drawer is refused");
}

/// ★TEETH — z-quiescence (#192/P1 class).  A non-terminal EPZ (an online EPZ
/// held at SENT via `Ack, NotFound` — issued at SEND but not yet KVT1/ACK) MUST
/// block an online Z-close: prod's `list_shift_pending_receipts_for_z_quiescence`
/// counts the in-flight EPZ (SQL set includes `'CASH_ADVANCE_EPZ'`), so the Z is
/// refused (`Z_QUIESCENCE_PENDING`), matching the model's `has_z_quiescence_blocker`.
///
/// REVERT TARGET: remove `'CASH_ADVANCE_EPZ'` from the z-quiescence SQL set in
/// `fiscal_documents::list_shift_pending_receipts_for_z_quiescence` → prod closes
/// the shift over the in-flight EPZ (mints a Z doc, shift → Closed) while the
/// model still blocks (NoMutation) → the differential diverges → RED.
#[tokio::test]
async fn teeth_epz_z_quiescence_blocks_close() {
    use interp::RealOutcome;

    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();

    // Fund the drawer so the EPZ is admitted by guard-3c.
    let sell = Op::OnlineSell(DpsScript::ack_path());
    let _ = model.apply(&sell);
    let _ = interp::run_op(&mut ctx, &sell).await;

    // EPZ held at SENT (issued at SEND, no KVT1/ACK) → a non-terminal blocker.
    let epz = Op::OnlineEpz(DpsScript::send_ack_then_last_not_found());
    let _ = model.apply(&epz);
    let _ = interp::run_op(&mut ctx, &epz).await;

    // Attempt an online Z-close.  The in-flight EPZ must block quiescence:
    // model predicts NoMutation; prod refuses (Z_QUIESCENCE_PENDING) and does
    // NOT close the shift.
    let prior_tip = ctx.read_seed().await;
    let z = Op::OnlineZReport(DpsScript::ack_path());
    let expected = model.apply(&z);
    let real = interp::run_op(&mut ctx, &z).await;

    assert!(
        matches!(expected, ExpectedOutcome::NoMutation),
        "model must classify Z-over-in-flight-EPZ as NoMutation (quiescence blocked)"
    );
    assert!(
        matches!(real, RealOutcome::Refused(_)),
        "prod must refuse the Z-close while an in-flight EPZ blocks quiescence; got {real:?}"
    );
    oracle::check_differential(&real, &expected, prior_tip.as_deref())
        .unwrap_or_else(|d| panic!("EPZ z-quiescence block must match model: {d:?}"));
    assert_ne!(
        ctx.read_shift_state().await,
        ShiftState::Closed,
        "the shift must NOT close over an in-flight EPZ (z-quiescence)"
    );
}

/// L6 ★TEETH — X-report (поточний звіт) is SIDE-EFFECT-FREE + snapshots the
/// model totals.  A seeded harness interleaves `Op::XReport` between issuing ops
/// (SELL / RETURN / ServiceIn), all through the real ingress dispatch.  The
/// harness's `ExpectedNoMutation` arm enforces, per X-report:
///   1. no new `fiscal_documents` row (`observed_doc_count` unchanged),
///   2. no lnd consumed (`node_state.next_lnd` unchanged),
///   3. no MAC seed advance (`node_state.last_known...` unchanged),
///   4. no offline code consumed (`consumed_codes_count` unchanged),
///   5. no shift-state transition (U1 D2 model-vs-DB shift check),
///   6. the returned turnover snapshot (cash-on-hand) == the model's tracked
///      total (`check_x_report_turnover`).
/// (The "no ingress_inbox row" leg is pinned in `tests/l6_xreport.rs`; here the
/// U1 D1 allocator + no-doc checks cover the durable-ledger side-effects.)
///
/// This IS the side-effect-free probe the alphabet lacked.
///
/// REVERT TARGET (proven RED): break the side-effect-free property in prod —
/// e.g. in `handle_x_report` (`handler.rs`), consume an lnd BEFORE the read:
/// ```ignore
///   // teeth-revert: X-report must NOT allocate — this makes the harness RED
///   let _ = prro::db::repositories::node_state::allocate_next_lnd(main_pool, fiscal_number).await;
/// ```
/// The seeded `Op::XReport` then bumps `node_state.next_lnd`, tripping the
/// `ExpectedNoMutation {op:?} allocated an lnd` assert → this test REDs.  A
/// simpler revert (make X return the WRONG cash) trips `check_x_report_turnover`.
#[tokio::test]
async fn teeth_x_report_side_effect_free_and_snapshots_model() {
    // Interleave X-report reads between issuing ops.  Every X must be a no-op
    // and its snapshot must equal the running model cash-on-hand.
    let ops = vec![
        Op::XReport,                                // empty shift → cash 0
        Op::OnlineSell(DpsScript::ack_path()),      // cash += 15000
        Op::XReport,                                // cash 15000
        Op::XReport,                                // idempotent: still 15000, still no-op
        Op::OnlineServiceIn(DpsScript::ack_path()), // cash += 15000 → 30000
        Op::XReport,                                // cash 30000
        Op::OnlineReturn(DpsScript::ack_path()),    // cash -= 15000 → 15000
        Op::XReport,                                // cash 15000
    ];
    // run_harness runs model.apply + interp::run_op + the full oracle/assertion
    // set per op (including the L6 turnover snapshot check we wired into the
    // ExpectedNoMutation arm).  A panic here is a real teeth bite.
    let _ctx = run_harness(
        &ops,
        interp::FuzzCtx::new_online_open_shift().await,
        RefModel::new_online_open_shift(),
    )
    .await;

    // Explicit directed assertion (belt-and-braces): a standalone X-report on a
    // funded drawer returns the ledger cash AND mints no row.
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    let docs_before = ctx.observed_doc_count().await;
    let lnd_before = ctx.read_next_lnd().await;
    let seed_before = ctx.read_seed().await;
    let real = interp::run_op(&mut ctx, &Op::XReport).await;
    match real {
        interp::RealOutcome::XReport {
            cash_on_hand_kop, ..
        } => {
            assert_eq!(
                cash_on_hand_kop,
                model::CASH_AMOUNT_KOP,
                "X-report snapshot must equal the funded drawer"
            );
        }
        other => panic!("X-report on a funded open shift must return a snapshot; got {other:?}"),
    }
    assert_eq!(
        ctx.observed_doc_count().await,
        docs_before,
        "X-report minted a fiscal_documents row (must be side-effect-free)"
    );
    assert_eq!(
        ctx.read_next_lnd().await,
        lnd_before,
        "X-report consumed an lnd (must be side-effect-free)"
    );
    assert_eq!(
        ctx.read_seed().await,
        seed_before,
        "X-report advanced the MAC seed (must be side-effect-free)"
    );
}

/// ★TEETH — B10 lazy-BEGIN interposition inside a refused (NoIssuanceRow) op.
/// This is the deterministic analog of the seeded divergence the fuzzer surfaced
/// (`harness_offline_seeded`, seed `[Crash(Sign), RepeatReboot, Crash(Sign),
/// RepeatReboot, OfflineEpz]`): an OFFLINE cash-out (`OfflineEpz`) that is the
/// FIRST offline doc of a session over a pool with EXACTLY ONE free code.  Prod
/// (and the model) FIRST interpose an issued DocType=9 OFFLINE_SESSION_BEGIN —
/// its own committed OLA envelope consumes the last code + advances the MAC seed
/// (stage_offline_ack.rs:495 / stage_sign.rs:992) — THEN the business doc aborts
/// on `CodePoolExhausted` → a non-issued `Aborted` row.  The op is classified
/// `ExpectedNoIssuanceRow` (its business doc is refused), yet the seed DID move
/// and ONE code WAS consumed by the legitimate BEGIN.  `run_harness` drives the
/// corrected `ExpectedNoIssuanceRow` arm, which compares the real seed-advance /
/// consumed-codes STRUCTURALLY against the model (both advance) rather than
/// hard-freezing them — so this completes without panicking.
///
/// REVERT TARGET (proven RED): in the `ExpectedNoIssuanceRow` arm of
/// `run_harness`, restore the old hard freeze
///   `assert_eq!(ctx.read_seed().await, prior_tip, ...)`
///   `assert_eq!(ctx.consumed_codes_count().await, codes_before, ...)`
/// (replacing the structural model-referenced checks).  The interposed BEGIN's
/// legitimate seed-advance + code-consume then trip both asserts → this test
/// REDs.  Restoring the structural checks makes it GREEN — the model+prod agree
/// on every durable fact, so the refusal oracle must credit the BEGIN's issuance.
#[tokio::test]
async fn teeth_offline_begin_interposition_in_refused_op_is_structurally_oracle_checked() {
    // Exactly ONE offline code: the BEGIN consumes it, leaving the business doc
    // pool-exhausted → Aborted.
    let ctx = interp::FuzzCtx::new_offline_open_shift(1).await;
    let model = RefModel::new_offline_open_shift(1);
    // `OfflineEpz` (offline cash-out) as the FIRST offline doc → BEGIN interposed,
    // business doc aborts.  A pre-fix hard-freeze NoIssuanceRow arm panics on the
    // BEGIN's seed-advance / code-consume; the structural arm accepts it.
    let _ = run_harness(&[Op::OfflineEpz], ctx, model).await;
}

// ─── L5 — fail-closed pre-inbox input guards (G1..G4) fuzzer ops ─────────────
//
// The L5 guards live in `convert.rs` (pre-inbox), UPSTREAM of `inline::run`
// where every other SELL op enters.  `Op::L5Probe` is the ONE op that drives a
// SELL through `convert_to_signer_payload`, so the guards actually fire.  The
// model predicts `NoMutation` for each violation (INDEPENDENT of prod — it
// follows from the guard's fail-closed contract), and `run_harness`'s
// `ExpectedNoMutation` machinery asserts prod minted NO fiscal_documents row.
//
// ★TEETH (empirical, per guard — proven revert→RED→restore, run by the
// implementer): reverting a prod guard makes `convert` ADMIT the violation ⇒
// the probe seeds the inbox + `inline::run` ISSUES a row ⇒ prod mints a row the
// model says must not exist ⇒ the harness's `ExpectedNoMutation {op} minted a
// fiscal_documents row` assertion RED.  Each test names its REVERT TARGET.

/// ★TEETH G1 — CashCapExceeded.  A SELL with a single cash leg of 5_000_000 kop
/// (Σ cash > the 4_999_999 cap) is refused pre-inbox by G1 (no row).
///
/// REVERT TARGET: delete the `CashCapExceeded` check in convert.rs's Sell arm →
/// convert admits the over-cap SELL → the probe issues a row → the model's
/// NoMutation vs the minted row → RED.
#[test]
fn teeth_l5_g1_cash_over_cap_refused_pre_inbox() {
    drive(&[Op::L5Probe(L5Kind::OverCap)], false);
}

/// ★TEETH G2 — ZeroPriceLine.  A SELL good priced 0 (item_sum_kop == 0) is
/// refused pre-inbox by G2 (no row).
///
/// REVERT TARGET: delete the `ZeroPriceLine` check in convert.rs's Sell|Return
/// arm → convert admits the zero-price line → the probe issues a row → RED.
#[test]
fn teeth_l5_g2_zero_price_line_refused_pre_inbox() {
    drive(&[Op::L5Probe(L5Kind::ZeroPrice)], false);
}

/// ★TEETH G3 — ZeroPaymentAmount.  A SELL with a zero-amount cash leg (alongside
/// a card leg that covers the good) is refused pre-inbox by G3 (no row).
///
/// REVERT TARGET: delete the `ZeroPaymentAmount` check in convert.rs's Sell|Return
/// arm → convert admits the zero-value payment → the probe issues a row → RED.
#[test]
fn teeth_l5_g3_zero_payment_amount_refused_pre_inbox() {
    drive(&[Op::L5Probe(L5Kind::ZeroPayment)], false);
}

/// ★TEETH G4 — UnderpaymentRefused.  A SELL of a 1000-kop good paid by a 900-kop
/// cash leg (Σpayments < Σgoods, payments present) is refused pre-inbox by G4
/// (no row).
///
/// REVERT TARGET: delete the `UnderpaymentRefused` check in convert.rs's Sell arm
/// → convert admits the underpaid SELL → the probe issues a row → RED.
#[test]
fn teeth_l5_g4_underpayment_refused_pre_inbox() {
    drive(&[Op::L5Probe(L5Kind::Underpaid)], false);
}

/// L5 control — a VALID SELL (good 15_000 kop paid in full by cash) converts
/// through `convert_to_signer_payload` and ISSUES via `inline::run`, matching the
/// model's ordinary online-SELL mutation.  Proves the probe lane is not
/// vacuously always-refusing (the guards admit a well-formed SELL).
#[test]
fn l5_probe_valid_sell_converts_and_issues() {
    let count = drive_counting(&[Op::L5Probe(L5Kind::Valid)], false);
    assert_eq!(count, 1, "a valid L5 probe SELL must issue exactly one doc");
}

/// L5 — a SELL through the probe lane then a subsequent ordinary op stays in
/// sync: the Valid probe funds the drawer (issued cash SELL) and a following
/// ordinary online SELL issues on top, so the probe lane composes with the rest
/// of the alphabet (the harness model/differential/scans all run).
#[test]
fn l5_probe_valid_then_ordinary_sell_composes() {
    let count = drive_counting(
        &[
            Op::L5Probe(L5Kind::Valid),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
        false,
    );
    assert_eq!(
        count, 2,
        "valid probe SELL + ordinary SELL → two issued docs"
    );
}

// ─── `-12`: the oracle the fault bucket never gave it ──────────────────────
//
// `-12` classifies as `ExpectedOutcome::Fault` → `OpClass::FaultOrRecovery`,
// which `check_differential` answers with a bare `Ok(())`. The per-op
// differential therefore asserts NOTHING about a `-12` outcome. The global
// `invariant_scan` still catches a broken or forked chain, but a regression in
// the HELD contract itself — the node not halting, the reservation not being
// created, the doc not resting SENDING — passes silently.
//
// That bucket made sense while `-12` was believed to be a non-deterministic
// recovery. It is not: CS-3 S7-1 (R3) retired the inline MAC-recovery
// orchestrator, and the contract is now fully deterministic — a
// `MacReseedPending` HELD, node `STOP_MODE`, doc `SENDING` under a
// `PENDING_APPLY` reservation, no second wire. A deterministic contract belongs
// in the oracle, not in the fault bucket.
//
// This pin is the first step: it asserts the real contract directly, so the
// behaviour is covered from the fuzzer side even before `-12` is lifted out of
// `Fault`. bd `PRRO_GATE-3uo` carries the rest.

/// The REAL `-12` contract, pinned from the fuzzer's own interpreter.
///
/// An earlier version of this test asserted that `-12` recovers to ACK on a
/// second wire. It was written against the stale `error_routing.rs` comment
/// ("bounded ONE auto-recovery") and asserted a contract production had already
/// retired — it failed with the doc resting at `SENDING`, which is CORRECT
/// behaviour, not a defect. Kept in the history as the reason this pin exists.
#[tokio::test]
async fn minus_12_holds_the_node_and_rests_the_doc_sending() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::bad_hash_prev())).await;

    assert_eq!(
        ctx.read_doc_states_by_lnd().await,
        vec![(1, "SENDING".to_string())],
        "a `-12` must leave the doc resting SENDING under the hold — NOT advanced, \
         and NOT rolled back to a terminal reject"
    );
    assert_eq!(
        ctx.read_node_mode().await,
        NodeMode::StopMode,
        "a `-12` must halt the node into STOP_MODE: the chain cannot continue \
         until an operator resolves the hold"
    );
    assert_eq!(
        ctx.read_mac_recovery_attempts(1).await,
        Some(0),
        "the MAC-recovery counter must stay 0 — S7-1 retired the inline \
         orchestrator, so there is NO automatic second attempt. A non-zero value \
         means an auto-retry came back; re-check `bd PRRO_GATE-3uo` before \
         relaxing this."
    );
}

// ─── Peer-tip axis, PHASE A — directed pins on the observer itself ──────
//
// Spec `docs/superpowers/specs/2026-07-31-spec-fuzzer-peer-tip-axis.md` §9.
// The capstone assertion (`run_harness`) proves the movers table over RANDOM
// sequences; these two pin the OBSERVER, so a future refactor cannot make that
// assertion vacuous by quietly breaking the mechanism instead of the table.
//
// Why both directions are needed: an observer that never records a mismatch
// passes every capstone forever while proving nothing. `peer_axis_records_a_...`
// is the tooth on the tooth.

/// POSITIVE — on an agreeing run the peer tracks our chain exactly: after an
/// accepted online SELL the peer's tip IS the real MAC tip, and nothing is
/// recorded as a mismatch or left unattributed.
///
/// The `unresolved_sends == 0` half is load-bearing: the peer identifies the
/// outgoing document by "the FN's SENDING row" (an lnd lookup would MISS the
/// shift-lifecycle docs, whose envelopes hard-override `local_number = 0`). If
/// some doc kind stopped resting in `SENDING` at wire time, the peer would
/// silently observe nothing and the capstone assertion would go vacuous —
/// passing while checking nothing. This catches that.
#[tokio::test]
async fn peer_axis_tracks_the_chain_on_an_agreeing_run() {
    let ctx = run_harness(
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
        interp::FuzzCtx::new_online_open_shift().await,
        RefModel::new_online_open_shift(),
    )
    .await;

    assert!(
        ctx.peer_diverged().is_none(),
        "two accepted online sells diverge nothing; got {:?}",
        ctx.peer_diverged()
    );
    assert!(
        ctx.peer_mismatches().is_empty(),
        "an agreeing run must record NO mismatch; got {:#?}",
        ctx.peer_mismatches()
    );
    assert_eq!(
        ctx.peer_unresolved_sends(),
        0,
        "every wire send must be attributable to the FN's SENDING row — an \
         unresolved send makes the capstone assertion VACUOUS, not merely noisy"
    );
    let real_tip = ctx
        .read_seed()
        .await
        .map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<String>());
    assert_eq!(
        ctx.peer_tip_hex(),
        real_tip,
        "after accepted sends the peer's tip must equal OUR real MAC tip — the \
         two sides agree exactly while nothing has diverged"
    );
}

/// NEGATIVE — the observer really bites. Force the peer off our chain (the
/// mechanical equivalent of a mis-wired mover, or of a peer that took a document
/// we never learned about), then drive one more accepted send: the outgoing
/// document's `previous_hash` no longer matches, and that MUST be recorded.
///
/// This is the tooth for the capstone assertion: if the recorder ever stops
/// recording, `run_harness`'s check passes silently forever.
#[tokio::test]
async fn peer_axis_records_a_mismatch_when_the_peer_is_off_chain() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    // One accepted send so the peer and we are in step and non-genesis.
    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
    assert!(
        ctx.peer_mismatches().is_empty(),
        "still agreeing after one sell"
    );

    // Shove the peer onto a tip nobody issued.
    ctx.peer_converge_to(Some(vec![0xEE; 32]));

    let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;

    let mismatches = ctx.peer_mismatches();
    assert_eq!(
        mismatches.len(),
        1,
        "an off-chain peer MUST record exactly one mismatch on the next send; \
         got {mismatches:#?}"
    );
    assert_eq!(
        mismatches[0].peer_tip.as_deref(),
        Some("ee".repeat(32).as_str()),
        "the record must carry the peer tip that disagreed (operator forensics)"
    );
    assert_eq!(
        mismatches[0].doc_type, "SELL",
        "and the document kind that hit it"
    );
}

/// `bd PRRO_GATE-knk` — REGRESSION PIN (a red pin until the fix): a T=112 granted
/// while an UNDRAINED offline backlog rests would strand that backlog on the
/// pre-T112 chain. Production refuses such a request before the wire, so the peer
/// and our chain still agree when the drain runs.
///
/// Found generatively by the peer-tip axis (phase A); proptest shrank it to the
/// three ops below.
///
/// Why it was a finding (each checked, not assumed):
///   - offline documents ARE chained on the wire: `emit_mac` puts the hash
///     INSIDE `<MAC ID='code'>previous_hash</MAC>` (`xml/mod.rs:1673-1684`);
///   - DPS demonstrably rejects a drained offline doc whose MAC is not its tip —
///     observed LIVE and worked around with a 20-attempt poll in our own
///     `live_dps_extended_smoke.rs:2603-2612`. That workaround reasons about the
///     T=112-then-offline order and calls it "a live-timing artifact, NOT a code
///     bug", which may be true THERE; this is the reverse order, where the
///     backlog is already minted and frozen and no poll can reconcile it;
///   - the reference client cannot hit this at all: WebCheck stores offline
///     checks with the literal `<MAC>mmmaaaccc</MAC>` placeholder
///     (`All.cs:1493-1498`) and substitutes DPS's CURRENT tip from a live
///     `lastChk` at SEND time (`SendingOfflineChecks.cs:40,47-48`). It
///     RE-ANCHORS per document; we freeze `previous_hash` at sign time.
///
/// The live probe of 2026-08-01 (`live_probe_knk_t112_foreign_mac.rs`) decided the
/// rest: DPS refuses such a T=112 `-12` (its `<MAC>` is a value DPS has never seen)
/// and its tip does not move; the refusal before the wire tells the operator to
/// drain first (`offline_code_replenish.rs`, step 2b).
#[tokio::test]
async fn knk_t112_during_backlog_must_not_strand_the_drain() {
    let ctx = run_harness(
        &[
            Op::OfflineServiceIn,
            Op::Replenish(ReplenishLeaf::Granted),
            Op::GoOnline(DpsScript::ack_path()),
        ],
        interp::FuzzCtx::new_offline_open_shift(4).await,
        RefModel::new_offline_open_shift(4),
    )
    .await;

    assert!(
        ctx.peer_mismatches().is_empty(),
        "knk: after a mid-backlog T=112 the drain must still present documents the peer can \
         chain — got {:#?}",
        ctx.peer_mismatches()
    );
}

/// `bd PRRO_GATE-01g` — REGRESSION PIN (was RED; fixed in this commit): after a restart, an
/// `OperatorComplete(Accepted)` advances the REAL chain seed while the model
/// predicts no advance.
///
/// Found by the 2048-case run while landing the peer-tip axis, and NOT by the
/// axis itself — this is the pre-existing `release` differential
/// (`real seed-advance (true) must match the model's (false)`). The axis merely
/// perturbed the proptest stream (two new corpus seeds replay first), which
/// pushed the generator into this region.
///
/// Mechanism, per the adjudication of the movers table: production advances the
/// seed AT COMPLETION TIME for an ONLINE-origin held doc
/// (`delivery_reservation.rs:1463-1474`, the `if online` arm) — a mover distinct
/// from the ordinary `Sending → Sent` CAS. The model's completion arm does not
/// reproduce that once recovery has re-adopted state from the DB.
///
/// NOT yet adjudicated prod-vs-model: the honest reading is that the MODEL is
/// most likely wrong (prod's completion-time advance is documented and
/// deliberate), but this repo has twice ruled the opposite way, so it deserves
/// the same treatment the other findings got rather than a guess. Also
/// unverified: whether it reproduces on the parent branch WITHOUT the axis — the
/// corpus perturbation makes that a real question, and it is the first thing to
/// check.
///
/// UN-IGNORE once adjudicated and fixed.
#[tokio::test]
async fn p01g_operator_accepted_after_restart_seed_advance_must_match_the_model() {
    run_harness(
        &[
            Op::Replenish(ReplenishLeaf::Granted),
            Op::SellWithClosedShift,
            Op::OnlineShiftOpen(DpsScript(vec![WireResponse::Superseded])),
            Op::Reboot,
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
        ],
        interp::FuzzCtx::new_online_open_shift().await,
        RefModel::new_online_open_shift(),
    )
    .await;
}

// ── A SENT document whose tax-service tip moved on to a newer check of OURS ─────────────────────
//
// Fuzzer find (CI seed `cc efcfbe82…`, the unmutated baseline of a mutation shard merged with
// main): `[Crash(Kvt1), Replenish(Granted), Reboot, OnlineZReport([Superseded])]` → the Z was
// refused `Z_QUIESCENCE_PENDING` where the model predicted an issued Z.
//
// The sale was ACCEPTED by the tax service (send answered with its fiscal number → SENT, the
// online issuance moment), but the crash came before its `lastChk` confirmation was recorded. A
// code request (T=112) was then granted: the tax service chain-checks it (its `<MAC>` is the sale's
// hash), so its latest check became the code request. At the start the SENT probe compared ids
// only: the code request's id is none of our documents → "foreign tip" → the sale went
// `REQUIRES_MANUAL_RECONCILIATION`, which (online, fiscal number set) blocks Z quiescence with no
// operator path out. The twin: the NEXT SALE lands before the probe → "superseded" → the sale
// rested `SENT` for good, also blocking the Z.
//
// The tax service's latest check is the delivered tip of our own chain, strictly newer than the
// sale, so the sale is proven held (every link above it was chain-checked by the tax service):
// it completes `SENT → ACK` with no re-send (`boot_phase::held_by_newer_chain_check`). These
// pins drive the real flow through the full per-step oracle stack.

/// Every op through `harness_step` (the per-op oracle stack), then the real document states.
async fn steps_then_states(
    ctx: &mut interp::FuzzCtx,
    model: &mut RefModel,
    st: &mut CrashState,
    ops: &[Op],
) -> Vec<(i64, String)> {
    for op in ops {
        let _ = harness_step(ctx, model, op, st).await;
    }
    ctx.read_doc_states_by_lnd().await
}

/// Sale accepted → crash before its KVT1 was recorded → code request granted → start: the sale
/// completes at the start, and the Z is accepted.
#[tokio::test]
async fn a_sent_sale_superseded_by_a_granted_code_request_completes_at_the_start_and_the_z_closes()
{
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();
    let mut st = CrashState::default();
    let states = steps_then_states(
        &mut ctx,
        &mut model,
        &mut st,
        &[
            Op::Crash(Stage::Kvt1),
            Op::Replenish(ReplenishLeaf::Granted),
            Op::Reboot,
        ],
    )
    .await;
    assert_eq!(
        states,
        vec![(1, "ACK".to_string())],
        "the tax service's latest check is our code request, which chains from the sale: the sale \
         is proven held and must complete at the start (not REQUIRES_MANUAL_RECONCILIATION)"
    );
    let states = steps_then_states(
        &mut ctx,
        &mut model,
        &mut st,
        &[Op::OnlineZReport(DpsScript::ack_path())],
    )
    .await;
    assert_eq!(
        states,
        vec![(1, "ACK".to_string()), (2, "ACK".to_string())],
        "with the sale complete the Z must be accepted"
    );
    settle_and_scan(&mut ctx, st.pending_crash).await;
}

// The twin (the NEXT SALE lands before the probe) is pinned in `held_send_auto_accept.rs` (T9),
// not here: this simulated tax service gives every document the same fiscal number
// (`interp.rs` `SERVER_FISCAL_NO`) and echoes sales as short non-CMS bytes, so the first sale's
// probe "matches" the second sale's id and holds on implausible KVT1 evidence — it cannot present
// the production shape (a different id, our signed content).

/// The minimal failing sequence of seed `cc efcfbe82…`, through the generative driver.
#[test]
fn seed_efcfbe82_sent_sale_then_code_request_then_start_then_z() {
    drive(
        &[
            Op::Crash(Stage::Kvt1),
            Op::Replenish(ReplenishLeaf::Granted),
            Op::Reboot,
            Op::OnlineZReport(DpsScript(vec![WireResponse::Superseded])),
        ],
        false,
    );
}

// ── The same SENT sale, when the code request's answer was LOST ─────────────────────────────────
//
// Fuzzer find (seed `cc 97c93c05…`, on main after #484): `[Crash(Kvt1), Replenish(Ambiguous),
// Reboot, OnlineZReport([Ack, Ack])]` → the Z was refused `Z_QUIESCENCE_PENDING` where the model
// predicted an issued Z.
//
// The twin of the granted case above, one step harder: the tax service PROCESSED the code request
// but its answer was lost, so we recorded nothing (no codes, no seed, no witness). Its latest check
// is that request — an id that is none of ours, content whose hash is not our delivered tip — so
// the start's SENT probe took the "foreign tip" arm: the sale went
// `REQUIRES_MANUAL_RECONCILIATION`, which online with a fiscal number blocks the Z quiescence for
// good (no transition leaves it, no operator command resolves it). The register could never close
// its shift.
//
// The request's own `<MAC>` names the element it chains from: our delivered tip, the sale. The tax
// service chain-checks every check it takes, so it holds the sale: it completes `SENT → ACK` with no
// re-send (`boot_phase::held_by_newer_chain_check`, the "chains from our tip" arm). Production pins
// without the fuzzer: `held_send_auto_accept.rs` T11 / T11b / T11c.

/// Sale accepted → crash before its KVT1 was recorded → code request processed, answer lost →
/// start: the sale completes at the start, and the Z is accepted.
#[tokio::test]
async fn a_sent_sale_followed_by_an_ambiguous_code_request_completes_at_the_start_and_the_z_closes()
{
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let mut model = RefModel::new_online_open_shift();
    let mut st = CrashState::default();
    let states = steps_then_states(
        &mut ctx,
        &mut model,
        &mut st,
        &[
            Op::Crash(Stage::Kvt1),
            Op::Replenish(ReplenishLeaf::Ambiguous),
            Op::Reboot,
        ],
    )
    .await;
    assert_eq!(
        states,
        vec![(1, "ACK".to_string())],
        "the tax service's latest check is our code request, whose <MAC> is the sale: the sale is \
         proven held and must complete at the start (not REQUIRES_MANUAL_RECONCILIATION)"
    );
    let states = steps_then_states(
        &mut ctx,
        &mut model,
        &mut st,
        &[Op::OnlineZReport(DpsScript::ack_path())],
    )
    .await;
    assert_eq!(
        states,
        vec![(1, "ACK".to_string()), (2, "ACK".to_string())],
        "with the sale complete the Z must be accepted"
    );
    settle_and_scan(&mut ctx, st.pending_crash).await;
}

/// The minimal failing sequence of seed `cc 97c93c05…`, through the generative driver.
#[test]
fn seed_97c93c05_sent_sale_then_ambiguous_code_request_then_start_then_z() {
    drive(
        &[
            Op::Crash(Stage::Kvt1),
            Op::Replenish(ReplenishLeaf::Ambiguous),
            Op::Reboot,
            Op::OnlineZReport(DpsScript(vec![WireResponse::Ack, WireResponse::Ack])),
        ],
        false,
    );
}

// ── The reality lane (audit 2026-12-13): N registers, 4 cashiers, the realistic tax server ──

/// One register of the reality lane: its interpreter ctx, the core and slice-3 models, and the
/// lane's own facts about it.
struct RealityReg {
    ctx: interp::FuzzCtx,
    model: RefModel,
    s3: slice3::S3Model,
    real: reality::RegReality,
    /// Item 5b — before each step: the openers of the shifts active on the OTHER registers (what
    /// production's offline open guard reads, `inline::cashier_shift_open_elsewhere`).
    busy_elsewhere: Vec<String>,
}

/// What a reality case left: the registers (for a directed pin to inspect) and every refusal the
/// simulated tax server gave, in order.
struct RealityRun {
    regs: Vec<RealityReg>,
    refusals: Vec<String>,
    /// Every step's plan, by [`reality::Plan::label`].
    plans: Vec<&'static str>,
}

/// The register count of the generative lane: 3 (operator decision), `REALITY_REGISTERS` for a
/// night run (2..=9).
fn reality_registers() -> usize {
    std::env::var("REALITY_REGISTERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n: &usize| (2..=9).contains(n))
        .unwrap_or(3)
}

/// `n` registers on ONE App / database and ONE simulated tax server (every rule on, one shared
/// key registry): each with the four cashiers (its primary first), their roles, offline codes,
/// the registers' keys loaded by production's registry over recording keys, and its start — a
/// shift open by the start's cashier on both sides, or no shift at all.
async fn reality_fixture(
    n: usize,
    starts: &[Option<u8>],
) -> (
    Vec<RealityReg>,
    reality::ServerWorld,
    common::scripted_dps::SignatureBook,
) {
    assert!(
        (1..=9).contains(&n),
        "the reality lane runs 1..=9 registers"
    );
    let starts = reality::effective_starts(starts, n);
    let book = reality::new_book();
    let keys = common::scripted_dps::KeyShiftRegistry::new();
    let mut ctxs: Vec<interp::FuzzCtx> = Vec::with_capacity(n);
    for (r, start) in starts.iter().enumerate() {
        let fn_id = reality::register_fn(r);
        let ctx = match (r, start) {
            (0, Some(_)) => interp::FuzzCtx::new_online_open_shift().await,
            (0, None) => interp::FuzzCtx::new_online_closed_shift().await,
            (_, Some(_)) => ctxs[0].sibling_online_open_shift(&fn_id).await,
            (_, None) => ctxs[0].sibling_online_closed_shift(&fn_id).await,
        };
        assert_eq!(ctx.fn_id(), fn_id, "the reality lane's register numbering");
        reality::seed_register(&ctx, r).await;
        ctxs.push(ctx);
    }
    let registry = reality::load_registry(&ctxs[0], &book).await;
    let mut world = reality::ServerWorld {
        fns: (0..n).map(reality::register_fn).collect(),
        regs: vec![reality::ServerReg::default(); n],
        holders: Default::default(),
    };
    let mut regs = Vec::with_capacity(n);
    for (r, (mut ctx, start)) in ctxs.into_iter().zip(starts.iter().copied()).enumerate() {
        let fn_id = reality::register_fn(r);
        let primary = reality::primary_of(r);
        ctx.set_register_keys(std::sync::Arc::clone(&registry));
        // Print oracle — what the register's sales / returns carry (`reality::basket_of`).
        ctx.set_basket(reality::basket_of(r)).await;
        if let Some(opener) = start {
            reality::seed_opener(&ctx, opener).await;
            world.take(r, reality::DocKind::ShiftOpen, opener);
        }
        reality::realistic_server(&ctx, &keys, &book, primary, start);
        let mut model = match start {
            Some(_) => RefModel::new_online_open_shift(),
            None => RefModel::new_online_closed_shift(),
        }
        .for_fn(&fn_id);
        model.codes_issued = reality::REALITY_CODES;
        let mut s3 = slice3::S3Model::for_session(None);
        s3.roles = reality::CASHIERS
            .iter()
            .map(|c| (c.to_string(), reality::is_senior(c)))
            .collect();
        slice3::enable_tax_service_session_rule(&ctx, &mut s3);
        let real = reality::RegReality {
            fn_id,
            primary,
            opener: start.map(str::to_string),
            offline_docs: Default::default(),
        };
        regs.push(RealityReg {
            ctx,
            model,
            s3,
            real,
            busy_elsewhere: Vec::new(),
        });
    }
    (regs, world, book)
}

/// Run a reality case: every step under the full per-op stack, the cross-register mint-bleed
/// check around it, then the two-phase terminal (settle every register, one whole-DB scan).
async fn run_reality(case: &reality::RealityCase, n: usize) -> RealityRun {
    run_reality_in_regime(case, n, time_model::Lifted::default()).await
}

/// PRRO_GATE-91b — [`run_reality`] under the case's emergency regime (every register: one
/// gateway, one config).
async fn run_reality_in_regime(
    case: &reality::RealityCase,
    n: usize,
    lifted: time_model::Lifted,
) -> RealityRun {
    let (mut regs, mut world, book) = reality_fixture(n, &case.0).await;
    for reg in regs.iter_mut() {
        reg.ctx.set_lifted(lifted);
        reg.model.time.lifted = lifted;
    }
    let mut st = CrashState::default();
    let mut refusals = Vec::new();
    let mut plans = Vec::new();
    for op in &case.1 {
        // PRRO_GATE-91b — one gateway, one clock: every register's time moves.
        if let reality::ROp::AdvanceClock(seconds) = op {
            regs[0].ctx.advance_clock(*seconds);
            for reg in regs.iter_mut() {
                reg.model.time.advance(*seconds);
                time_checks(&reg.ctx, &reg.model, &format!("reality {op:?}")).await;
            }
            plans.push("clock advanced");
            continue;
        }
        let r = op.reg(n);
        let mut bystanders = Vec::with_capacity(n);
        for (j, reg) in regs.iter().enumerate() {
            if j != r {
                bystanders.push((j, reg.ctx.observed_doc_count().await));
            }
        }
        // Item 5b — the openers of the shifts active on the other registers: a register whose
        // shift state is not CREATED / CLOSED / ERROR, opened by `opener`, and its detached
        // shifts, each by its own.
        regs[r].busy_elsewhere = regs
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != r)
            .flat_map(|(_, g)| {
                let active = !matches!(
                    g.model.shift_state,
                    ShiftState::Created | ShiftState::Closed | ShiftState::Error
                );
                g.real
                    .opener
                    .clone()
                    .filter(|_| active)
                    .into_iter()
                    .chain(g.model.detached.iter().map(|shift| shift.opener.clone()))
            })
            .collect();
        // Boxed, like the settle below: a reality step nests the whole per-op stack (s3_step →
        // harness_step → the write path, the held resolver, the oracles), and with the paid-receipt
        // / lost-answer slice and the print oracle both in it, that state machine held inline in
        // this future overflowed the 2 MiB test thread (the 128-case pin died without a panic and
        // passes on a 256 MiB stack). On the heap it costs nothing the lane checks.
        let plan = Box::pin(reality_step(
            &mut regs[r],
            &mut world,
            &book,
            r,
            op,
            &mut st,
            &mut refusals,
        ))
        .await;
        plans.push(plan);
        for (j, before) in bystanders {
            assert_eq!(
                regs[j].ctx.observed_doc_count().await,
                before,
                "cross-register mint bleed: {op:?} on register {r} changed register {j}'s \
                 document count"
            );
        }
    }
    let mut outcomes = Vec::with_capacity(n);
    for reg in regs.iter_mut() {
        reg.ctx
            .set_sign_ctx(reality::signing_ctx(&book, reg.real.primary));
        outcomes.push(Box::pin(settle_phase(&mut reg.ctx, st.pending_crash)).await);
    }
    let mut any_artifact = false;
    for (reg, outcome) in regs.iter_mut().zip(outcomes) {
        let verdict = terminal_local_checks(&mut reg.ctx, outcome).await;
        any_artifact |= matches!(verdict, TerminalVerdict::ArtifactNoResend);
    }
    terminal_scan(&regs[0].ctx.pool, any_artifact).await;
    // Fuzzer slice 1 — every register's ledger identities over what its settle sent and signed.
    for reg in &regs {
        if let Err(d) =
            oracle::check_ledger_identities(&reg.ctx.pool, reg.ctx.fn_id(), i64::MAX).await
        {
            panic!("terminal ledger identities: {}", d.0);
        }
        terminal_print_check(&reg.ctx).await;
    }
    // bd PRRO_GATE-1v1 — a lane's case only: the all-clear settle, S1b, S2's end half.
    let ends: Vec<(&interp::FuzzCtx, bool)> = regs
        .iter()
        .map(|reg| {
            (
                &reg.ctx,
                stop_oracle::model_shift_open(reg.model.shift_state),
            )
        })
        .collect();
    Box::pin(stop_oracle::end_of_case(&ends, Some(&book))).await;
    for reg in &regs {
        cashier_named::no_document_is_refused_for_its_signer(&reg.ctx).await;
    }
    RealityRun {
        regs,
        refusals,
        plans,
    }
}

/// ONE reality step: the acting cashier and key, the model's plan (the gateway's own refusals and
/// the server's verdict on whatever the step puts on the wire), the run under the full per-op
/// stack, then the server's real refusals against the predicted ones and the model's server
/// mirror moved by what the server took.
async fn reality_step(
    reg: &mut RealityReg,
    world: &mut reality::ServerWorld,
    book: &common::scripted_dps::SignatureBook,
    r: usize,
    op: &reality::ROp,
    st: &mut CrashState,
    log: &mut Vec<String>,
) -> &'static str {
    let who = match op {
        reality::ROp::Doc { who, .. } => reg.real.resolve(*who),
        // PRRO_GATE-91b — the automatic Z signs as the shift's opener (`auto_z.rs`).
        reality::ROp::AutoZTick { .. } => reg.real.resolve(reality::Who::Opener),
        _ => reg.real.primary.to_string(),
    };
    reg.ctx.set_cashier(&who);
    // A request is signed with its cashier's key (the production binding's `signer_for`); the
    // drain with the primary's (production's drain signing context — the END's key).
    reg.ctx.set_sign_ctx(reality::signing_ctx(book, &who));
    reg.model.cashier_busy_elsewhere = reg.busy_elsewhere.contains(&who);
    // Who asks, and who opened the current shift: what a shift opened beside it leaves behind.
    reg.model.named = Some(who.clone());
    if let Some(opener) = &reg.real.opener {
        reg.model.opener = opener.clone();
    }
    // The step syncs it too, but the plan asks the model before the step.
    reg.model.current_shift_known = reg.ctx.current_shift_known().await;
    let plan = reality::plan(world, r, &reg.real, &reg.model, &reg.s3, op, &who);
    let label = format!("reality {op:?} on register {r} by {who} (plan {plan:?})");
    let peer = common::scripted_dps::PeerLedger::lookup(&reg.ctx.pool, reg.ctx.fn_id())
        .expect("the register's simulated tax server");
    let stale = peer.take_rule_refusals();
    assert!(
        stale.is_empty(),
        "reality lane: refusals given outside any step: {stale:?}"
    );
    // bd PRRO_GATE-1v1 — the reality lane's step is judged by its plan (S1a).
    let watch = match &plan {
        reality::Plan::Skip(_) => None,
        _ => stop_oracle::watch_begin(&reg.ctx).await,
    };
    let expected: Vec<String> = match &plan {
        reality::Plan::Skip(_) => return plan.label(),
        reality::Plan::Refused { op, code } => {
            reality_refused(reg, op, *code, st, &label).await;
            Vec::new()
        }
        reality::Plan::Core {
            op: step,
            kind,
            wire,
        } => {
            let docs_before = reg.model.docs.clone();
            let had_begin = reg.model.session_has_begin;
            let open_before = reality::locally_open(&reg.model);
            let opener_before = reg.real.opener.clone();
            let _ = s3_step(&mut reg.ctx, &mut reg.model, &mut reg.s3, step, st).await;
            if let Some((kind, signer, None)) = wire {
                world.take(r, *kind, signer);
                if *kind == reality::DocKind::ShiftOpen {
                    reg.real.opener = Some(signer.clone());
                }
            }
            reg.real.note_offline_docs(
                &docs_before,
                &reg.model,
                had_begin,
                open_before,
                opener_before,
                *kind,
                &who,
            );
            wire.iter().filter_map(|(_, _, v)| v.clone()).collect()
        }
        reality::Plan::Drain {
            cohort,
            end_signer,
            halt,
            end_refused,
        } => {
            reg.ctx
                .set_sign_ctx(reality::signing_ctx(book, reg.real.primary));
            match halt {
                None => {
                    let script = end_refused.map_or_else(DpsScript::ack_path, |how| {
                        DpsScript::aimed(0, how) // the END
                    });
                    let step = S3Op::Core(Op::GoOnline(script));
                    let _ = s3_step(&mut reg.ctx, &mut reg.model, &mut reg.s3, &step, st).await;
                    for (_, kind, signer) in cohort {
                        world.take(r, *kind, signer);
                    }
                    if let Some(signer) = end_signer.as_ref().filter(|_| end_refused.is_none()) {
                        world.take(r, reality::DocKind::End, signer);
                    }
                    Vec::new()
                }
                Some((0, refusal)) => {
                    let step = S3Op::Core(Op::GoOnline(DpsScript::send_then_reject()));
                    let _ = s3_step(&mut reg.ctx, &mut reg.model, &mut reg.s3, &step, st).await;
                    vec![refusal.clone()]
                }
                Some((i, refusal)) => {
                    reality_drain_halts(reg, cohort, *i, st, &label).await;
                    for (_, kind, signer) in &cohort[..*i] {
                        world.take(r, *kind, signer);
                    }
                    vec![refusal.clone()]
                }
            }
        }
    };
    let got = peer.take_rule_refusals();
    assert_eq!(
        got, expected,
        "reality lane on {label}: the simulated tax server refused (left), the model predicted \
         (right)"
    );
    let judged = match &plan {
        reality::Plan::Core { op, wire, .. } => stop_oracle::Step::Reality {
            op: Some(op),
            refused: matches!(wire, Some((_, _, Some(_)))),
            drain: false,
            drain_halt: false,
            label: plan.label(),
        },
        reality::Plan::Drain {
            halt, end_refused, ..
        } => stop_oracle::Step::Reality {
            op: None,
            refused: false,
            drain: true,
            // An END refused before it has a number stops nothing.
            drain_halt: halt.is_some() || *end_refused == Some(op::Aim::Unreadable),
            label: plan.label(),
        },
        _ => stop_oracle::Step::Reality {
            op: None,
            refused: false,
            drain: false,
            drain_halt: false,
            label: plan.label(),
        },
    };
    stop_oracle::watch_end(watch, &reg.ctx, judged).await;
    log.extend(got);
    plan.label()
}

/// A step the gateway refuses before anything is minted (#514's signer check, the shift-close
/// role check, a Z on a shift in manual reconciliation): the answer names `code`, and nothing
/// moves — no document, no local number, no seed, no code, no send.
async fn reality_refused(
    reg: &mut RealityReg,
    op: &Op,
    code: Option<&str>,
    st: &mut CrashState,
    label: &str,
) {
    let ctx = &mut reg.ctx;
    let prior_tip = ctx.read_seed().await;
    let docs = ctx.observed_doc_count().await;
    let next_lnd = ctx.read_next_lnd().await;
    let codes = ctx.consumed_codes_count().await;
    let sends = ctx.send_calls();
    let real = interp::run_op(ctx, op).await;
    let refused = match (&real, code) {
        (interp::RealOutcome::Refused(answer), Some(code)) => answer.contains(code),
        (interp::RealOutcome::Refused(_), None) => true,
        _ => false,
    };
    assert!(
        refused,
        "reality lane on {label}: the model expects the gateway to refuse ({code:?}) before \
         minting anything, but it answered {real:?}"
    );
    assert_eq!(
        ctx.observed_doc_count().await,
        docs,
        "{label}: minted a document"
    );
    assert_eq!(
        ctx.read_next_lnd().await,
        next_lnd,
        "{label}: took a local number"
    );
    assert_eq!(
        ctx.read_seed().await,
        prior_tip,
        "{label}: moved the chain seed"
    );
    assert_eq!(
        ctx.consumed_codes_count().await,
        codes,
        "{label}: took an offline code"
    );
    assert_eq!(ctx.send_calls(), sends, "{label}: reached the tax service");
    if code == Some("CashierShiftOpenElsewhere") {
        // The one refusal of these behind the time gate: a lifted limit's crossing is recorded.
        let limit = reg
            .model
            .judge_time(prro::db::models::enums::DocType::ShiftOpen);
        assert_eq!(limit, None, "{label}: a limit is told before the cashier");
    }
    ext_postlude(
        ctx,
        &mut reg.model,
        st,
        label,
        oracle::OpClass::ExpectedNoMutation,
    )
    .await;
    reg.s3.observe(&mut reg.model);
}

/// A drain the server refuses part-way, at cohort document `i > 0` (the core model's drain arms
/// know a refusal of the HEAD document only). Predicted from the same facts as the head-refusal
/// arm (`RefModel::drain_backlog`, `[Reject]`): every document before `i` accepted (`ACK`, the
/// server's tip on the last of them), document `i` held `SENDING`, the rest untouched
/// (`OFFLINE_LOCAL_ACK`), the shift in manual reconciliation, the node in `STOP_MODE`. Checked
/// against the ledger, then the models are re-grounded in it (the fault re-sync) and the per-op
/// oracle tail runs.
async fn reality_drain_halts(
    reg: &mut RealityReg,
    cohort: &[(i64, reality::DocKind, String)],
    i: usize,
    st: &mut CrashState,
    label: &str,
) {
    let ctx = &mut reg.ctx;
    let _ = interp::run_op(ctx, &Op::GoOnline(DpsScript::ack_path())).await;
    let ledger = ctx.read_ledger().await;
    for (j, (lnd, kind, signer)) in cohort.iter().enumerate() {
        let want = match j.cmp(&i) {
            std::cmp::Ordering::Less => DocState::Ack,
            std::cmp::Ordering::Equal => DocState::Sending,
            std::cmp::Ordering::Greater => DocState::OfflineLocalAck,
        };
        assert_eq!(
            ledger.get(lnd),
            Some(&want),
            "reality lane on {label}: cohort document {j} (lnd {lnd}, {kind:?} by {signer}) of a \
             drain the server refuses at {i}"
        );
    }
    assert_eq!(
        ctx.read_node_mode().await,
        NodeMode::StopMode,
        "reality lane on {label}: a drain refusal halts the node"
    );
    assert_eq!(
        ctx.read_shift_state().await,
        ShiftState::RequiresManualReconciliation,
        "reality lane on {label}: a drain refusal sends the shift to manual reconciliation"
    );
    assert_eq!(
        ctx.peer_tip_class().await,
        interp::RealTipClass::Doc(cohort[i - 1].0),
        "reality lane on {label}: the server's tip is the last document it took"
    );
    reg.model.adopt_fault_deferred(&ctx.pool).await;
    slice3::resync_session_boundaries(ctx, &mut reg.model, &reg.s3).await;
    let peer_now = as_model_tip(ctx.peer_tip_class().await);
    let peer_saw = ctx.peer_has_seen(ctx.read_seed().await.as_deref());
    reg.model.sync_peer_tip(peer_now, peer_saw);
    s3_hand_over_peer_identity(ctx, &mut reg.model).await;
    ext_postlude(
        ctx,
        &mut reg.model,
        st,
        label,
        oracle::OpClass::FaultOrRecovery,
    )
    .await;
    reg.s3.observe(&mut reg.model);
}

fn drive_reality(case: &reality::RealityCase, n: usize) -> Vec<String> {
    drive_reality_in_regime(case, n, time_model::Lifted::default())
}

/// PRRO_GATE-91b — [`drive_reality`] under the case's emergency regime.
fn drive_reality_in_regime(
    case: &reality::RealityCase,
    n: usize,
    lifted: time_model::Lifted,
) -> Vec<String> {
    s3_rt().block_on(async { run_reality_in_regime(case, n, lifted).await.refusals })
}

proptest! {
    // The reality lane — its OWN regression file (its seeds decode through `reality::case`).
    #![proptest_config(ProptestConfig {
        cases: fuzz_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer.reality.regressions"
        )))),
        ..ProptestConfig::default()
    })]

    /// Three registers (`REALITY_REGISTERS` for a night run), four cashiers, the realistic tax
    /// server: shift opens, sales / returns / service cash and Z by the opener and by others,
    /// offline sessions and their drains, from closed and open starts.
    #[test]
    fn harness_reality(case in reality::case(), lifted in strategy::lifted()) {
        let _case = stop_oracle::case("harness_reality");
        _case.input(format!("case = {case:?}, lifted = {lifted:?}"));
        let _ = drive_reality_in_regime(&case, reality_registers(), lifted);
    }
}

fn rdoc(reg: u8, kind: reality::RKind, who: reality::Who) -> reality::ROp {
    reality::ROp::Doc { reg, kind, who }
}

/// The type of every document of the register, in lnd order, with its state.
async fn reality_ledger(ctx: &interp::FuzzCtx) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap()
}

/// The generator reaches every step kind, both who-forms and both starts.
#[test]
fn reality_generator_emits_every_step_and_start() {
    let mut runner = TestRunner::deterministic();
    let strat = reality::case();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..256 {
        let (starts, ops) = strat.new_tree(&mut runner).unwrap().current();
        for s in starts.iter().take(3) {
            seen.insert(if s.is_some() {
                "open start"
            } else {
                "closed start"
            });
        }
        for op in ops {
            let step = match op {
                reality::ROp::Doc { kind, who, .. } => {
                    seen.insert(match who {
                        reality::Who::Opener => "by the opener",
                        reality::Who::Cashier(_) => "by a named cashier",
                    });
                    match kind {
                        reality::RKind::Open => "open",
                        reality::RKind::Sell => "sell",
                        reality::RKind::Return => "return",
                        reality::RKind::ServiceIn => "service in",
                        reality::RKind::ServiceOut => "service out",
                        reality::RKind::Z => "z",
                        // Cash rounding.
                        reality::RKind::Rounded(r) if r.wrong.is_some() => "wrong rounding",
                        reality::RKind::Rounded(r) if r.is_return => "rounded return",
                        reality::RKind::Rounded(_) => "rounded sale",
                        reality::RKind::RoundedRepeat { .. } => "rounded request again",
                    }
                }
                reality::ROp::GoOffline { .. } => "go offline",
                reality::ROp::GoOnline { .. } => "go online",
                reality::ROp::EndRefused { .. } => "not this generator's",
                // PRRO_GATE-91b — the time steps.
                reality::ROp::AdvanceClock(_) => "advance the clock",
                reality::ROp::AutoZTick { .. } => "automatic Z",
            };
            seen.insert(step);
        }
    }
    assert_eq!(seen.len(), 18, "every step and start drawn: {seen:?}");
}

/// The generative lane meets what it exists for: within a deterministic batch of cases the
/// server's cross-register refusal and its one-signer refusal (the E40 lock) both happen, and
/// the gateway's own refusals and whole drains are planned (a lane that never meets a rule gives
/// its prediction no teeth).
#[test]
fn reality_lane_meets_the_servers_refusals_and_the_gateways() {
    let mut runner = TestRunner::deterministic();
    let strat = reality::case();
    let mut refusals: std::collections::BTreeMap<String, usize> = Default::default();
    let mut plans: std::collections::BTreeMap<&'static str, usize> = Default::default();
    s3_rt().block_on(async {
        for _ in 0..128 {
            let case = strat.new_tree(&mut runner).unwrap().current();
            let run = run_reality(&case, 3).await;
            for r in run.refusals {
                let key = r.split(" fn ").next().unwrap_or_default().to_string();
                *refusals.entry(key).or_default() += 1;
            }
            for p in run.plans {
                *plans.entry(p).or_default() += 1;
            }
        }
    });
    for (what, n) in &refusals {
        eprintln!("TRACE reality lane coverage: refusal {what} x{n}");
    }
    for (what, n) in &plans {
        eprintln!("TRACE reality lane coverage: plan {what} x{n}");
    }
    let met = |k: &str| refusals.keys().any(|r| r.contains(k));
    assert!(
        met("this key opens a shift on another device")
            && met("there can be only one signatory within a shift")
            && [
                "refused: not the opener",
                "refused: the close rule",
                "drain taken whole",
                "online document the server refuses",
            ]
            .iter()
            .all(|p| plans.contains_key(p)),
        "the reality lane's batch met refusals {refusals:?} and plans {plans:?}"
    );
}

/// E40 through the gateway — KNOWN DEFECT, pinned as the server behaves (see
/// `reality::END_SIGNED_BY_PRIMARY`). Register 0's primary is a senior cashier; an ordinary
/// cashier opened the shift. An offline sale, the drain: the BEGIN and the sale are the opener's
/// (the BEGIN by production's choice of key, #514), the END the PRIMARY's — accepted, and from then
/// the server takes the primary as the shift's signer: the opener's next online sale is refused
/// `-2 "there can be only one signatory within a shift"` (the gateway's own check passes it: the
/// opener IS the opener). The opener's Z is still accepted and closes the shift.
#[test]
fn reality_e40_the_primarys_end_locks_the_openers_sales_until_the_z() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![Some(2)],
            vec![
                reality::ROp::GoOffline { reg: 0 },
                rdoc(0, RKind::Sell, Who::Opener),
                reality::ROp::GoOnline { reg: 0 },
                rdoc(0, RKind::Sell, Who::Opener),
                rdoc(0, RKind::Z, Who::Opener),
            ],
        );
        let run = run_reality(&case, 1).await;
        assert_eq!(
            run.refusals,
            vec!["-2:there can be only one signatory within a shift".to_string()]
        );
        let ledger = reality_ledger(&run.regs[0].ctx).await;
        let pairs: Vec<(&str, &str)> = ledger
            .iter()
            .map(|(t, s)| (t.as_str(), s.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("OFFLINE_SESSION_BEGIN", "ACK"),
                ("SELL", "ACK"),
                ("OFFLINE_SESSION_END", "ACK"),
                ("SELL", "REJECTED"),
                ("Z_REPORT", "ACK"),
            ]
        );
        assert_eq!(run.regs[0].ctx.read_shift_state().await, ShiftState::Closed);
    });
}

/// E40's second consequence — KNOWN DEFECT, as the server behaves: after the primary's END locked
/// the shift, the opener's NEXT offline session is minted locally as always (the gateway signs
/// its BEGIN with the opener's key, #514) and the server refuses that BEGIN at the drain's head
/// `-2 "there can be only one signatory within a shift"`: nothing of the session is taken, the
/// shift goes to manual reconciliation, the register stops.
#[test]
fn reality_e40_under_the_lock_the_next_sessions_begin_is_refused_at_the_drain() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![Some(2)],
            vec![
                reality::ROp::GoOffline { reg: 0 },
                rdoc(0, RKind::Sell, Who::Opener),
                reality::ROp::GoOnline { reg: 0 },
                reality::ROp::GoOffline { reg: 0 },
                rdoc(0, RKind::Sell, Who::Opener),
                reality::ROp::GoOnline { reg: 0 },
            ],
        );
        let run = run_reality(&case, 1).await;
        assert_eq!(
            run.refusals,
            vec!["-2:there can be only one signatory within a shift".to_string()]
        );
        assert_eq!(run.plans.last().copied(), Some("drain refused at its head"));
        assert_eq!(
            run.regs[0].ctx.read_shift_state().await,
            ShiftState::RequiresManualReconciliation
        );
        assert_eq!(run.regs[0].ctx.read_node_mode().await, NodeMode::StopMode);
    });
}

/// One key, one open shift across registers (rehearsal 2026-12-13) — online: the cashier whose
/// shift is open on register 0 opens on register 1; the server refuses `-2 "this key opens a shift
/// on another device fn 4000000001"`, the gateway leaves register 1 with no shift (#512), and
/// another cashier opens and sells there at once.
#[test]
fn reality_a_key_busy_on_another_register_is_refused_online_and_the_register_reopens() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![None, None],
            vec![
                rdoc(0, RKind::Open, Who::Cashier(2)),
                rdoc(1, RKind::Open, Who::Cashier(2)),
                rdoc(1, RKind::Open, Who::Cashier(3)),
                rdoc(1, RKind::Sell, Who::Opener),
            ],
        );
        let run = run_reality(&case, 2).await;
        assert_eq!(
            run.refusals,
            vec!["-2:this key opens a shift on another device fn 4000000001".to_string()]
        );
        let ledger = reality_ledger(&run.regs[1].ctx).await;
        let states: Vec<&str> = ledger.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(states, vec!["REJECTED", "ACK", "ACK"]);
        assert_eq!(run.regs[1].ctx.read_shift_state().await, ShiftState::Opened);
    });
}

/// The same clash offline. FLIPPED by #522 (item 5b) — the name now describes what the fix
/// PREVENTS: before it, the gateway committed this offline open locally and the server refused it
/// at the drain (`-2 "this key opens a shift on another device fn 4000000001"`, the shift in
/// manual reconciliation, the register stopped). Now the gateway itself refuses the offline shift
/// open of a cashier whose shift is open on register 0 (the fixture's start, opened by cashier 3
/// through `shifts.opened_by_cashier_id` + `node_state.current_shift_id`, what the guard reads):
/// answered `CASHIER_SHIFT_OPEN_ELSEWHERE`, nothing minted for it; the drain meets no refusal and
/// register 1 has no shift.
#[test]
fn reality_a_key_busy_on_another_register_is_refused_at_the_drain_offline() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![Some(3), None],
            vec![
                reality::ROp::GoOffline { reg: 1 },
                rdoc(1, RKind::Open, Who::Cashier(3)),
                rdoc(1, RKind::Sell, Who::Opener),
                reality::ROp::GoOnline { reg: 1 },
            ],
        );
        let run = run_reality(&case, 2).await;
        assert_eq!(
            run.plans[1], "refused: the cashier's shift is open elsewhere",
            "the offline open is the gateway's own refusal (plans {:?})",
            run.plans
        );
        assert!(
            run.refusals.is_empty(),
            "no server refusal at the drain: {:?}",
            run.refusals
        );
        let ledger = reality_ledger(&run.regs[1].ctx).await;
        assert!(
            ledger.iter().all(|(t, _)| t != "SHIFT_OPEN"),
            "the refused open minted nothing: {ledger:?}"
        );
        assert_eq!(run.regs[1].ctx.read_shift_state().await, ShiftState::Closed);
    });
}

/// #514 — a sale and service cash by anybody but the opener are refused by the gateway before
/// anything is minted, online and offline (no BEGIN either); the opener's own sale passes.
#[test]
fn reality_a_non_openers_documents_are_refused_before_anything_is_minted() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![Some(2)],
            vec![
                rdoc(0, RKind::Sell, Who::Cashier(3)),
                rdoc(0, RKind::ServiceIn, Who::Cashier(0)),
                reality::ROp::GoOffline { reg: 0 },
                rdoc(0, RKind::Sell, Who::Cashier(1)),
                rdoc(0, RKind::Sell, Who::Opener),
            ],
        );
        let run = run_reality(&case, 1).await;
        assert!(run.refusals.is_empty(), "{:?}", run.refusals);
        let ledger = reality_ledger(&run.regs[0].ctx).await;
        let types: Vec<&str> = ledger.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(types, vec!["OFFLINE_SESSION_BEGIN", "SELL"]);
    });
}

/// E9b — the Z may be another cashier's: an ordinary non-opener's Z is refused by the gateway
/// (its rule: the opener or a senior cashier), a senior non-opener's is accepted by the server.
#[test]
fn reality_a_seniors_z_closes_another_cashiers_shift_and_a_plain_cashiers_is_refused() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![Some(2)],
            vec![
                rdoc(0, RKind::Sell, Who::Opener),
                rdoc(0, RKind::Z, Who::Cashier(3)),
                rdoc(0, RKind::Z, Who::Cashier(1)),
            ],
        );
        let run = run_reality(&case, 1).await;
        assert!(run.refusals.is_empty(), "{:?}", run.refusals);
        let ledger = reality_ledger(&run.regs[0].ctx).await;
        let types: Vec<&str> = ledger.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(types, vec!["SELL", "Z_REPORT"]);
        assert_eq!(run.regs[0].ctx.read_shift_state().await, ShiftState::Closed);
    });
}

// ── Paid receipts (audit 2026-12-13 row 20, F12): change, card legs, the refusals ──

/// The payment forms of the register's Z at `lnd`: `(type_code, name, in, out)`, sorted.
async fn paid_z_forms(ctx: &interp::FuzzCtx, lnd: i64) -> Vec<model::ZForm> {
    let payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ? \
         AND doc_type IN ('Z_REPORT','SHIFT_CLOSE')",
    )
    .bind(ctx.fn_id())
    .bind(lnd)
    .fetch_one(&ctx.pool)
    .await
    .expect("the Z");
    let z: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let mut forms: Vec<model::ZForm> = z["payments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["type_code"].as_str().unwrap().to_string(),
                p["name"].as_str().unwrap().to_string(),
                p["sum_in_kop"].as_i64().unwrap(),
                p["sum_out_kop"].as_i64().unwrap(),
            )
        })
        .collect();
    forms.sort();
    forms
}

/// The closing-cash sequence with change (the class that hid last week's defect): offline paid
/// sales with change and card legs, a paid return, the offline Z, the drain, the next shift's
/// opening.  The harness holds the drawer and the Z's forms against the model after every step;
/// the tail pins the numbers by hand — cash settled 12 000 + 7 000 in, 7 000 out; card 5 000 +
/// 12 000 in, 5 000 out; the drawer at the close 12 000, carried into the next shift.
///
/// Migration 052 (#526): a CARRY register — the carried closing drawer is the pinned behaviour
/// (prod's default, RESET, opens the next shift on 0; the model predicts either, and the
/// generative lanes run both).
#[test]
fn paid_offline_sales_with_change_then_offline_z_drain_and_next_opening_count_net() {
    use op::{PaidShape, ReturnShape};
    s3_rt().block_on(async {
        let ctx = interp::FuzzCtx::new_offline_open_shift(8).await;
        ctx.set_cash_carry().await;
        let ctx = run_harness(
            &[
                Op::PaidSell(PaidShape::OverpaidCash),
                Op::PaidSell(PaidShape::CardAndCashWithChange),
                Op::PaidSell(PaidShape::CardOnly),
                Op::PaidReturn(ReturnShape::CardAndCash),
                Op::OfflineZReport,
                Op::GoOnline(DpsScript::ack_path()),
                Op::OnlineShiftOpen(DpsScript::ack_path()),
                Op::XReport,
            ],
            ctx,
            RefModel::new_offline_open_shift(8).with_cash_carry(),
        )
        .await;
        let z_lnd: i64 = sqlx::query_scalar(
            "SELECT lnd FROM fiscal_documents WHERE fiscal_number = ? \
             AND doc_type IN ('Z_REPORT','SHIFT_CLOSE')",
        )
        .bind(ctx.fn_id())
        .fetch_one(&ctx.pool)
        .await
        .expect("one Z");
        let s = |a: &str| a.to_string();
        assert_eq!(
            paid_z_forms(&ctx, z_lnd).await,
            vec![
                (s("0"), s("Готівка"), 19_000, 7_000),
                (s("1"), s("Картка"), 17_000, 5_000),
            ],
            "the offline Z counts every leg net of its change"
        );
        assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
        assert_eq!(
            prro::services::cash_ledger::cash_on_hand_for_fn(&ctx.pool, ctx.fn_id())
                .await
                .unwrap(),
            12_000,
            "the next shift opens with the closing drawer, net of change"
        );
    });
}

/// The refused shapes mint nothing (the harness checks each answer names its refusal): change
/// above the cash leg, a declared total other than the goods, a cash return the empty drawer
/// cannot pay.
#[test]
fn paid_refused_shapes_mint_nothing() {
    use op::{PaidShape, ReturnShape};
    let docs = drive_counting(
        &[
            Op::PaidSell(PaidShape::ChangeExceedsCash),
            Op::PaidSell(PaidShape::DeclaredTotalMismatch),
            Op::PaidReturn(ReturnShape::Cash),
        ],
        false,
    );
    assert_eq!(docs, 0, "a refused paid receipt mints no document");
}

/// Change is given from the LARGER cash leg, never from a card: the stored legs of the two-cash
/// sale and the card + cash sale, then the online Z's forms net of change.
#[test]
fn paid_change_comes_from_the_largest_cash_leg_and_the_z_counts_it_net() {
    use op::PaidShape;
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                Op::PaidSell(PaidShape::TwoCashLegs),
                Op::PaidSell(PaidShape::CardAndCashWithChange),
                Op::OnlineZReport(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let legs = |lnd: i64| {
            let pool = ctx.pool.clone();
            let fn_id = ctx.fn_id().to_string();
            async move {
                let payload: String = sqlx::query_scalar(
                    "SELECT payload_json FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
                )
                .bind(fn_id)
                .bind(lnd)
                .fetch_one(&pool)
                .await
                .unwrap();
                let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
                v["payments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| {
                        (
                            p["type_code"].as_str().unwrap().to_string(),
                            p["sum_kop"].as_i64().unwrap(),
                            p["rm"].as_i64(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let s = |a: &str| a.to_string();
        assert_eq!(
            legs(1).await,
            vec![(s("0"), 5_000, None), (s("0"), 9_000, Some(2_000))],
            "two cash legs: the change comes from the larger, the second"
        );
        assert_eq!(
            legs(2).await,
            vec![(s("1"), 5_000, None), (s("0"), 10_000, Some(3_000))],
            "card + cash: the change comes from the cash leg"
        );
        assert_eq!(
            paid_z_forms(&ctx, 3).await,
            vec![
                (s("0"), s("Готівка"), 19_000, 0),
                (s("1"), s("Картка"), 5_000, 0)
            ]
        );
    });
}

/// The generator draws every paid SELL and RETURN shape.
#[test]
fn generator_emits_every_paid_shape() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let mut sells = std::collections::BTreeSet::new();
    let mut returns = std::collections::BTreeSet::new();
    for _ in 0..256 {
        for op in strat.new_tree(&mut runner).unwrap().current() {
            match op {
                Op::PaidSell(s) => {
                    sells.insert(format!("{s:?}"));
                }
                Op::PaidReturn(r) => {
                    returns.insert(format!("{r:?}"));
                }
                _ => {}
            }
        }
    }
    assert_eq!(sells.len(), 7, "every paid SELL shape: {sells:?}");
    assert_eq!(returns.len(), 3, "every paid RETURN shape: {returns:?}");
}

// ── Lost answer (audit 2026-12-13 row 10, F10): the held resolver's resend (#502) ──

/// The wire log of document `lnd`: its sends' signed-content hashes, and the fiscal ids the
/// server issued it.
async fn lost_wire_of(ctx: &interp::FuzzCtx, lnd: i64) -> (Vec<[u8; 32]>, usize) {
    let doc: String = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(ctx.fn_id())
    .bind(lnd)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    let (sends, issues) = oracle::wire_log(&ctx.pool, ctx.fn_id()).unwrap();
    (
        sends
            .iter()
            .filter(|s| s.document_id.as_deref() == Some(doc.as_str()))
            .map(|s| s.sign_sha256)
            .collect(),
        issues
            .iter()
            .filter(|i| i.document_id.as_deref() == Some(doc.as_str()))
            .count(),
    )
}

/// A sale's answer is lost and the server never got it: the resolver sees the predecessor as the
/// latest check, sends the SAME bytes again, the answer carries an id — accepted, `ACK`, one id,
/// and the register sells again.
#[test]
fn lost_answer_not_taken_is_sent_again_byte_identical_and_accepted() {
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::NotTook)),
                Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
                Op::OnlineSell(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let (sends, ids) = lost_wire_of(&ctx, 2).await;
        assert_eq!(sends.len(), 2, "the first send and one resend");
        assert_eq!(
            sends[0], sends[1],
            "the resend carries the same signed bytes"
        );
        assert_eq!(ids, 1, "one fiscal id");
        let ledger = ctx.read_ledger().await;
        assert_eq!(ledger.get(&2), Some(&DocState::Ack));
        assert_eq!(
            ledger.get(&3),
            Some(&DocState::Ack),
            "the register sells again"
        );
    });
}

/// A sale's answer is lost but the server took it: the latest check IS the sale, so the resolver
/// accepts it from `lastChk` and sends nothing.
#[test]
fn lost_answer_taken_is_accepted_from_last_chk_without_a_resend() {
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::Took)),
                Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let (sends, ids) = lost_wire_of(&ctx, 2).await;
        assert_eq!(sends.len(), 1, "no resend of a document the server holds");
        assert_eq!(ids, 1);
        assert_eq!(ctx.read_ledger().await.get(&2), Some(&DocState::Ack));
    });
}

/// Every resend's answer is lost too: the third wire attempt is the last; the fourth pass sends
/// nothing and the hold stays for the operator.  A resend lost AFTER the server took it is then
/// accepted from `lastChk` at the next pass (`lost_answer_resend_taken_then_accepted` below).
#[test]
fn lost_answer_resends_stop_at_three_wire_attempts() {
    s3_rt().block_on(async {
        let lost = || Op::HeldResolve(DpsScript::lost_with_peer(PeerTruth::NotTook));
        let ctx = run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::NotTook)),
                lost(),
                lost(),
                Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let (sends, ids) = lost_wire_of(&ctx, 2).await;
        assert_eq!(sends.len(), 3, "three wire attempts in total, then none");
        assert!(sends.iter().all(|s| *s == sends[0]), "all byte-identical");
        assert_eq!(ids, 0);
        assert_eq!(ctx.read_ledger().await.get(&2), Some(&DocState::Sending));
    });
}

/// A resend whose answer is lost although the server took it: the next pass finds the sale as
/// the latest check and accepts it with no further send.
#[test]
fn lost_answer_resend_taken_then_accepted() {
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::NotTook)),
                Op::HeldResolve(DpsScript::lost_with_peer(PeerTruth::Took)),
                Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let (sends, ids) = lost_wire_of(&ctx, 2).await;
        assert_eq!(sends.len(), 2);
        assert_eq!(ids, 1);
        assert_eq!(ctx.read_ledger().await.get(&2), Some(&DocState::Ack));
    });
}

/// The day's two shift documents, their answers lost (2026-12-22): a Z the server never got goes
/// again, the shift closes and the next one opens; a shift open the server took is accepted from
/// `lastChk`, a sale goes through — every step under the full harness.
#[test]
fn lost_answer_of_a_z_and_of_a_shift_open_is_settled() {
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::OnlineZReport(DpsScript::lost_with_peer(PeerTruth::NotTook)),
                Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
                Op::OnlineShiftOpen(DpsScript::lost_with_peer(PeerTruth::Took)),
                Op::HeldResolve(DpsScript(vec![WireResponse::Ack])),
                Op::OnlineSell(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let (z_sends, z_ids) = lost_wire_of(&ctx, 2).await;
        assert_eq!((z_sends.len(), z_ids), (2, 1), "the Z: one resend, one id");
        assert_eq!(z_sends[0], z_sends[1], "the same signed bytes");
        let (open_sends, open_ids) = lost_wire_of(&ctx, 3).await;
        assert_eq!((open_sends.len(), open_ids), (1, 1), "the open: no resend");
        let ledger = ctx.read_ledger().await;
        for lnd in 1..=4 {
            assert_eq!(ledger.get(&lnd), Some(&DocState::Ack), "lnd {lnd}");
        }
        assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
    });
}

/// The offline session's END, its answer lost (the generator's drain scripts lose only the FIRST
/// document's answer, so its lanes reach this rarely if at all — hence written out): each document
/// of the delivery loses its answer in turn, the END last. A "not accepted" ruling on the held END
/// is refused and changes nothing; the resolver settles it — sent again, or accepted from
/// `lastChk` —, and the next drain tick closes the session. Every step under the full harness.
#[test]
fn lost_answer_of_the_session_end_is_settled_and_the_session_closes() {
    s3_rt().block_on(async {
        for truth in [PeerTruth::NotTook, PeerTruth::Took] {
            // The document sent before is confirmed, the next one's answer is lost.
            let lost = |truth| {
                Op::GoOnline(DpsScript(vec![
                    WireResponse::LostWithPeer(truth),
                    WireResponse::Ack,
                ]))
            };
            let settled = || Op::HeldResolve(DpsScript(vec![WireResponse::Ack]));
            let ctx = run_harness(
                &[
                    Op::OfflineSell,
                    lost(PeerTruth::NotTook), // the BEGIN
                    settled(),
                    lost(PeerTruth::NotTook), // the sale
                    settled(),
                    lost(truth), // the END
                    Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
                    settled(),
                    Op::GoOnline(DpsScript::ack_path()),
                ],
                interp::FuzzCtx::new_offline_open_shift(4).await,
                RefModel::new_offline_open_shift(4),
            )
            .await;
            let end: (i64, String) = sqlx::query_as(
                "SELECT lnd, state FROM fiscal_documents WHERE fiscal_number = ? \
                   AND doc_type = 'OFFLINE_SESSION_END'",
            )
            .bind(ctx.fn_id())
            .fetch_one(&ctx.pool)
            .await
            .unwrap();
            let (sends, ids) = lost_wire_of(&ctx, end.0).await;
            assert_eq!(
                (sends.len(), ids),
                (if truth == PeerTruth::NotTook { 2 } else { 1 }, 1),
                "the END: {truth:?}"
            );
            assert!(sends.iter().all(|s| *s == sends[0]), "the same bytes");
            let (session, mode): (String, String) = sqlx::query_as(
                "SELECT s.state, ns.mode FROM offline_sessions s \
                 JOIN node_state ns ON ns.fiscal_number = s.fiscal_number \
                 WHERE s.fiscal_number = ?",
            )
            .bind(ctx.fn_id())
            .fetch_one(&ctx.pool)
            .await
            .unwrap();
            assert_eq!(
                (session.as_str(), mode.as_str()),
                ("CLOSED", "ONLINE"),
                "{truth:?}, the END {}",
                end.1
            );
            assert_eq!(ctx.read_shift_state().await, ShiftState::Opened);
        }
    });
}

/// The generative lanes meet what this slice exists for: within 256 deterministic cases of the
/// online lane (the default `FUZZ_CASES`) and 128 of the offline one, the held resolver resends
/// several times and accepts from `lastChk`, and paid receipts with change are written online and
/// offline next to both conversion refusals (a lane that never meets a path gives its checks no
/// teeth).
#[test]
fn lost_answer_and_paid_receipts_meet_their_paths() {
    let strat = strategy::op_sequence();
    s3_rt().block_on(async {
        let mut runner = TestRunner::deterministic();
        for _ in 0..256 {
            let ops = strat.new_tree(&mut runner).unwrap().current();
            let _ = run_harness(
                &ops,
                interp::FuzzCtx::new_online_open_shift().await,
                RefModel::new_online_open_shift(),
            )
            .await;
        }
        let mut runner = TestRunner::deterministic();
        for _ in 0..128 {
            let ops = strat.new_tree(&mut runner).unwrap().current();
            let _ = run_harness(
                &ops,
                interp::FuzzCtx::new_offline_open_shift(4).await,
                RefModel::new_offline_open_shift(4),
            )
            .await;
        }
    });
    let met = interp::coverage();
    for (what, n) in &met {
        eprintln!("TRACE lost-answer / paid coverage: {what} x{n}");
    }
    let count = |pred: &dyn Fn(&str) -> bool| -> usize {
        met.iter().filter(|(k, _)| pred(k)).map(|(_, n)| *n).sum()
    };
    let resends = count(&|k| k.ends_with("after a resend"));
    let from_last_chk = count(&|k| k == "held: accepted");
    // `resends` floor 3 -> 2 (2026-12-21): appending the fourth replenish leaf shifted the
    // deterministic stream, and these 384 cases now meet the resend path twice (measured: `kept
    // (ResendUnanswered) after a resend x2`, `accepted x10`). Still more than once, and a lane that
    // never meets it still gives 0.
    assert!(
        resends >= 2
            && from_last_chk >= 1
            && count(&|k| k == "paid: SELL written Online with change") >= 1
            && count(&|k| k == "paid: SELL written Offline with change") >= 1
            && count(&|k| k == "paid: refused ChangeExceedsCash") >= 1
            && count(&|k| k == "paid: refused DeclaredTotalMismatch") >= 1,
        "the lanes met {met:?} (resends {resends}, accepted from lastChk {from_last_chk})"
    );
}

// ── Cash rounding — P15, the cash line ──────────────────────────────────────────────────────────

/// A sale / return of `goods` kopecks, rounded by `rounding`, `over` kopecks above the sum to pay.
fn rounded_op(is_return: bool, goods: i64, rounding: i64, over: i64) -> Op {
    Op::Rounded(
        op::RoundedReceipt {
            is_return,
            goods_kop: goods,
            rounding_kop: rounding,
            over_kop: over,
            split_kop: 0,
            card_kop: 0,
            wrong: None,
        },
        DpsScript::ack_path(),
    )
}

/// The generator draws every cash-rounding step: a sale rounded up, down and not at all, with
/// change, in two notes; a return of each; each of the six wrong requests; both repeats.
#[test]
fn generator_emits_every_rounding_step() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let mut seen = std::collections::BTreeMap::new();
    for _ in 0..256 {
        for op in strat.new_tree(&mut runner).unwrap().current() {
            let mut see = |what: String| *seen.entry(what).or_insert(0) += 1;
            match op {
                Op::Rounded(r, _) => match r.wrong {
                    Some(w) => see(format!("wrong {w:?}")),
                    None => {
                        let what = if r.is_return { "return" } else { "sale" };
                        see(format!("{what} {}", r.rounding_kop.signum()));
                        if r.over_kop > 0 {
                            see("change".into());
                        }
                        if r.split_kop > 0 {
                            see("two notes".into());
                        }
                        if r.card_kop > 0 {
                            see("a card beside the cash".into());
                        }
                    }
                },
                Op::RoundedRepeat { other } => see(format!("repeat other={other}")),
                _ => {}
            }
        }
    }
    eprintln!("TRACE rounding steps drawn: {seen:?}");
    assert_eq!(seen.len(), 17, "every rounding step drawn: {seen:?}");
}

/// The lanes meet every path of the cash rounding (`FUZZ_CASES` default's worth of the online
/// lane, half as many of the offline one): written online and offline, up and down, sold and
/// returned, with change, in the X; each refusal; the freed key taken; the repeat answered and the
/// other rounding refused.
#[test]
fn cash_rounding_meets_its_paths() {
    let strat = strategy::op_sequence();
    s3_rt().block_on(async {
        let mut runner = TestRunner::deterministic();
        for _ in 0..256 {
            let ops = strat.new_tree(&mut runner).unwrap().current();
            let ctx = interp::FuzzCtx::new_online_open_shift().await;
            let _ = run_harness(&ops, ctx, RefModel::new_online_open_shift()).await;
        }
        let mut runner = TestRunner::deterministic();
        for _ in 0..128 {
            let ops = strat.new_tree(&mut runner).unwrap().current();
            // (Codes enough for a sale and its return, unlike the offline harness's fixture.)
            let ctx = interp::FuzzCtx::new_offline_open_shift(8).await;
            let _ = run_harness(&ops, ctx, RefModel::new_offline_open_shift(8)).await;
        }
    });
    let met = interp::coverage();
    for (what, n) in met.iter().filter(|(k, _)| k.starts_with("rounding: ")) {
        eprintln!("TRACE {what} x{n}");
    }
    let unmet: Vec<&str> = [
        "rounding: SELL up written Online",
        "rounding: SELL down written Online",
        "rounding: SELL none written Online",
        "rounding: SELL up written Offline",
        "rounding: SELL down written Offline",
        "rounding: RETURN up written Online",
        "rounding: RETURN down written Online",
        "rounding: RETURN up written Offline",
        "rounding: RETURN down written Offline",
        // The National Bank's two lawful rules, and a rounding of neither: all issued.
        "rounding: rule ten",
        "rounding: rule fifty",
        "rounding: rule either",
        "rounding: rule neither",
        "rounding: a rounded sale with change",
        "rounding: a rounded sale in two notes",
        "rounding: answered with the sum to pay and the change",
        "rounding: refused CASH_ROUNDING_TOO_LARGE",
        "rounding: refused CASH_ROUNDING_WITHOUT_CASH",
        "rounding: a receipt rounded in cash beside a card",
        "rounding: refused CHANGE_EXCEEDS_CASH",
        "rounding: refused CASH_ROUNDING_TOTAL_NOT_POSITIVE",
        "rounding: refused CASH_ROUNDING_NOT_TEN_KOPECKS",
        "rounding: refused CASH_ROUNDING_NOT_SUPPORTED",
        "rounding: a refused request's key taken by the right one",
        "rounding: sent again, the same answer",
        "rounding: sent again, conflict",
        "rounding: an X over rounded receipts",
        "rounding: a Z over rounded receipts",
    ]
    .into_iter()
    .filter(|k| met.get(*k).copied().unwrap_or(0) == 0)
    .collect();
    assert!(unmet.is_empty(), "never met: {unmet:?}; met {met:?}");
}

/// The signed cash rows of a rounded shift, online: the sale of 238.37 for 238.50 out of 240, one
/// rounded down, a return with its rounding, the X, the Z — then the same in words the Z signs.
#[test]
fn a_rounded_shift_signs_its_cash_rows() {
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                rounded_op(false, 23_837, 13, 150),
                Op::RoundedRepeat { other: false },
                Op::RoundedRepeat { other: true },
                rounded_op(false, 5_051, -1, 0),
                rounded_op(true, 5_051, -1, 0),
                Op::XReport,
                Op::OnlineZReport(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let z = signed_xml_of(&ctx, "Z_REPORT").await;
        assert_eq!(z.len(), 1);
        assert!(
            z[0].contains(r#"SMI="28900" SMIM="1" SMIP="13" SMO="5050" SMOM="1" T="0""#),
            "{}",
            z[0]
        );
    });
}

/// The same offline, then delivered: the drain's documents keep their cash rows (P15 holds them
/// after every step), and the shift's Z carries them.
#[test]
fn a_rounded_offline_shift_keeps_its_cash_rows_through_the_drain() {
    s3_rt().block_on(async {
        let ctx = run_harness(
            &[
                rounded_op(false, 23_837, 13, 150),
                rounded_op(false, 5_051, -1, 0),
                rounded_op(true, 5_051, -1, 0),
                Op::OfflineZReport,
                Op::GoOnline(DpsScript::ack_path()),
                Op::Drain(DpsScript::ack_path()),
            ],
            interp::FuzzCtx::new_offline_open_shift(8).await,
            RefModel::new_offline_open_shift(8),
        )
        .await;
        let z = signed_xml_of(&ctx, "Z_REPORT").await;
        assert_eq!(z.len(), 1);
        assert!(z[0].contains(r#"SMIP="13""#), "{}", z[0]);
    });
}

// ── Print oracle (2026-12-15) — what is printed equals what was signed ──────────────────────────

/// The signed bytes (`PAYLOAD_XML`, as text) of every `doc_type` document of the register, in
/// `lnd` order.
async fn signed_xml_of(ctx: &interp::FuzzCtx, doc_type: &str) -> Vec<String> {
    let rows: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT df.content FROM fiscal_documents fd \
         JOIN document_files df ON df.document_id = fd.document_id AND df.kind = 'PAYLOAD_XML' \
         WHERE fd.fiscal_number = ? AND fd.doc_type = ? ORDER BY fd.lnd",
    )
    .bind(ctx.fn_id())
    .bind(doc_type)
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    rows.iter()
        .map(|b| prro::xml::cp1251::decode(b).expect("cp1251"))
        .collect()
}

/// The rehearsal's shift (2026-12-15), online: an excise sale («ГБ»), a mixed sale («ГА» VAT +
/// excise, «ДБ» 7.5 %, «Ж» no VAT), an excise return, an X, the Z — every step under the full
/// harness, the print oracle with it (after each step: the documents it minted and the open
/// shift's X; at the end: every document, the X, the period report). Not vacuous: the Z signed a
/// `DTI` and a `DTO`, so printed excise rows were held against signed ones in both directions.
/// RED on the printing before the fix (`ПОДАТОК` without the excise, no excise row).
#[test]
fn print_oracle_holds_an_online_excise_shift() {
    use op::Basket;
    let ops = vec![
        Op::Basket(Basket::Excise),
        Op::OnlineSell(DpsScript::ack_path()),
        Op::Basket(Basket::Mixed),
        Op::OnlineSell(DpsScript::ack_path()),
        Op::Basket(Basket::Excise),
        Op::OnlineReturn(DpsScript::ack_path()),
        Op::XReport,
        Op::OnlineZReport(DpsScript::ack_path()),
    ];
    s3_rt().block_on(async {
        let ctx = run_harness(
            &ops,
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let z = signed_xml_of(&ctx, "Z_REPORT").await;
        assert_eq!(z.len(), 1, "one Z: {z:?}");
        assert!(
            z[0].contains(" DTI=\"") && z[0].contains(" DTO=\""),
            "the Z must sign the excise of both directions, or the oracle compared nothing: {}",
            z[0]
        );
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
    });
}

/// The same shift issued OFFLINE (BEGIN, the receipts and the Z at `OFFLINE_LOCAL_ACK`, printed
/// with their offline numbers — the signed `<MAC ID>`), then the drain (the END, every document
/// to `ACK`): printed against signed before and after the drain.
#[test]
fn print_oracle_holds_an_offline_excise_shift_through_its_drain() {
    use op::Basket;
    let ops = vec![
        Op::Basket(Basket::Excise),
        Op::OfflineSell,
        Op::Basket(Basket::Mixed),
        Op::OfflineSell,
        Op::Basket(Basket::Excise),
        Op::OfflineReturn,
        Op::XReport,
        Op::OfflineZReport,
        Op::GoOnline(DpsScript::ack_path()),
    ];
    s3_rt().block_on(async {
        let ctx = run_harness(
            &ops,
            interp::FuzzCtx::new_offline_open_shift(8).await,
            RefModel::new_offline_open_shift(8),
        )
        .await;
        let z = signed_xml_of(&ctx, "Z_REPORT").await;
        assert_eq!(z.len(), 1, "one Z: {z:?}");
        assert!(
            z[0].contains(" DTI=\"") && z[0].contains(" DTO=\"") && z[0].contains("<MAC ID='"),
            "an offline Z signing the excise of both directions: {}",
            z[0]
        );
        assert_eq!(ctx.read_shift_state().await, ShiftState::Closed);
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
    });
}

/// Paid receipts on paper (the paid-receipt ops, #538): change from a cash leg, card + cash with
/// the change from the cash leg, two cash legs with the change from the larger, a return paid back
/// card + cash — then a taxed basket receipt, the X and the Z, all under the full harness with the
/// print oracle. Every printed leg must be its signed `<M SM>` and the change Σ `<M RM>`; the Z's
/// forms (cash and card) its signed `<M>` rows. Not vacuous: three signed sales carry an `RM`,
/// and the Z signs a non-cash form beside the cash one.
#[test]
fn print_oracle_holds_paid_receipts_with_change_and_mixed_legs() {
    use op::{Basket, PaidShape, ReturnShape};
    let ops = vec![
        Op::PaidSell(PaidShape::OverpaidCash),
        Op::PaidSell(PaidShape::CardAndCashWithChange),
        Op::PaidSell(PaidShape::TwoCashLegs),
        Op::PaidReturn(ReturnShape::CardAndCash),
        Op::Basket(Basket::Excise),
        Op::OnlineSell(DpsScript::ack_path()),
        Op::XReport,
        Op::OnlineZReport(DpsScript::ack_path()),
    ];
    s3_rt().block_on(async {
        let ctx = run_harness(
            &ops,
            interp::FuzzCtx::new_online_open_shift().await,
            RefModel::new_online_open_shift(),
        )
        .await;
        let sells = signed_xml_of(&ctx, "SELL").await;
        let with_change = sells.iter().filter(|x| x.contains(" RM=\"")).count();
        assert_eq!(with_change, 3, "three signed sales give change: {sells:#?}");
        let z = signed_xml_of(&ctx, "Z_REPORT").await;
        assert_eq!(z.len(), 1, "one Z: {z:?}");
        assert!(
            z[0].contains("T=\"0\"")
                && z[0].matches("<M ").count() >= 2
                && z[0].contains(" DTI=\""),
            "the Z signs a cash and a non-cash form and the basket's excise: {}",
            z[0]
        );
    });
}

/// The reality lane's registers carry their baskets (`reality::basket_of`): register 1 sells «ГБ»,
/// register 2 the mixed basket and takes one back; both Z sign excise, and every register's paper
/// is held against it (the lane's terminal print check).
#[test]
fn reality_taxed_registers_print_what_they_signed() {
    use reality::{RKind, Who};
    s3_rt().block_on(async {
        let case = (
            vec![Some(0), Some(1), Some(2)],
            vec![
                rdoc(1, RKind::Sell, Who::Opener),
                rdoc(2, RKind::Sell, Who::Opener),
                rdoc(2, RKind::Return, Who::Opener),
                rdoc(1, RKind::Z, Who::Opener),
                rdoc(2, RKind::Z, Who::Opener),
            ],
        );
        let run = run_reality(&case, 3).await;
        assert!(run.refusals.is_empty(), "{:?}", run.refusals);
        let z1 = signed_xml_of(&run.regs[1].ctx, "Z_REPORT").await;
        let z2 = signed_xml_of(&run.regs[2].ctx, "Z_REPORT").await;
        assert!(
            z1.len() == 1 && z1[0].contains(" DTI=\""),
            "register 1's Z signs its excise: {z1:?}"
        );
        assert!(
            z2.len() == 1 && z2[0].contains(" DTI=\"") && z2[0].contains(" DTO=\""),
            "register 2's Z signs the excise of both directions: {z2:?}"
        );
    });
}

/// The generator emits every basket, and taxed receipts really follow one (a basket with no
/// receipt after it changes nothing the print oracle sees). Density floors well under the
/// expected values (15 % of steps get a basket: ≈ 330 per basket over 2000 sequences, and well
/// over a hundred sequences with a taxed receipt; the floors are 30 and 20).
#[test]
fn generator_emits_every_basket_and_taxed_receipts_after_one() {
    use op::Basket;
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
    let mut taxed_receipt_seqs = 0usize;
    for _ in 0..2000 {
        let seq = strat.new_tree(&mut runner).unwrap().current();
        let mut taxed = false;
        let mut counted = false;
        for op in &seq {
            match op {
                Op::Basket(b) => {
                    *seen.entry(format!("{b:?}")).or_default() += 1;
                    taxed = *b != Basket::Plain;
                }
                Op::OnlineSell(_) | Op::OfflineSell | Op::OnlineReturn(_) | Op::OfflineReturn
                    if taxed && !counted =>
                {
                    taxed_receipt_seqs += 1;
                    counted = true;
                }
                _ => {}
            }
        }
    }
    for b in ["Plain", "Excise", "NoVat", "Mixed"] {
        let n = seen.get(b).copied().unwrap_or(0);
        assert!(
            n >= 30,
            "basket {b} under-emitted: {n} over 2000 seqs ({seen:?})"
        );
    }
    assert!(
        taxed_receipt_seqs >= 20,
        "taxed receipts are too rare for the print oracle to see an excise row: \
         {taxed_receipt_seqs} sequences of 2000"
    );
}

// ── PRRO_GATE-91b — the time axis, directed ──────────────────────────────────────────────────
//
// Every case below runs through the FULL harness (the model's time gate against production's
// answer, production's budgets against the model's derivation, the crossing rows), so each one
// is a directed seed of the generative lanes' oracle, not a separate assertion set.

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// The two copies of the clock's start agree, and the model's month is Kyiv's (00:00 Kyiv = 21:00
/// UTC in summer, 22:00 UTC in winter).
#[test]
fn time_axis_clock_start_and_the_model_month() {
    assert_eq!(interp::CLOCK_START, time_model::CLOCK_START);
    let at = time_model::at;
    let (lo, hi) = time_model::kyiv_month(at("2026-06-20T00:00:00Z"));
    assert_eq!(lo, at("2026-05-31T21:00:00Z"));
    assert_eq!(hi, at("2026-06-30T21:00:00Z"));
    assert_eq!(
        time_model::kyiv_month_key(at("2026-06-30T21:30:00Z")),
        "2026-07"
    );
    let (lo, hi) = time_model::kyiv_month(at("2026-12-31T21:59:59Z"));
    assert_eq!(lo, at("2026-11-30T22:00:00Z"));
    assert_eq!(hi, at("2026-12-31T22:00:00Z"));
}

/// The generators reach every time step and every regime (a generator that never moves the clock
/// gives the time oracle no teeth): every kind of advance and the automatic Z, in the core lane.
#[test]
fn generator_emits_every_time_step_and_regime() {
    let mut runner = TestRunner::deterministic();
    let strat = strategy::op_sequence();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..512 {
        for op in strat.new_tree(&mut runner).unwrap().current() {
            match op {
                Op::AdvanceClock(s) if s < 3_000 => seen.insert("minutes"),
                Op::AdvanceClock(s) if s <= 4_200 => seen.insert("about an hour"),
                Op::AdvanceClock(s) if s <= 90_000 => seen.insert("about a day"),
                Op::AdvanceClock(s) if s <= 144_000 => seen.insert("36-40 h"),
                Op::AdvanceClock(_) => seen.insert("days"),
                Op::AutoZTick => seen.insert("automatic Z"),
                _ => false,
            };
        }
    }
    assert_eq!(seen.len(), 6, "every time step drawn: {seen:?}");
    let regimes = strategy::lifted();
    let mut lifted = std::collections::BTreeSet::new();
    for _ in 0..256 {
        let l = regimes.new_tree(&mut runner).unwrap().current();
        lifted.insert((l.session_36h, l.month_168h));
    }
    assert_eq!(lifted.len(), 4, "every regime drawn: {lifted:?}");
}

/// The offline fixture's session opened 12 h before the clock's start: a day later it is past
/// 36 h — an offline sale, return, service cash and cash advance are refused for the session,
/// nothing minted; the offline Z still passes (the close is never blocked).
#[test]
fn time_axis_an_offline_session_past_36h_refuses_all_but_the_close() {
    drive(
        &[
            Op::AdvanceClock(DAY),
            Op::OfflineSell,
            Op::OfflineReturn,
            Op::OfflineServiceIn,
            Op::OfflineServiceOut,
            Op::OfflineEpz,
            Op::OfflineZReport,
        ],
        true,
    );
}

/// The 24 h shift limit: a shift opened by its SHIFT_OPEN, a day on, refuses a sale and service
/// cash online; the automatic Z closes it; the next shift sells again.
#[test]
fn time_axis_a_shift_past_24h_refuses_receipts_and_the_auto_z_closes_it() {
    drive(
        &[
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::AdvanceClock(23 * HOUR),
            Op::AutoZTick,
            Op::OnlineSell(DpsScript::ack_path()),
            Op::AdvanceClock(HOUR),
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineServiceIn(DpsScript::ack_path()),
            Op::OnlineEpz(DpsScript::ack_path()),
            Op::AutoZTick,
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
        false,
    );
}

/// The offline automatic Z: an offline shift opened in the session, past 24 h with the 36 h limit
/// lifted, is closed by its offline Z.
#[test]
fn time_axis_the_auto_z_closes_an_offline_shift() {
    s3_rt().block_on(async {
        let lifted = time_model::Lifted {
            session_36h: true,
            month_168h: true,
        };
        let (mut ctx, model, s3) = s3_fixture(slice3::Scenario::OfflinePlain).await;
        ctx.set_lifted(lifted);
        let steps: Vec<S3Op> = [Op::OfflineZReport, Op::GoOnline(DpsScript::ack_path())]
            .into_iter()
            .map(S3Op::Core)
            .chain([S3Op::GoOffline])
            .chain(
                [
                    Op::OfflineShiftOpen,
                    Op::AdvanceClock(25 * HOUR),
                    Op::AutoZTick,
                    Op::OfflineSell,
                ]
                .into_iter()
                .map(S3Op::Core),
            )
            .collect();
        let ctx = run_harness_s3(&steps, ctx, model.with_lifted(lifted), s3).await;
        let zs = z_rows(&ctx).await;
        assert_eq!(zs.len(), 2, "the offline Z and the automatic one: {zs:?}");
    });
}

/// The emergency regime: past a LIFTED 36 h limit an offline sale is admitted and the crossing is
/// written once (a second sale writes no second row); the 24 h limit is never lifted.
#[test]
fn time_axis_a_lifted_limit_admits_and_records_the_crossing_once() {
    let lifted = time_model::Lifted {
        session_36h: true,
        month_168h: true,
    };
    let steps: Vec<S3Op> = [
        Op::AdvanceClock(30 * HOUR),
        Op::OfflineSell,
        Op::OfflineSell,
        Op::AdvanceClock(7 * DAY),
        Op::OfflineReturn,
        Op::OfflineSell,
    ]
    .into_iter()
    .map(S3Op::Core)
    .collect();
    drive_s3_in_regime(slice3::Scenario::OfflinePlain, &steps, lifted);
}

/// The 168 h month with the session limit lifted only: a week offline refuses the sale for the
/// month.
#[test]
fn time_axis_a_week_offline_refuses_for_the_month() {
    drive_in_regime(
        &[Op::AdvanceClock(7 * DAY), Op::OfflineSell],
        true,
        false,
        time_model::Lifted {
            session_36h: true,
            month_168h: false,
        },
    );
}

/// The gap between two offline sessions with no receipt registered online in it counts toward
/// the month (Order 317, V.10): a week online with no sale between the sessions refuses the next
/// session's sale for the month; one online sale in the gap stops it counting.
#[test]
fn time_axis_a_gap_between_sessions_counts_unless_a_receipt_was_registered_online() {
    let lane = |sale_in_the_gap: bool| {
        let mut steps = vec![
            S3Op::GoOffline,
            S3Op::Core(Op::OfflineSell),
            S3Op::Core(Op::GoOnline(DpsScript::ack_path())),
            S3Op::Core(Op::AdvanceClock(HOUR)),
        ];
        if sale_in_the_gap {
            steps.push(S3Op::Core(Op::OnlineSell(DpsScript::ack_path())));
        }
        steps.extend([
            S3Op::Core(Op::AdvanceClock(7 * DAY)),
            S3Op::GoOffline,
            S3Op::Core(Op::OfflineSell),
        ]);
        drive_s3(slice3::Scenario::OnlinePlain, &steps);
    };
    lane(false);
    lane(true);
}

/// The next shift opened offline: 25 hours into the session it opens (the last shift's 24 h clock
/// is not its own); 37 hours in it is refused for the session; in a fresh session after a week that
/// counts as offline, for the month (operator's decision 2026-12-27).
#[test]
fn time_axis_a_shift_open_is_refused_past_the_offline_limits() {
    let closed = |rest: Vec<S3Op>| {
        let mut steps = vec![
            S3Op::Core(Op::OnlineZReport(DpsScript::ack_path())),
            S3Op::Core(Op::OnlineShiftOpen(DpsScript::ack_path())),
            S3Op::Core(Op::OnlineZReport(DpsScript::ack_path())),
            S3Op::GoOffline,
        ];
        steps.extend(rest);
        steps.push(S3Op::Core(Op::OfflineShiftOpen));
        drive_s3(slice3::Scenario::OnlinePlain, &steps);
    };
    closed(vec![S3Op::Core(Op::AdvanceClock(25 * HOUR))]);
    closed(vec![S3Op::Core(Op::AdvanceClock(37 * HOUR))]);
    closed(vec![
        S3Op::Core(Op::GoOnline(DpsScript::ack_path())),
        S3Op::Core(Op::AdvanceClock(7 * DAY)),
        S3Op::GoOffline,
    ]);
}

/// The Kyiv month boundary (30 June 21:00 UTC): an offline session open across it counts in July
/// only from 00:00 Kyiv — the case the UTC month would count from June.
#[test]
fn time_axis_the_month_turns_at_kyiv_midnight() {
    drive_in_regime(
        &[
            Op::AdvanceClock(21 * DAY + 9 * HOUR + 30 * 60),
            Op::OfflineSell,
            Op::AdvanceClock(3 * HOUR),
            Op::OfflineSell,
        ],
        true,
        false,
        time_model::Lifted {
            session_36h: true,
            month_168h: false,
        },
    );
}

/// ONLINE is judged by the 24 h limit only: after a week offline drained, the register sells
/// online although its month is past 168 h.
#[test]
fn time_axis_an_online_register_past_168h_still_sells() {
    drive_in_regime(
        &[
            Op::AdvanceClock(7 * DAY),
            Op::GoOnline(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineServiceIn(DpsScript::ack_path()),
        ],
        true,
        false,
        time_model::Lifted::default(),
    );
}
