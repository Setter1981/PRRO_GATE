//! Oracle layer 1 — the differential (Task 4).
//!
//! Each op is run through BOTH the reference model (`RefModel::apply`) and the
//! interpreter (`run_op`); the oracle asserts they agree, per the op's
//! CLASSIFICATION:
//!   - `PredictableMutating` → `check_differential` asserts the real ledger
//!     effect matches the model's prediction;
//!   - `ExpectedNoMutation`  → the real op is a typed refusal / no-op (no fiscal
//!     issuance);
//!   - `FaultOrRecovery`     → deferred to Task 5 (the fault oracle owns it).
//!
//! Two load-bearing rules (plan Task 4 "Two constraints"):
//!   1. classification is DERIVED from the model's `ExpectedOutcome` (which
//!      already encodes precondition + outcome type), NOT hard-coded per `Op`
//!      variant — so an out-of-precondition SELL (model → `NoMutation`) is
//!      correctly `ExpectedNoMutation`, never `PredictableMutating`.
//!   2. the seed differential is STRUCTURAL, not byte-equal: the model's seed is
//!      a synthetic per-lnd value, so we assert the seed ADVANCED iff the model
//!      says it did (at the lane-correct point), and that the real doc chains to
//!      the prior REAL tip — never `model.seed_after == real.seed` byte-for-byte.
//!
//! `check_differential` is a PURE function returning `Result` (never panics) so
//! both a match and a mismatch are testable.  The DB is read by the test via
//! `FuzzCtx` accessors, not inside the comparison.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::db::invariant_scan::Violation;
use prro::db::models::enums::{DocState, ShiftState};
use prro::db::models::ids::ShiftId;
use prro::services::cash_ledger::derive_closing_cash;
use prro::services::reconciliation::online_convergence::TickSummary;

use crate::common::scripted_dps::{PeerLedger, WireIssue, WireSend};
use crate::interp::{ObservedDoc, ObservedHeld, ObservedRelease, RealOutcome};
use crate::model::{ExpectedOutcome, HeldWitness, Mutation, ReleasedWitness};

/// The op classification the differential dispatches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpClass {
    /// A deterministic fiscal mutation — differential-matched against the model.
    PredictableMutating,
    /// A TRUE no-op — assert the ledger is ENTIRELY unchanged (no row, no lnd).
    ExpectedNoMutation,
    /// B2 — a refusal that mints a legal NON-ISSUED row (online-reject Rejected /
    /// offline-ack Aborted): assert ≤1 new non-issued row, no issuance (seed +
    /// codes unchanged).  Distinct from `ExpectedNoMutation` (which forbids ANY
    /// new row), so a non-issued row is ACCEPTED here but a leaked row is caught
    /// there.
    ExpectedNoIssuanceRow,
    /// A fault / recovery op — deferred to Task 5 (bounded postcond + re-sync).
    FaultOrRecovery,
    /// CS-3 operator-completion (1b) — a release/refuse op. `run_harness` owns the comparison
    /// (`check_release_witness` + the doc/seed/mode transition), NOT the per-doc differential.
    Release,
    /// bd `PRRO_GATE-hpc` — a T=112 replenish: mutates durable state (code pool + chain seed) while
    /// minting NO document and allocating NO `lnd`.  Its ledger assertions live in `run_harness`
    /// (narrow and asserted, not a blanket exemption from the no-mutation invariants).
    Replenish,
}

/// A differential mismatch — carries a human-readable reason (the fuzzer reports
/// it; the test asserts on `is_err()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence(pub String);

/// Classify an op FROM the model's predicted outcome (constraint #1): the model
/// already encoded precondition + outcome type, so we never hard-code per `Op`
/// variant (an out-of-precondition SELL → `NoMutation` → `ExpectedNoMutation`).
pub fn classify(expected: &ExpectedOutcome) -> OpClass {
    match expected {
        ExpectedOutcome::Mutated(_) => OpClass::PredictableMutating,
        ExpectedOutcome::NoMutation => OpClass::ExpectedNoMutation,
        ExpectedOutcome::NoIssuanceRow => OpClass::ExpectedNoIssuanceRow,
        ExpectedOutcome::Fault => OpClass::FaultOrRecovery,
        ExpectedOutcome::Release(_) => OpClass::Release,
        ExpectedOutcome::Replenish { .. } => OpClass::Replenish,
    }
}

/// Assert the real outcome agrees with the model's prediction for one op.
///
/// `prior_tip_real` is the REAL MAC seed BEFORE this op (read by the test via
/// `ctx.read_seed()`), used for the structural seed check.
///
/// For `PredictableMutating` ops whose real outcome is `Recovered` (drain /
/// go-online), the per-doc ledger is not on the outcome — the ledger-delta is
/// checked separately by [`check_ledger_delta`] (the test reads the real ledger
/// via `ctx.read_ledger()`).  Here such ops pass (the ledger-delta is the test's
/// next assertion).
pub fn check_differential(
    real: &RealOutcome,
    expected: &ExpectedOutcome,
    prior_tip_real: Option<&[u8]>,
) -> Result<(), Divergence> {
    match classify(expected) {
        OpClass::FaultOrRecovery => Ok(()), // Task 5 owns fault/recovery
        OpClass::Release => Ok(()),         // 1b: run_harness owns the release comparison
        OpClass::PredictableMutating => {
            let m = match expected {
                ExpectedOutcome::Mutated(m) => m,
                _ => unreachable!("classify maps Mutated ⇒ PredictableMutating"),
            };
            match real {
                RealOutcome::Doc(doc) => check_doc_against_mutation(doc, m, prior_tip_real),
                // drain / go-online: ledger-delta is checked by check_ledger_delta.
                RealOutcome::Recovered { .. } => Ok(()),
                other => Err(Divergence(format!(
                    "PredictableMutating: expected a Doc/Recovered real outcome, got {other:?}"
                ))),
            }
        }
        // Both no-issuance classes share the permissive differential shape; the
        // ledger assertions (zero rows vs ≤1 non-issued row, no seed/code) are the
        // harness's, split by class.
        // bd hpc — the ONLY doc-less mutating class.  The shape check is here; the ledger
        // assertions (seed moved iff granted, next_lnd UNCHANGED, no doc row, codes grew iff granted)
        // are the harness's, so a wrong-direction outcome cannot pass silently.
        OpClass::Replenish => {
            let granted = matches!(expected, ExpectedOutcome::Replenish { granted: true });
            match (granted, real) {
                (true, RealOutcome::Replenished { .. }) => Ok(()),
                (false, RealOutcome::Refused(_)) => Ok(()),
                (g, other) => Err(Divergence(format!(
                    "Replenish: model granted={g} but real outcome was {other:?}"
                ))),
            }
        }
        OpClass::ExpectedNoMutation | OpClass::ExpectedNoIssuanceRow => match real {
            // A typed refusal is the expected shape (online-reject / offline-ack).
            RealOutcome::Refused(_) => Ok(()),
            // An idempotent recovery no-op (e.g. GoOnlineWithoutBacklog) — the
            // ledger-unchanged assertion is the test's (via ctx).
            RealOutcome::Recovered { .. } => Ok(()),
            // A replay-resolve (DuplicateIdemKey) returns the EXISTING doc; the
            // "no NEW issuance" assertion (no seed/code advance) is the test's.
            RealOutcome::Doc(_) => Ok(()),
            // L6 — an X-report read is inherently a no-op for the differential
            // (no doc, no lnd, no seed, no code).  The turnover-snapshot equality
            // is the harness's extra assertion (`check_x_report_turnover`).
            RealOutcome::XReport { .. } => Ok(()),
            RealOutcome::Crashed { .. } => Err(Divergence(
                "ExpectedNoMutation/NoIssuanceRow but the real op crashed".to_string(),
            )),
            // CS-3 operator-completion — a release is checked by the SEPARATE `check_release_witness`
            // pass (like `check_ledger_delta`), not the per-doc differential.  Inert here (the release
            // op is directed-only this increment; the generative call site + prediction land later).
            RealOutcome::Released(_) => Ok(()),
            // bd hpc — a replenish mutates the seed + code pool, so it can NEVER be the real shape of
            // a no-mutation class.  Fail loudly rather than silently tolerating a class mix-up.
            RealOutcome::Replenished { .. } => Err(Divergence(
                "ExpectedNoMutation/NoIssuanceRow but the real op was a T=112 replenish (which \
                 advances the seed and grows the code pool)"
                    .to_string(),
            )),
        },
    }
}

/// Compare a real `Doc` outcome against the model's single-doc `Mutation`:
/// lnd, doc-state, code-consumption, and the STRUCTURAL seed (constraint #2).
fn check_doc_against_mutation(
    doc: &ObservedDoc,
    m: &Mutation,
    prior_tip_real: Option<&[u8]>,
) -> Result<(), Divergence> {
    if doc.lnd != m.lnd {
        return Err(Divergence(format!(
            "lnd mismatch: real {} != model {}",
            doc.lnd, m.lnd
        )));
    }
    if doc.doc_state != m.doc_state {
        return Err(Divergence(format!(
            "doc_state mismatch: real {:?} != model {:?}",
            doc.doc_state, m.doc_state
        )));
    }
    if doc.code_consumed != m.code_consumed {
        return Err(Divergence(format!(
            "code_consumed mismatch: real {:?} != model {:?}",
            doc.code_consumed, m.code_consumed
        )));
    }
    if let Some(expected_shift) = m.shift_state_after {
        if doc.shift_state_after != expected_shift {
            return Err(Divergence(format!(
                "shift_state mismatch: real {:?} != model {:?}",
                doc.shift_state_after, expected_shift
            )));
        }
    }

    // Structural seed (constraint #2):
    // (a) the seed ADVANCED this op iff the model says it advanced.  The model
    // compares its own Option<[u8;32]> tips (synthetic); the real side compares
    // byte-slices — we NEVER compare model bytes to real bytes (constraint #2).
    let real_advanced = doc.seed_after.as_deref() != prior_tip_real;
    let model_advanced = m.seed_after != m.previous_hash;
    if real_advanced != model_advanced {
        return Err(Divergence(format!(
            "seed-advance mismatch: real_advanced={real_advanced} model_advanced={model_advanced}"
        )));
    }
    // (b) chain-continuity: the real doc's previous_hash IS the prior real tip.
    if doc.previous_hash.as_deref() != prior_tip_real {
        return Err(Divergence(format!(
            "chain-continuity: real previous_hash {:?} != prior real tip {:?}",
            doc.previous_hash, prior_tip_real
        )));
    }
    Ok(())
}

/// CS-3 Slice E — assert the REAL durable delivery-axis witness (read from `delivery_reservation` +
/// `node_state`) matches the model's INDEPENDENT [`HeldWitness`] prediction for a HELD online
/// outcome.  `observed == None` while the model predicted a witness is itself a divergence: the
/// contract says a held outcome MUST persist a reservation row.  Every axis compares as DB-TEXT, so a
/// persisted-classifier regression (e.g. `ProbeRequired` → `TransientRetry`) surfaces as a plain
/// mismatch — the fuzzer's independent oracle for the Slice E routing contract.
pub fn check_held_witness(
    observed: Option<&ObservedHeld>,
    expected: &HeldWitness,
) -> Result<(), Divergence> {
    let o = observed.ok_or_else(|| {
        Divergence(format!(
            "held-witness: model predicted a held reservation ({expected:?}) but the doc has NO \
             delivery_reservation row (a held outcome MUST reserve)"
        ))
    })?;
    let string_axes: [(&str, &str, &str); 7] = [
        (
            "submission_certainty",
            o.submission_certainty.as_str(),
            expected.submission_certainty,
        ),
        (
            "response_provenance",
            o.response_provenance.as_str(),
            expected.response_provenance,
        ),
        (
            "routing_class",
            o.routing_class.as_deref().unwrap_or("<NULL>"),
            expected.routing_class,
        ),
        ("node_effect", o.node_effect.as_str(), expected.node_effect),
        (
            "evidence_kind",
            o.evidence_kind.as_str(),
            expected.evidence_kind,
        ),
        ("apply_state", o.apply_state.as_str(), expected.apply_state),
        ("node_mode", o.node_mode.as_str(), expected.node_mode),
    ];
    for (axis, real, exp) in string_axes {
        if real != exp {
            return Err(Divergence(format!(
                "held-witness {axis} mismatch: real {real:?} != model {exp:?}"
            )));
        }
    }
    if o.evidence_code != expected.evidence_code {
        return Err(Divergence(format!(
            "held-witness evidence_code mismatch: real {:?} != model {:?}",
            o.evidence_code, expected.evidence_code
        )));
    }
    if o.fence_held != expected.fence_held {
        return Err(Divergence(format!(
            "held-witness fence_held mismatch: real {} != model {}",
            o.fence_held, expected.fence_held
        )));
    }
    Ok(())
}

/// CS-3 operator-completion — assert the REAL durable witness after a legal completion matches the
/// model's INDEPENDENT [`ReleasedWitness`].  The load-bearing anti-BRICK checks are the last two:
/// `apply_state == "APPLIED"`, `fence_held == false`, and — always — `node_mode != "STOP_MODE"`.  A
/// completion that leaves the reservation `PENDING_APPLY`, the fence set, or the node in `STOP_MODE`
/// is an eternal BRICK and REDs here.
pub fn check_release_witness(
    observed: &ObservedRelease,
    expected: &ReleasedWitness,
) -> Result<(), Divergence> {
    let axes: [(&str, &str, &str); 3] = [
        (
            "apply_state",
            observed.apply_state.as_str(),
            expected.apply_state,
        ),
        ("node_mode", observed.node_mode.as_str(), expected.node_mode),
        ("doc_state", observed.doc_state.as_str(), expected.doc_state),
    ];
    for (axis, real, exp) in axes {
        if real != exp {
            return Err(Divergence(format!(
                "release-witness {axis} mismatch: real {real:?} != model {exp:?}"
            )));
        }
    }
    if observed.fence_held != expected.fence_held {
        return Err(Divergence(format!(
            "release-witness fence_held mismatch: real {} != model {}",
            observed.fence_held, expected.fence_held
        )));
    }
    // The unconditional anti-BRICK invariant — independent of the model tuple: a released
    // reservation can NEVER rest bricked (node halted STOP_MODE) nor with the fence still held.
    if observed.node_mode == "STOP_MODE" || observed.fence_held {
        return Err(Divergence(format!(
            "release-witness BRICK: released reservation still halted/fenced (mode={:?}, fence_held={})",
            observed.node_mode, observed.fence_held
        )));
    }
    Ok(())
}

/// Teeth helper for shift-aware model predictions.  It is intentionally tiny:
/// the real fuzzer path checks this through [`check_doc_against_mutation`], and
/// directed canaries can call it with synthetic states to prove the oracle goes
/// RED on shift drift without constructing a whole DB.
pub fn check_shift_state(real: ShiftState, expected: Option<ShiftState>) -> Result<(), Divergence> {
    match expected {
        Some(expected) if real != expected => Err(Divergence(format!(
            "shift_state mismatch: real {real:?} != model {expected:?}"
        ))),
        _ => Ok(()),
    }
}

/// Ledger-delta for `Recovered` (drain / go-online) ops: the real ledger
/// (lnd → state, read by the test via `ctx.read_ledger()`) must equal the
/// model's predicted ledger (`model.docs`).
pub fn check_ledger_delta(
    model_docs: &BTreeMap<i64, DocState>,
    real_ledger: &BTreeMap<i64, DocState>,
) -> Result<(), Divergence> {
    if model_docs != real_ledger {
        return Err(Divergence(format!(
            "ledger mismatch: model {model_docs:?} != real {real_ledger:?}"
        )));
    }
    Ok(())
}

/// L0/INV-21 cash-on-hand oracle.
///
/// Independent re-derive of the cash-on-hand for `fiscal_number`'s open shift
/// from the ledger, then compare to the model's `cash_on_hand` accumulator.
///
/// **Differential contract:**
/// - Model `cash_on_hand` must equal the real derived value after every op.
/// - If they diverge, a prod-side cash accounting bug or an L1-guard drift is
///   detected (e.g. the L1 guard being reverted would let a cash RETURN issue,
///   making real `cash_on_hand` go negative while the model stays at 0).
///
/// **Teeth (durable):** reverting the L1 guard in `convert.rs` makes this
/// oracle RED: the model refuses the cash RETURN (NoMutation, cash stays at
/// prior value) while prod accepts it (cash decrements) → divergence caught.
///
/// Called AFTER every op in the proptest harness (same cadence as
/// `check_ledger_delta`).
pub async fn check_cash_on_hand(
    pool: &SqlitePool,
    fiscal_number: &str,
    model_cash: i64,
) -> Result<(), Divergence> {
    // Re-derive cash using the prod cash_ledger (INDEPENDENT model is the
    // RefModel accumulator above; this reads the actual DB to cross-check).
    let real_cash = prro::services::cash_ledger::cash_on_hand_for_fn(pool, fiscal_number)
        .await
        .map_err(|e| Divergence(format!("cash oracle: cash_on_hand_for_fn failed: {e}")))?;
    if real_cash != model_cash {
        return Err(Divergence(format!(
            "cash oracle: real cash_on_hand {real_cash} != model {model_cash} \
             (INV-21 differential breach — cash ledger diverged)"
        )));
    }
    Ok(())
}

/// L6 — X-report turnover-snapshot oracle.
///
/// The X-report is a SIDE-EFFECT-FREE read, so the differential (no doc / lnd /
/// seed / code) already passes.  This adds the "turnover snapshot == model
/// totals" check: the `cash_on_hand_kop` the real X-report returned must equal
/// the model's independently-tracked `cash_on_hand`.
///
/// **Independence:** `model_cash` is the RefModel's own accumulator (built from
/// first principles per op — SELL `+`, RETURN `−`, ServiceIn `+`, ServiceOut
/// `−`, EPZ `−`); `real_cash` is what the prod `handle_x_report` derived from the
/// durable ledger via `cash_on_hand_for_fn`.  A divergence signals a prod X-report
/// aggregation bug (or a side-effect that changed the ledger under it).
///
/// **Teeth:** reverting the side-effect-free property (making X consume an lnd /
/// write a row) is caught by the harness's six-point no-mutation set FIRST; this
/// oracle additionally catches a turnover that silently under/over-reports.
pub fn check_x_report_turnover(real_cash: i64, model_cash: i64) -> Result<(), Divergence> {
    if real_cash != model_cash {
        return Err(Divergence(format!(
            "x-report oracle: real snapshot cash_on_hand {real_cash} != model {model_cash} \
             (turnover snapshot diverged from the model totals)"
        )));
    }
    Ok(())
}

/// Z aggregation oracle — independent from `runtime::ingress::convert`.
///
/// Reads the latest Z/close-shift document and the issued SELL/RETURN receipts
/// in that same shift, then recomputes the signer-ready Z payload shape from
/// persisted receipt payloads + persisted signing snapshots.  This catches the
/// fiscally expensive class where the state machine is correct but Z turnover /
/// tax totals are silently wrong.
pub async fn check_latest_z_aggregation(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), Divergence> {
    // W6 slice 2 — "latest" is a PER-FN notion: lnd is a per-FN ordinal, so a cross-FN
    // `ORDER BY lnd DESC LIMIT 1` picks an arbitrary tenant's Z and silently never checks
    // the caller's (the vacuity `w6_z_oracle_checks_the_closing_fn_not_the_global_latest`
    // pins).  The receipt join below scopes itself: `shift_id` is globally unique.
    let z_payload: Option<String> = sqlx::query_scalar(
        "SELECT payload_json \
         FROM fiscal_documents \
         WHERE doc_type IN ('Z_REPORT','SHIFT_CLOSE') AND fiscal_number = ? \
         ORDER BY lnd DESC \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await
    .map_err(|e| Divergence(format!("Z oracle: latest Z query failed: {e}")))?;
    let z_payload = z_payload.ok_or_else(|| {
        Divergence(format!(
            "Z oracle: no Z_REPORT/SHIFT_CLOSE document found for fn {fiscal_number}"
        ))
    })?;

    let receipt_rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "WITH latest_z AS ( \
             SELECT shift_id \
             FROM fiscal_documents \
             WHERE doc_type IN ('Z_REPORT','SHIFT_CLOSE') AND fiscal_number = ? \
             ORDER BY lnd DESC \
             LIMIT 1 \
         ) \
         SELECT d.doc_type, d.payload_json, s.payload_json \
         FROM fiscal_documents d \
         JOIN latest_z z ON d.shift_id = z.shift_id \
         LEFT JOIN signing_config_snapshots s ON s.id = d.signing_config_snapshot_id \
         WHERE d.doc_type IN ('SELL','RETURN') \
           AND d.state IN ('SENT','KVT1','KVT2','ACK','OFFLINE_LOCAL_ACK') \
         ORDER BY d.lnd",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("Z oracle: receipt query failed: {e}")))?;

    check_z_payload_against_receipts(&z_payload, &receipt_rows)
}

#[derive(Debug, Clone)]
struct ReceiptForZ {
    doc_type: String,
    payload_json: String,
    snapshot_json: Option<String>,
}

impl From<&(String, String, Option<String>)> for ReceiptForZ {
    fn from(row: &(String, String, Option<String>)) -> Self {
        Self {
            doc_type: row.0.clone(),
            payload_json: row.1.clone(),
            snapshot_json: row.2.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ZPayload {
    payments: Vec<ZPayment>,
    #[serde(default)]
    tax_summaries: Vec<ZTaxSummary>,
    sell_count: u32,
    return_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
struct ZPayment {
    name: String,
    sum_in_kop: i64,
    sum_out_kop: i64,
    type_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
struct ZTaxSummary {
    tx: i64,
    tx_short_form: bool,
    txpr: String,
    txal: i64,
    txty: i64,
    dtpr: String,
    smi: i64,
    smo: i64,
    txi: i64,
    txo: i64,
}

#[derive(Debug, Deserialize)]
struct StoredCheckForZ {
    items: Vec<StoredItemForZ>,
    payments: Vec<StoredPaymentForZ>,
}

#[derive(Debug, Deserialize)]
struct StoredItemForZ {
    #[serde(default)]
    tax_group_1: Option<i64>,
    sum_kop: i64,
    /// bd PRRO_GATE-5xd — a tax group's turnover is what was charged for its lines: the line
    /// sum less its own discounts, plus its own surcharges.
    #[serde(default)]
    adjustments: Vec<StoredAdjustmentForZ>,
}

#[derive(Debug, Deserialize)]
struct StoredAdjustmentForZ {
    kind: String,
    sum: i64,
}

#[derive(Debug, Deserialize)]
struct StoredPaymentForZ {
    name: String,
    sum_kop: i64,
    type_code: String,
    /// The change given from a cash leg (absent when none) — the Z counts the leg net.
    #[serde(default)]
    rm: Option<i64>,
    /// The receipt's cash rounding, up / down (absent when none): what it is settled for beside
    /// its goods total.
    #[serde(default)]
    smp: Option<i64>,
    #[serde(default)]
    smm: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct SnapshotForZ {
    #[serde(default)]
    driver_mapping: Vec<DriverMappingForZ>,
    groups: Vec<TaxGroupForZ>,
    kind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct DriverMappingForZ {
    driver_number: i64,
    canonical_tx_num: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct TaxGroupForZ {
    tx: i64,
    txpr_bps: i64,
    dtpr_bps: i64,
    txal: i64,
    txty: i64,
}

struct TaxAccumForZ {
    smi: i64,
    smo: i64,
    rate: Option<TaxGroupForZ>,
    established: bool,
}

fn check_z_payload_against_receipts(
    z_payload: &str,
    rows: &[(String, String, Option<String>)],
) -> Result<(), Divergence> {
    let receipts: Vec<ReceiptForZ> = rows.iter().map(ReceiptForZ::from).collect();
    let expected = expected_z_payload(&receipts)?;
    let real: ZPayload = serde_json::from_str(z_payload)
        .map_err(|e| Divergence(format!("Z oracle: Z payload JSON parse failed: {e}")))?;
    if real != expected {
        return Err(Divergence(format!(
            "Z oracle: aggregated payload mismatch: real {real:?} != expected {expected:?}"
        )));
    }
    Ok(())
}

fn expected_z_payload(receipts: &[ReceiptForZ]) -> Result<ZPayload, Divergence> {
    let mut payments: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
    let mut tax: BTreeMap<i64, TaxAccumForZ> = BTreeMap::new();
    let mut sell_count = 0_u32;
    let mut return_count = 0_u32;

    for receipt in receipts {
        let is_sell = match receipt.doc_type.as_str() {
            "SELL" => {
                sell_count += 1;
                true
            }
            "RETURN" => {
                return_count += 1;
                false
            }
            other => {
                return Err(Divergence(format!(
                    "Z oracle: unexpected shift receipt doc_type {other:?}"
                )))
            }
        };
        let parsed: StoredCheckForZ = serde_json::from_str(&receipt.payload_json).map_err(|e| {
            Divergence(format!(
                "Z oracle: stored receipt payload parse failed for {}: {e}",
                receipt.doc_type
            ))
        })?;
        for payment in parsed.payments {
            if payment.sum_kop < 0 {
                return Err(Divergence(format!(
                    "Z oracle: negative stored payment {} for type_code={} name={:?}",
                    payment.sum_kop, payment.type_code, payment.name
                )));
            }
            // Independently: a leg settles what was handed over less the change given from
            // it; a leg that settles nothing makes no row.
            let settled = payment.sum_kop - payment.rm.unwrap_or(0);
            if settled == 0 {
                continue;
            }
            let key = (payment.type_code, payment.name);
            let entry = payments.entry(key.clone()).or_insert((0, 0));
            let target = if is_sell { &mut entry.0 } else { &mut entry.1 };
            *target = target.checked_add(settled).ok_or_else(|| {
                Divergence(format!(
                    "Z oracle: payment sum overflow for type_code={} name={:?}",
                    key.0, key.1
                ))
            })?;
        }

        let snapshot = match &receipt.snapshot_json {
            Some(raw) => {
                let snapshot: SnapshotForZ = serde_json::from_str(raw).map_err(|e| {
                    Divergence(format!("Z oracle: signing snapshot parse failed: {e}"))
                })?;
                if snapshot.kind != "check_tax_mapping_v1" {
                    return Err(Divergence(format!(
                        "Z oracle: unsupported signing snapshot kind {:?}",
                        snapshot.kind
                    )));
                }
                Some(snapshot)
            }
            None => None,
        };

        for item in parsed.items {
            let Some(driver_tx) = item.tax_group_1 else {
                continue;
            };
            let canonical_tx = snapshot
                .as_ref()
                .and_then(|s| resolve_driver_tx_for_z(s, driver_tx))
                .unwrap_or(driver_tx);
            let rate = snapshot
                .as_ref()
                .and_then(|s| s.groups.iter().find(|g| g.tx == canonical_tx).cloned());
            let accum = tax.entry(canonical_tx).or_insert(TaxAccumForZ {
                smi: 0,
                smo: 0,
                rate: None,
                established: false,
            });
            if !accum.established {
                accum.rate = rate;
                accum.established = true;
            } else if accum.rate != rate {
                return Err(Divergence(format!(
                    "Z oracle: tax snapshot drift for tx={canonical_tx}"
                )));
            }
            let target = if is_sell {
                &mut accum.smi
            } else {
                &mut accum.smo
            };
            let mut charged = item.sum_kop;
            for adjustment in &item.adjustments {
                match adjustment.kind.as_str() {
                    "discount" => charged -= adjustment.sum,
                    "surcharge" => charged += adjustment.sum,
                    other => {
                        return Err(Divergence(format!(
                            "Z oracle: unknown line adjustment kind {other:?}"
                        )))
                    }
                }
            }
            *target = target.checked_add(charged).ok_or_else(|| {
                Divergence(format!("Z oracle: tax sum overflow for tx={canonical_tx}"))
            })?;
        }
    }

    let payments = payments
        .into_iter()
        .map(|((type_code, name), (sum_in_kop, sum_out_kop))| ZPayment {
            name,
            sum_in_kop,
            sum_out_kop,
            type_code,
        })
        .collect();
    let tax_summaries = tax
        .into_iter()
        .map(|(tx, accum)| z_tax_summary(tx, accum))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ZPayload {
        payments,
        tax_summaries,
        sell_count,
        return_count,
    })
}

fn resolve_driver_tx_for_z(snapshot: &SnapshotForZ, driver_tx: i64) -> Option<i64> {
    snapshot
        .driver_mapping
        .iter()
        .find(|m| m.driver_number == driver_tx)
        .map(|m| m.canonical_tx_num)
}

fn z_tax_summary(tx: i64, accum: TaxAccumForZ) -> Result<ZTaxSummary, Divergence> {
    match accum.rate {
        Some(rate) => {
            let txi = if accum.smi == 0 {
                0
            } else {
                calc_tax_included_for_z(accum.smi, &rate)?.0
            };
            let txo = if accum.smo == 0 {
                0
            } else {
                calc_tax_included_for_z(accum.smo, &rate)?.0
            };
            Ok(ZTaxSummary {
                tx,
                tx_short_form: false,
                txpr: format_bps(rate.txpr_bps),
                txal: rate.txal,
                txty: rate.txty,
                dtpr: format_bps(rate.dtpr_bps),
                smi: accum.smi,
                smo: accum.smo,
                txi,
                txo,
            })
        }
        None => Ok(ZTaxSummary {
            tx,
            tx_short_form: true,
            txpr: String::new(),
            txal: 0,
            txty: 0,
            dtpr: String::new(),
            smi: accum.smi,
            smo: accum.smo,
            txi: 0,
            txo: 0,
        }),
    }
}

fn calc_tax_included_for_z(sum_kop: i64, rate: &TaxGroupForZ) -> Result<(i64, i64), Divergence> {
    let (txpr, dtpr) = (i128::from(rate.txpr_bps), i128::from(rate.dtpr_bps));
    if txpr < 0 || dtpr < 0 {
        return Err(Divergence(format!(
            "Z oracle: negative tax rate txpr_bps={} dtpr_bps={}",
            rate.txpr_bps, rate.dtpr_bps
        )));
    }
    let g = i128::from(sum_kop);
    // Rates in basis points: `g × rate / (100% + rate)` is `g × bps / (10000 + bps)`.
    match rate.txal {
        0 => {
            let tx = if txpr > 0 {
                webcheck_round_for_z(g * txpr, 10_000 + txpr)
            } else {
                0
            };
            Ok((tx, 0))
        }
        1 => {
            let dt = if dtpr > 0 {
                webcheck_round_for_z(g * dtpr, 10_000)
            } else {
                0
            };
            let tx = if txpr > 0 {
                webcheck_round_for_z((g + i128::from(dt)) * txpr, 10_000 + txpr)
            } else {
                0
            };
            Ok((tx, dt))
        }
        2 => {
            let dt = if dtpr > 0 {
                webcheck_round_for_z(g * dtpr, 10_000 + dtpr)
            } else {
                0
            };
            // VAT on the sum less the UNROUNDED excise — `g × 100%/(100% + dtpr)`, then
            // `× txpr/(100% + txpr)`, rounded once (WebCheck's own Z and receipts, the corpus
            // differential 2026-12-11).
            let tx = if txpr > 0 {
                webcheck_round_for_z(g * 10_000 * txpr, (10_000 + dtpr) * (10_000 + txpr))
            } else {
                0
            };
            Ok((tx, dt))
        }
        other => Err(Divergence(format!(
            "Z oracle: unsupported TXAL {other} for tx={}",
            rate.tx
        ))),
    }
}

/// The oracle's own statement of WebCheck's money rounding (operator ruling 2026-12-07; the
/// reference is `tests/goldens/webcheck_tax_rounding.tsv`): the amount is cut to seven
/// decimals of a kopeck, half up, and then loses one digit at a time, each time carrying on
/// a 5 or more. Written from the rule, not from prod's `round_like_webcheck`. Sums here are
/// never negative.
fn webcheck_round_for_z(numerator: i128, denominator: i128) -> i64 {
    let scaled = numerator * 10_000_000;
    let mut digits = scaled / denominator;
    if (scaled % denominator) * 2 >= denominator {
        digits += 1;
    }
    for _ in 0..7 {
        let carry = i128::from(digits % 10 >= 5);
        digits = digits / 10 + carry;
    }
    i64::try_from(digits).expect("a tax amount fits i64")
}

/// The oracle's rounding is checked against WebCheck's own results, not against prod.
#[test]
fn z_oracle_rounding_reproduces_webchecks_reference() {
    let mut rows = 0;
    for line in include_str!("../goldens/webcheck_tax_rounding.tsv").lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let fields: Vec<i128> = line
            .split('\t')
            .map(|f| f.parse().expect("a number"))
            .collect();
        let (rate, sum, tax) = (fields[0], fields[1], fields[2]);
        assert_eq!(
            i128::from(webcheck_round_for_z(sum * rate, 10_000 + rate)),
            tax,
            "rate_bps={rate} sum={sum}"
        );
        rows += 1;
    }
    assert!(rows > 2000, "the reference file is there: {rows}");
}

fn format_bps(bps: i64) -> String {
    format!("{}.{:02}", bps / 100, (bps % 100).abs())
}

// ── Layer 2 — quiescent-boundary scan ───────────────────────────────────────

/// Run the REAL ledger invariant scanner at a QUIESCENT boundary — after a
/// completed op or after `Reboot` / recovery, NEVER mid-crash (a committed
/// `SENDING` wire-in-flight is a legal transient that the scanner would
/// false-positive on as `StuckSending`, spec §7.2).  Panics on a violation of the
/// real scanner ([`scan`]), so the
/// fuzzer does NOT re-implement the invariants (chain / Mirror-1 / Mirror-3).
pub async fn assert_clean(pool: &SqlitePool) {
    let violations = scan(pool).await.expect("invariant scan query failed");
    assert!(
        violations.is_empty(),
        "ledger invariant scan found {} violation(s):\n{violations:#?}",
        violations.len()
    );
}

thread_local! {
    /// The shifts [`scan`] excused since [`take_shortcut_excused`] was last asked.
    static SHORTCUT_EXCUSED: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
}

/// The real scanner, with TWO excuses, both for what the fuzzer's own shortcut left
/// (`FuzzCtx::force_shift_closed`, which records every shift it closes); no other violation is
/// excused:
/// - `ClosedShiftWithDeadClosingDocuments` of a shift it closed.  The shortcut writes `CLOSED` over
///   a ledger production would have sent to manual reconciliation — a property of the shortcut, not
///   of the core.  The same violation on any other shift is the defect of bd `PRRO_GATE-4j3w` and
///   stays red.
/// - `CashAnchorDrift` of a register where it closed a shift that had moved cash
///   ([`closed_by_the_shortcut_with_cash`]).  The shortcut stores no closing drawer, so the next
///   shift of a `CARRY` register opens without that cash.  The scan has a skip of its own for it
///   (`closed_by_seam_with_cash`), but knows such a shift only by a closing document nobody
///   accepted: closed over an offline Z still waiting for delivery, the shift is told from an
///   ordinary one no longer once the drain has brought that Z to `ACK`.  That skip is not widened:
///   a drain that closes a shift and loses its closing drawer leaves the same ledger, and is red.
pub async fn scan(pool: &SqlitePool) -> sqlx::Result<Vec<Violation>> {
    let mut reported = Vec::new();
    for violation in prro::db::invariant_scan::scan(pool).await? {
        let by_the_shortcut = match &violation {
            Violation::ClosedShiftWithDeadClosingDocuments { shift_id_hex, .. }
                if crate::interp::closed_by_shortcut(shift_id_hex) =>
            {
                vec![shift_id_hex.clone()]
            }
            Violation::CashAnchorDrift { fiscal_number, .. } => {
                closed_by_the_shortcut_with_cash(pool, fiscal_number).await?
            }
            _ => Vec::new(),
        };
        if by_the_shortcut.is_empty() {
            reported.push(violation);
        } else {
            SHORTCUT_EXCUSED.with(|e| e.borrow_mut().extend(by_the_shortcut));
        }
    }
    Ok(reported)
}

/// The register's shifts the fuzzer's shortcut closed whose counted cash is not zero — only then
/// does the closing drawer it did not store move the carry (the condition of the scan's own skip).
async fn closed_by_the_shortcut_with_cash(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Vec<String>> {
    let closed: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT shift_id, lower(hex(shift_id)) FROM shifts \
         WHERE fiscal_number = ? AND state = 'CLOSED' ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    let mut with_cash = Vec::new();
    for (id, hex) in closed {
        if !crate::interp::closed_by_shortcut(&hex) {
            continue;
        }
        let shift = ShiftId::from_bytes(id.try_into().expect("a shift id is 16 bytes"));
        if derive_closing_cash(pool, fiscal_number, shift, 0).await? != 0 {
            with_cash.push(hex);
        }
    }
    Ok(with_cash)
}

/// How many shifts [`scan`] excused since the last call (the lanes' totals count them).
pub fn take_shortcut_excused() -> usize {
    SHORTCUT_EXCUSED.with(|e| std::mem::take(&mut *e.borrow_mut()).len())
}

/// O5 — the `ArtifactNoResend` terminal scan filter.
///
/// A forced-mode no-session `GoingOnline` artifact legitimately carries a
/// DEFERRED online-origin `SENDING` doc (boot reconciliation defers it to the W9
/// drain) — which is WHY the harness previously SKIPPED the scan there: a full
/// `assert_clean` would false-flag that `SENDING` as `StuckSending`.  Skipping
/// the WHOLE scan was a false-negative (a chain break / leaked pre-send doc /
/// duplicate lnd in that terminal slipped past).  This closes it: run `scan()`
/// but EXCUSE only the `StuckSending` variant; EVERY other violation stays
/// fatal.  The filter is VARIANT-SPECIFIC by design — `ChainBreak` /
/// `ChainSeedMismatch` / `DuplicateLnd` / session-desync carry no `document_id`,
/// so a bare id-filter would wrongly suppress them; matching the variant does not.
pub fn filter_artifact_violations(violations: Vec<Violation>) -> Result<(), Divergence> {
    let fatal: Vec<Violation> = violations
        .into_iter()
        .filter(|v| !matches!(v, Violation::StuckSending { .. }))
        .collect();
    if fatal.is_empty() {
        Ok(())
    } else {
        Err(Divergence(format!(
            "O5: ArtifactNoResend terminal has non-StuckSending violation(s) (only a \
             deferred online-origin SENDING transient is excused here): {fatal:?}"
        )))
    }
}

/// O3 — DB-integrity: every signed doc's stored MAC hash must equal the sha256
/// of its OWN persisted `PAYLOAD_XML`.  `stage_sign` computes
/// `unsigned_xml_sha256 = sha256(unsigned_xml)` and persists the SAME bytes as
/// `document_files(PAYLOAD_XML)` (`stage_sign.rs:431-441/709`), so for a clean
/// doc they match exactly.  The chain oracle is only REFERENTIAL (it trusts the
/// stored hash and checks chain-continuity); this catches a stored hash that
/// does NOT match its own stored payload — corruption / a mis-wired persist the
/// referential oracle is blind to.
///
/// SCOPE: this is the achievable DB-integrity SUBSET.  CANONICAL-TRUTH (recompute
/// the canonical XML from the doc and compare) needs a callable seam
/// canonicaliser (`stage_sign`'s builder is private) → deferred to WebCheck.
pub async fn check_payload_hash_integrity(pool: &SqlitePool) -> Result<(), Divergence> {
    let rows: Vec<(String, Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT lower(hex(df.document_id)), df.content, fd.unsigned_xml_sha256 \
         FROM document_files df \
         JOIN fiscal_documents fd ON fd.document_id = df.document_id \
         WHERE df.kind = 'PAYLOAD_XML'",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("O3 payload-hash query failed: {e}")))?;
    for (doc_hex, payload, stored_hash) in rows {
        let Some(stored) = stored_hash else {
            return Err(Divergence(format!(
                "O3: doc {doc_hex} has a persisted PAYLOAD_XML but a NULL unsigned_xml_sha256"
            )));
        };
        let computed = Sha256::digest(&payload);
        if computed.as_slice() != stored.as_slice() {
            return Err(Divergence(format!(
                "O3: doc {doc_hex} stored unsigned_xml_sha256 {stored:02x?} != \
                 sha256(PAYLOAD_XML) {:02x?}",
                computed.as_slice()
            )));
        }
    }
    Ok(())
}

/// O1 — the online-convergence postcondition (PURE; unit-tested on its decision
/// table).  After an Ack/Match-loaded `settle_convergence_tick`, a doc that the
/// tick neither held, superseded, errored, nor escalated MUST have converged
/// (left no doc resting at `SENT`/`KVT1`).  Online docs converge only on boot /
/// this tick, and the referential scan never flags `SENT`/`KVT1` — so a
/// Match-able doc left stuck after a deterministic tick is the false-negative
/// this closes.  A LEGITIMATE non-convergence (KVT1 hold / SENT transport-hold /
/// supersession / per-doc error / RMR escalation) is EXCUSED — the tick reports
/// it, so this never false-positives on a doc that legitimately stays put (CP2).
pub fn assert_online_convergence(
    summary: &TickSummary,
    resting_after: usize,
) -> Result<(), Divergence> {
    let legit_nonconverge = summary.sent_not_converged
        + summary.held_kvt1
        + summary.superseded_held_kvt1
        + summary.errors
        + summary.chain_seed_mismatch_escalated;
    if summary.scanned > 0 && legit_nonconverge == 0 && resting_after > 0 {
        return Err(Divergence(format!(
            "O1: an Ack/Match-loaded convergence tick scanned {} doc(s) with no hold / \
             supersession / error / escalation, yet left {resting_after} resting at \
             SENT/KVT1 — a Match-able doc failed to converge (the blind spot the \
             referential scan never caught)",
            summary.scanned
        )));
    }
    Ok(())
}

// ── Layer 3 — bounded kill-point postconditions (spec §9) ───────────────────

/// `Crash(Send)` + `Reboot` (kill-matrix K3, through production's full start): the
/// boot reservation pass turns the crash-left `CALL_STARTED` reservation into a
/// `PENDING_APPLY` hold and STOPs the register BEFORE the per-register boot, so
/// the committed `SENDING` doc RESTS `SENDING` for the operator (the S7-P4-BOOT
/// order pin — the `SENDING → ERROR_RETRYABLE` arm is what a boot WITHOUT that
/// pass did).
///
/// Fuzzer slice 1 — the resend half is the real safety property now, not a count: whatever went
/// to the tax service across the crash and the start went byte-identical, and the tax service
/// issued at most one fiscal id per document ([`check_resends_by_bytes`]).  Counting sends
/// forbade the identical-bytes resend the live server proved safe (E0, E10, E26) and could not
/// tell it from the real hazard, a rebuilt document sent again.
pub fn assert_crash_send_recovery(
    recovered_state: DocState,
    sends: &[WireSend],
    issues: &[WireIssue],
) -> Result<(), Divergence> {
    if recovered_state != DocState::Sending {
        return Err(Divergence(format!(
            "Crash(Send) recovery: expected the held SENDING doc, got {recovered_state:?}"
        )));
    }
    check_resends_by_bytes(sends, issues)
}

/// `Crash(Kvt1)` + `Reboot` (kill-matrix K4): SENT-before-confirm recovery takes
/// the PROBE path — `last_chk` advanced — and anything it sent obeys the resend-by-bytes rule
/// ([`check_resends_by_bytes`], fuzzer slice 1; it was a "`send_chk` unchanged" count).
pub fn assert_probe_recovery_no_resend(
    sends: &[WireSend],
    issues: &[WireIssue],
    last_calls_before: usize,
    last_calls_after: usize,
) -> Result<(), Divergence> {
    check_resends_by_bytes(sends, issues)?;
    if last_calls_after <= last_calls_before {
        return Err(Divergence(format!(
            "probe recovery did not probe: last_chk {last_calls_before} -> {last_calls_after}"
        )));
    }
    Ok(())
}

/// Fuzzer slice 1 — RESEND BY BYTES, the real safety property behind "no resend" (audit row 12).
///
/// Per document (keyed by `document_id`): every `send_chk` of it carried the SAME signed bytes,
/// and the tax service issued it at most ONE fiscal id.  The live server takes identical bytes any
/// number of times and gives them one id (E0, E10, E26 — the E1a held resend is built on it); what
/// double-fiscalises is a document REBUILT or re-signed and sent again, which the server sees as a
/// different document.  Each issue in the stub's world is one acceptance (an accepting reply, or a
/// held reply / crash the peer TOOK): the real server never accepts one document twice (a copy
/// after acceptance is answered `-12` naming that very document), so two issues for one document
/// is a second fiscal id.
///
/// Sends the stub could not attribute to a document (`document_id == None`) are skipped — the
/// `unresolved_sends` diagnostic owns them.  Pure.
pub fn check_resends_by_bytes(sends: &[WireSend], issues: &[WireIssue]) -> Result<(), Divergence> {
    let mut contents: SentContents<'_> = BTreeMap::new();
    for s in sends {
        let Some(doc) = s.document_id.as_deref() else {
            continue;
        };
        let entry = contents.entry(doc).or_insert((s.lnd, Vec::new()));
        if !entry.1.contains(&s.sign_sha256) {
            entry.1.push(s.sign_sha256);
        }
    }
    for (doc, (lnd, distinct)) in &contents {
        if distinct.len() > 1 {
            let hashes: Vec<String> = distinct.iter().map(|h| hex_lower(&h[..8])).collect();
            return Err(Divergence(format!(
                "resend by bytes: document {doc} (lnd {lnd:?}) went to the tax service with {} \
                 DIFFERENT signed contents (sha256 prefixes {hashes:?}) — a document may be sent \
                 again only byte-identical; a rebuilt / re-signed resend is a second document to \
                 the server",
                distinct.len()
            )));
        }
    }
    let mut ids: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for i in issues {
        if let Some(doc) = i.document_id.as_deref() {
            ids.entry(doc).or_default().push(i.id.as_str());
        }
    }
    for (doc, issued) in &ids {
        if issued.len() > 1 {
            return Err(Divergence(format!(
                "resend by bytes: the tax service issued {} fiscal ids {issued:?} for ONE \
                 document {doc} — at most one fiscal id per document",
                issued.len()
            )));
        }
    }
    Ok(())
}

/// The wire log of `fiscal_number`'s tax service (its live `PeerLedger`), or `None` when the
/// register has no peer attached (a stub without one records nothing).
pub fn wire_log(pool: &SqlitePool, fiscal_number: &str) -> Option<(Vec<WireSend>, Vec<WireIssue>)> {
    PeerLedger::lookup(pool, fiscal_number).map(|peer| (peer.wire_sends(), peer.wire_issues()))
}

/// [`check_resends_by_bytes`] over `fiscal_number`'s whole wire log so far.
pub fn check_wire_resends(pool: &SqlitePool, fiscal_number: &str) -> Result<(), Divergence> {
    match wire_log(pool, fiscal_number) {
        Some((sends, issues)) => check_resends_by_bytes(&sends, &issues),
        None => Ok(()),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ── Fuzzer slice 1 — receipt and Z arithmetic identities ────────────────────
//
// The tax service checks none of these (live E15, E30–E38: it accepted an overpayment with no
// change, wrong rounding fields, a receipt total that differs from its lines, a Z whose payment
// forms exceed its turnover, any Z number).  The gateway is the only guard, so the oracle holds
// them — over what was SIGNED (the persisted `PAYLOAD_XML`, whose sha256 O3 ties to the chain
// hash), not over what the harness meant to send.

/// The issued states (the document is the tax service's, or will be on the drain).
const ISSUED_STATES: [&str; 5] = ["SENT", "KVT1", "KVT2", "ACK", "OFFLINE_LOCAL_ACK"];

/// One start tag of the signed XML: its name and attributes.
type XmlTag = (String, BTreeMap<String, String>);

/// `(document_id hex, lnd, doc_type, state, total_sum_kop, payload_json, PAYLOAD_XML)`.
type SignedReceiptRow = (String, i64, String, String, Option<i64>, String, Vec<u8>);

/// A Z's shift receipt: `(doc_type, payload_json, snapshot payload_json, total_sum_kop)`.
type ZReceiptRow = (String, String, Option<String>, Option<i64>);

/// Per document: its `lnd` and the distinct signed-content hashes it went out with.
type SentContents<'a> = BTreeMap<&'a str, (Option<i64>, Vec<[u8; 32]>)>;

/// The start tags of the canonical XML, in order — enough of a reader for the flat
/// `<TAG A="v" …>` shape `xml::tag_attrs` writes (attributes double-quoted, `"` escaped inside
/// values).  Lossy on non-UTF-8 bytes, which only ever sit inside name values.
fn xml_start_tags(xml: &[u8]) -> Vec<XmlTag> {
    let text = String::from_utf8_lossy(xml);
    let mut tags = Vec::new();
    let mut rest: &str = &text;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let body = &rest[..close];
        rest = &rest[close + 1..];
        if body.starts_with('/') || body.starts_with('?') || body.starts_with('!') {
            continue;
        }
        let body = body.trim_end_matches('/');
        let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
        let name = body[..name_end].to_string();
        let mut attrs = BTreeMap::new();
        let mut a = &body[name_end..];
        while let Some(eq) = a.find("=\"") {
            let key = a[..eq].trim().to_string();
            let after = &a[eq + 2..];
            let Some(end) = after.find('"') else {
                break;
            };
            attrs.insert(key, after[..end].to_string());
            a = &after[end + 1..];
        }
        tags.push((name, attrs));
    }
    tags
}

fn attr_i64(tag: &XmlTag, key: &str) -> Result<Option<i64>, Divergence> {
    match tag.1.get(key) {
        None => Ok(None),
        Some(v) => v.parse::<i64>().map(Some).map_err(|e| {
            Divergence(format!(
                "receipt identity: <{} {key}=\"{v}\"> is not an integer: {e}",
                tag.0
            ))
        }),
    }
}

#[derive(Debug, Deserialize)]
struct StoredReceiptPayments {
    #[serde(default)]
    payments: Vec<StoredPaymentForZ>,
}

/// Fuzzer slice 1 — the arithmetic of ONE signed SELL / RETURN (audit row 20), checked over its
/// signed XML and its stored row.  In order (each its own message):
///   1. change legality — a `<M RM>` is given only from a cash-class leg (`T="0"`) of a SELL,
///      `0 ≤ RM ≤ SM` (change only when that leg covers it);
///   2. payments = total — when the receipt declares payment legs, `Σ(SM − RM) = <E SM>`, plus the
///      cash rounding of its legs, `Σ(SMP − SMM)` (a receipt with no legs, "cash implied", is
///      exempt; what a rounding may be is P15's, `cash_line`);
///   3. signed = stored — `<E SM>` is the stored declared total (`total_sum_kop`) and the signed
///      legs are the stored legs (`T`, `SM`, `RM`, in order): the Z and the drawer read the
///      stored ones;
///   4. total = lines — `<E SM> = Σ<P SM> − Σ<D SM> + Σ<S SM>`.
///
/// Pure (the caller reads the rows).
pub fn check_receipt_arithmetic(
    label: &str,
    doc_type: &str,
    total_sum_kop: Option<i64>,
    payload_json: &str,
    signed_xml: &[u8],
) -> Result<(), Divergence> {
    let tags = xml_start_tags(signed_xml);
    let mut legs: Vec<(String, i64, Option<i64>)> = Vec::new();
    let mut e_sm: Option<i64> = None;
    let mut lines: i64 = 0;
    let mut rounding: i64 = 0;
    for tag in &tags {
        match tag.0.as_str() {
            "M" => {
                rounding += attr_i64(tag, "SMP")?.unwrap_or(0) - attr_i64(tag, "SMM")?.unwrap_or(0);
                let t = tag.1.get("T").cloned().unwrap_or_default();
                let sm = attr_i64(tag, "SM")?.unwrap_or(0);
                legs.push((t, sm, attr_i64(tag, "RM")?));
            }
            "E" => e_sm = attr_i64(tag, "SM")?,
            "P" => lines += attr_i64(tag, "SM")?.unwrap_or(0),
            "D" => lines -= attr_i64(tag, "SM")?.unwrap_or(0),
            "S" => lines += attr_i64(tag, "SM")?.unwrap_or(0),
            _ => {}
        }
    }
    let e_sm = e_sm.ok_or_else(|| {
        Divergence(format!(
            "receipt identity: {label} ({doc_type}) — the signed XML has no <E SM> total"
        ))
    })?;

    // 1. change legality
    for (i, (t, sm, rm)) in legs.iter().enumerate() {
        let Some(rm) = *rm else {
            continue;
        };
        if t != "0" || doc_type != "SELL" || rm < 0 || rm > *sm {
            return Err(Divergence(format!(
                "receipt identity (change legality): {label} ({doc_type}) leg #{i} T={t:?} \
                 SM={sm} RM={rm} — change is given only on a SELL, only from a cash-class leg \
                 (T=\"0\"), and only up to what that leg handed over (0 ≤ RM ≤ SM)"
            )));
        }
    }

    // 2. payments = total
    if !legs.is_empty() {
        let settled: i64 = legs.iter().map(|(_, sm, rm)| sm - rm.unwrap_or(0)).sum();
        if settled != e_sm + rounding {
            return Err(Divergence(format!(
                "receipt identity (payments = total): {label} ({doc_type}) Σ(SM − RM) over its \
                 {} leg(s) = {settled} ≠ the signed total <E SM> = {e_sm} (cash rounding \
                 {rounding}) — the legs {legs:?} settle another sum than the receipt states",
                legs.len()
            )));
        }
    }

    // 3. signed = stored
    if total_sum_kop != Some(e_sm) {
        return Err(Divergence(format!(
            "receipt identity (signed = stored): {label} ({doc_type}) the signed <E SM> = \
             {e_sm} ≠ the stored declared total {total_sum_kop:?}"
        )));
    }
    let stored: StoredReceiptPayments = serde_json::from_str(payload_json).map_err(|e| {
        Divergence(format!(
            "receipt identity (signed = stored): {label} ({doc_type}) stored payload parse \
             failed: {e}"
        ))
    })?;
    let stored_legs: Vec<(String, i64, Option<i64>)> = stored
        .payments
        .iter()
        .map(|p| (p.type_code.clone(), p.sum_kop, p.rm))
        .collect();
    if stored_legs != legs {
        return Err(Divergence(format!(
            "receipt identity (signed = stored): {label} ({doc_type}) the signed legs {legs:?} \
             ≠ the stored legs {stored_legs:?} (T, SM, RM) — the Z and the drawer count the \
             stored ones"
        )));
    }

    // 4. total = lines
    if lines != e_sm {
        return Err(Divergence(format!(
            "receipt identity (total = lines): {label} ({doc_type}) the signed total <E SM> = \
             {e_sm} ≠ Σ<P SM> − Σ<D SM> + Σ<S SM> = {lines} — the receipt states another total \
             than its lines"
        )));
    }
    Ok(())
}

/// [`check_receipt_arithmetic`] over every SIGNED SELL / RETURN of `fiscal_number` (issued or
/// not: the arithmetic is fixed before signing, and a signed document may reach the server).
pub async fn check_receipt_identities(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), Divergence> {
    let rows: Vec<SignedReceiptRow> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), fd.lnd, fd.doc_type, fd.state, fd.total_sum_kop, \
                fd.payload_json, df.content \
         FROM fiscal_documents fd \
         JOIN document_files df ON df.document_id = fd.document_id AND df.kind = 'PAYLOAD_XML' \
         WHERE fd.fiscal_number = ? AND fd.doc_type IN ('SELL','RETURN') \
         ORDER BY fd.lnd",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("receipt identity: query failed: {e}")))?;
    for (doc, lnd, doc_type, state, total, payload, xml) in rows {
        let label = format!("fn {fiscal_number} lnd {lnd} doc {doc} [{state}]");
        check_receipt_arithmetic(&label, &doc_type, total, &payload, &xml)?;
    }
    Ok(())
}

/// Fuzzer slice 1 — Z-NUMBER CONTINUITY (audit row 21): over a register's ISSUED Z reports in
/// ledger order, every one carries a number and each is the previous one's + 1.  The first may
/// start anywhere (a register adopted from the server continues the server's count); a Z that was
/// not issued (refused, aborted, cancelled, held) is not in the sequence.  The tax service checks
/// no Z number (E15, E16): a skip or a repeat is the gateway's alone to catch.
///
/// Strict since #520 (operator decision 2026-12-13, option B — no gap in the Z numbering): a
/// definitely refused Z gives its number back (`node_state::give_back_z_report_number`) and the
/// retry carries the same N, the refused document keeping N as REJECTED (migration 050: a REJECTED
/// row no longer counts in `ux_fd_fn_zrn`).  Before #520 a refused Z kept its number and the next
/// issued Z skipped it — seed `cc f8ae47d0…`, `(Ruled, [ZBy{senior, [Reject]}, ZBy{senior, [Ack,
/// Ack]}])` issued Z #1 then Z #3; the directed pin
/// `slice3_a_refused_z_gives_its_number_back_to_the_retry` drives that sequence.  Pure over
/// `(lnd, state, z_report_number)` rows in `lnd` order.
pub fn check_z_numbers(
    fiscal_number: &str,
    rows: &[(i64, String, Option<i64>)],
) -> Result<(), Divergence> {
    let mut previous: Option<(i64, i64)> = None;
    for (lnd, state, number) in rows {
        if !ISSUED_STATES.contains(&state.as_str()) {
            continue;
        }
        let Some(number) = *number else {
            return Err(Divergence(format!(
                "Z continuity: fn {fiscal_number} issued Z at lnd {lnd} [{state}] carries no Z \
                 number"
            )));
        };
        if let Some((prev_lnd, prev)) = previous {
            if number != prev + 1 {
                return Err(Divergence(format!(
                    "Z continuity: fn {fiscal_number} issued Z #{number} (lnd {lnd} [{state}]) \
                     follows issued Z #{prev} (lnd {prev_lnd}) — issued Z numbers rise by \
                     exactly 1 (all Z rows: {rows:?})"
                )));
            }
        }
        previous = Some((*lnd, number));
    }
    Ok(())
}

/// [`check_z_numbers`] over `fiscal_number`'s ledger.
pub async fn check_z_number_continuity(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), Divergence> {
    let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT lnd, state, z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type IN ('Z_REPORT','SHIFT_CLOSE') ORDER BY lnd",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("Z continuity: query failed: {e}")))?;
    check_z_numbers(fiscal_number, &rows)
}

/// Fuzzer slice 1 — Z = TURNOVER (audit row 21): the Z's payment-form rows, summed, are the
/// shift's turnover as its receipts state it — Σ `sum_in_kop` = Σ the declared totals of the
/// shift's issued SELLs that declare payment legs, each plus its cash rounding (the money that
/// changed hands), Σ `sum_out_kop` = the same over its RETURNs (a receipt with no legs, "cash
/// implied", makes no form row and is left out of both sides).
/// Independent of how the oracle itself aggregates the forms: it compares the Z with the receipts'
/// own totals, so payment forms that exceed the turnover (E30: change not netted) fail here even
/// if the per-form aggregation agreed with them.  Pure.
pub fn check_z_turnover(
    label: &str,
    z_payload: &str,
    receipts: &[(String, String, Option<i64>)],
) -> Result<(), Divergence> {
    let real: ZPayload = serde_json::from_str(z_payload)
        .map_err(|e| Divergence(format!("Z identity: {label} Z payload parse failed: {e}")))?;
    let forms_in: i64 = real.payments.iter().map(|p| p.sum_in_kop).sum();
    let forms_out: i64 = real.payments.iter().map(|p| p.sum_out_kop).sum();
    let (mut turnover_in, mut turnover_out) = (0_i64, 0_i64);
    for (doc_type, payload, total) in receipts {
        let stored: StoredReceiptPayments = serde_json::from_str(payload).map_err(|e| {
            Divergence(format!(
                "Z identity: {label} receipt payload parse failed: {e}"
            ))
        })?;
        if stored.payments.is_empty() {
            continue;
        }
        let total = total.ok_or_else(|| {
            Divergence(format!(
                "Z identity: {label} an issued {doc_type} with payment legs has no declared total"
            ))
        })? + stored
            .payments
            .iter()
            .map(|p| p.smp.unwrap_or(0) - p.smm.unwrap_or(0))
            .sum::<i64>();
        match doc_type.as_str() {
            "SELL" => turnover_in += total,
            "RETURN" => turnover_out += total,
            other => {
                return Err(Divergence(format!(
                    "Z identity: {label} unexpected receipt doc_type {other:?}"
                )))
            }
        }
    }
    if (forms_in, forms_out) != (turnover_in, turnover_out) {
        return Err(Divergence(format!(
            "Z identity (forms = turnover): {label} Σ payment forms in/out = \
             {forms_in}/{forms_out} ≠ the shift's receipt turnover in/out = \
             {turnover_in}/{turnover_out} (forms {:?})",
            real.payments
        )));
    }
    Ok(())
}

/// Fuzzer slice 1 — every Z report minted at `lnd >= lnd_from` (i.e. by the op just run), issued
/// or not: its forms equal the turnover ([`check_z_turnover`]) and its whole payload equals the
/// oracle's own aggregation of its shift's issued receipts, net of change
/// (`check_z_payload_against_receipts`).  Checked as the op that minted it ends, against the
/// receipts as that op left them — the moment the Z was built from them.  (The latest-Z check
/// after a Z op, `check_latest_z_aggregation`, covered only the core Z ops; this covers a Z minted
/// by ANY op, e.g. the slice-3 `ZBy`.)
///
/// Issued is [`ISSUED_STATES`]: a Z over 24 h on an offline register goes over sales still `SENT` …
/// `KVT2` and must count them (bd `PRRO_GATE-tqmr`); any other Z waits for them, so for it the set
/// adds nothing. WHETHER the Z may go over them is the model's to say, not this identity's.
pub async fn check_new_z_identities(
    pool: &SqlitePool,
    fiscal_number: &str,
    lnd_from: i64,
) -> Result<(), Divergence> {
    let zs: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT lnd, state, payload_json FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type IN ('Z_REPORT','SHIFT_CLOSE') AND lnd >= ? \
         ORDER BY lnd",
    )
    .bind(fiscal_number)
    .bind(lnd_from)
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("Z identity: Z query failed: {e}")))?;
    for (lnd, state, z_payload) in zs {
        let label = format!("fn {fiscal_number} Z lnd {lnd} [{state}]");
        // The Z's own shift (`shift_id` is globally unique; `(fiscal_number, lnd)` names the Z).
        let rows: Vec<ZReceiptRow> = sqlx::query_as(
            "SELECT d.doc_type, d.payload_json, s.payload_json, d.total_sum_kop \
             FROM fiscal_documents d \
             LEFT JOIN signing_config_snapshots s ON s.id = d.signing_config_snapshot_id \
             WHERE d.shift_id = (SELECT z.shift_id FROM fiscal_documents z \
                                 WHERE z.fiscal_number = ? AND z.lnd = ?) \
               AND d.doc_type IN ('SELL','RETURN') \
               AND d.state IN ('SENT','KVT1','KVT2','ACK','OFFLINE_LOCAL_ACK') \
             ORDER BY d.lnd",
        )
        .bind(fiscal_number)
        .bind(lnd)
        .fetch_all(pool)
        .await
        .map_err(|e| Divergence(format!("Z identity: {label} receipt query failed: {e}")))?;
        let turnover: Vec<(String, String, Option<i64>)> = rows
            .iter()
            .map(|(t, p, _, total)| (t.clone(), p.clone(), *total))
            .collect();
        check_z_turnover(&label, &z_payload, &turnover)?;
        let for_z: Vec<(String, String, Option<String>)> =
            rows.into_iter().map(|(t, p, s, _)| (t, p, s)).collect();
        check_z_payload_against_receipts(&z_payload, &for_z)
            .map_err(|d| Divergence(format!("Z identity: {label}: {}", d.0)))?;
    }
    Ok(())
}

/// Fuzzer slice 1 — the whole stack, in the order that keeps each canary's message its own:
/// resend by bytes, receipt arithmetic, Z-number continuity, then the Z reports minted at
/// `lnd >= lnd_from` (pass `i64::MAX` to skip that last one).  Run after every op and at the
/// terminal; none of it depends on the model.
pub async fn check_ledger_identities(
    pool: &SqlitePool,
    fiscal_number: &str,
    lnd_from: i64,
) -> Result<(), Divergence> {
    check_wire_resends(pool, fiscal_number)?;
    check_receipt_identities(pool, fiscal_number).await?;
    check_z_number_continuity(pool, fiscal_number).await?;
    check_new_z_identities(pool, fiscal_number, lnd_from).await
}

// ── The 5th class — mirror-drift checks (Task 6) ────────────────────────────

/// Assert the load-bearing mirrors at a quiescent boundary.
///
/// Mirror-1 (`shifts.state` ↔ `node_state.shift_state`, #177), Mirror-3
/// (`inbox` ↔ ledger, check-5), the chain, and check-6d (cohort doc with a NULL
/// session) are already in the REAL scanner — we SURFACE any of its violations
/// as a `Divergence` (we do NOT re-implement them).
///
/// Mirror-2 (`offline_session` ↔ `drain_cohort`) is the EXACT predicate the
/// scanner does NOT contain: every drain-cohort doc must point at the ACTIVE
/// (OPEN / DRAINING) session.  check-6d only catches a NULL session; this also
/// catches a non-null but MISMATCHED (stale / foreign) session.  The predicate
/// is over DOCS — an empty active session is LEGAL (it is NOT "every session
/// must have docs"), so a session with zero cohort docs never false-positives.
pub async fn check_mirrors(pool: &SqlitePool) -> Result<(), Divergence> {
    // Mirror-1 / Mirror-3 / chain / check-6d — surface the real scanner.
    let violations = scan(pool)
        .await
        .map_err(|e| Divergence(format!("invariant_scan query failed: {e}")))?;
    if !violations.is_empty() {
        return Err(Divergence(format!(
            "invariant_scan (Mirror-1 / Mirror-3 / chain / check-6d): {violations:?}"
        )));
    }
    // HS-1 (migration 056) — every document the fuzzer's write path minted names its header.
    // Outside `scan` (frozen synthetic-ledger tests mint rows without one); here every document
    // comes from the production mint sites.
    let headerless = prro::db::invariant_scan::documents_without_header_snapshot(pool)
        .await
        .map_err(|e| Divergence(format!("header snapshot query failed: {e}")))?;
    if !headerless.is_empty() {
        return Err(Divergence(format!(
            "HS-1: documents without a header snapshot: {headerless:?}"
        )));
    }

    // Mirror-2 — the active (OPEN / DRAINING) session PER FN (the cohort the
    // drain scopes to; mirrors `current_open_or_draining_session`).
    //
    // X2 (W6 slice 2 — per-FN): fetch ALL active sessions with a deterministic
    // `ORDER BY` and guard the single-active-session-PER-FN invariant.
    // `ux_offline_active` is a partial unique index ON (fiscal_number), so one
    // active session per tenant is the LEGAL fleet topology — the breach this
    // sentinel surfaces is two active sessions on ONE fn (a schema-guard
    // regression a bare `LIMIT 1` would silently MASK by picking an arbitrary
    // row).
    let active_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT fiscal_number, lower(hex(offline_session_id)) FROM offline_sessions \
         WHERE state IN ('OPEN', 'DRAINING') ORDER BY fiscal_number, opened_at, \
         offline_session_id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("active-session query failed: {e}")))?;
    let mut active_by_fn: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for (fiscal_number, session_id) in active_rows {
        if let Some(first) = active_by_fn.get(&fiscal_number) {
            return Err(Divergence(format!(
                "X2: multiple active OPEN/DRAINING offline sessions on ONE fn \
                 {fiscal_number} (single-active-session-per-FN invariant breach): \
                 [{first:?}, {session_id:?}]"
            )));
        }
        active_by_fn.insert(fiscal_number, session_id);
    }

    // Every drain-cohort doc (offline-origin, in a non-terminal cohort state —
    // mirrors `list_drain_candidates_for_fn_ordered_by_lnd`), checked against ITS
    // OWN fn's active session.
    let cohort: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT fiscal_number, lower(hex(document_id)), \
                CASE WHEN offline_session_id IS NULL THEN NULL \
                     ELSE lower(hex(offline_session_id)) END \
         FROM fiscal_documents \
         WHERE offline_fiscal_no IS NOT NULL \
           AND state IN ('OFFLINE_LOCAL_ACK', 'SENT', 'KVT1', 'ERROR_RETRYABLE', 'KVT2')",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| Divergence(format!("cohort query failed: {e}")))?;

    for (doc_fn, doc_hex, doc_session) in cohort {
        match (doc_session, active_by_fn.get(&doc_fn)) {
            // NULL session — invisible to the session-scoped cohort.
            (None, _) => {
                return Err(Divergence(format!(
                    "Mirror-2: drain-cohort doc {doc_hex} has a NULL offline_session_id \
                     (invisible to the cohort)"
                )));
            }
            // Points at the active session — clean.
            (Some(d), Some(a)) if &d == a => {}
            // Non-null but MISMATCHED (the gap check-6d misses).
            (Some(d), Some(a)) => {
                return Err(Divergence(format!(
                    "Mirror-2: drain-cohort doc {doc_hex} session {d} != its fn's \
                     ({doc_fn}) active session {a}"
                )));
            }
            // A cohort doc with no active OPEN/DRAINING session — orphaned cohort.
            (Some(d), None) => {
                return Err(Divergence(format!(
                    "Mirror-2: drain-cohort doc {doc_hex} references session {d} \
                     but its fn ({doc_fn}) has no active OPEN/DRAINING session"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taxable_receipt_rows() -> Vec<(String, String, Option<String>)> {
        vec![(
            "SELL".to_string(),
            r#"{"items":[{"tax_group_1":1,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#
                .to_string(),
            Some(
                r#"{"driver_mapping":[],"groups":[{"dtpr_bps":0,"tx":1,"txal":0,"txpr_bps":2000,"txty":0}],"kind":"check_tax_mapping_v1"}"#
                    .to_string(),
            ),
        )]
    }

    #[test]
    fn z_aggregation_oracle_accepts_independently_computed_taxable_payload() {
        let z = r#"{"payments":[{"name":"Cash","sum_in_kop":15000,"sum_out_kop":0,"type_code":"0"}],"tax_summaries":[{"tx":1,"tx_short_form":false,"txpr":"20.00","txal":0,"txty":0,"dtpr":"0.00","smi":15000,"smo":0,"txi":2500,"txo":0}],"sell_count":1,"return_count":0}"#;
        check_z_payload_against_receipts(z, &taxable_receipt_rows())
            .expect("matching taxable Z payload must pass");
    }

    #[test]
    fn z_aggregation_oracle_catches_payment_drift() {
        let z = r#"{"payments":[{"name":"Cash","sum_in_kop":14999,"sum_out_kop":0,"type_code":"0"}],"tax_summaries":[{"tx":1,"tx_short_form":false,"txpr":"20.00","txal":0,"txty":0,"dtpr":"0.00","smi":15000,"smo":0,"txi":2500,"txo":0}],"sell_count":1,"return_count":0}"#;
        assert!(
            check_z_payload_against_receipts(z, &taxable_receipt_rows()).is_err(),
            "wrong Z payment turnover must fail the oracle"
        );
    }

    /// A signed SELL as `xml::tag_attrs` writes it: one line, its legs, the total.
    fn signed_sell(lines: &str, legs: &str, total: i64) -> String {
        format!(
            r#"<?xml version="1.0" encoding="windows-1251"?><RQ V="1"><DAT DI="1" V="1"><C T="0">{lines}{legs}<E FN="1" N="9" NO="1" SM="{total}" TS="20260101120000"><TX TX="1"></TX></E></C><TS>20260101120000</TS></DAT><MAC></MAC></RQ>"#
        )
    }

    const LINE_150: &str = r#"<P C="1" N="1" NM="Item" PRC="15000" Q="1000" SM="15000"></P>"#;

    #[test]
    fn receipt_arithmetic_accepts_exact_and_change_shapes() {
        let exact = signed_sell(
            LINE_150,
            r#"<M N="2" NM="Cash" SM="15000" T="0"></M>"#,
            15000,
        );
        let stored = r#"{"items":[],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
        check_receipt_arithmetic("t", "SELL", Some(15000), stored, exact.as_bytes())
            .expect("an exact one-leg cash receipt");
        // Card 10000 + cash 10000 for 15000: change 5000 from the cash leg.
        let change = signed_sell(
            LINE_150,
            r#"<M N="2" NM="Card" SM="10000" T="1"></M><M N="3" NM="Cash" RM="5000" SM="10000" T="0"></M>"#,
            15000,
        );
        let stored = r#"{"items":[],"payments":[{"name":"Card","sum_kop":10000,"type_code":"1"},{"name":"Cash","sum_kop":10000,"type_code":"0","rm":5000}]}"#;
        check_receipt_arithmetic("t", "SELL", Some(15000), stored, change.as_bytes())
            .expect("change from the cash leg it is covered by");
        // No legs ("cash implied") is exempt from the payments identity.
        let implied = signed_sell(LINE_150, "", 15000);
        check_receipt_arithmetic(
            "t",
            "SELL",
            Some(15000),
            r#"{"items":[],"payments":[]}"#,
            implied.as_bytes(),
        )
        .expect("a receipt with no payment legs");
    }

    #[test]
    fn receipt_arithmetic_catches_each_broken_identity() {
        let case = |legs: &str, total: i64, stored_total: i64, stored: &str, lines: &str| {
            let xml = signed_sell(lines, legs, total);
            check_receipt_arithmetic("t", "SELL", Some(stored_total), stored, xml.as_bytes())
                .expect_err("must be caught")
                .0
        };
        let cash = r#"{"items":[],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
        // 1. change from a card leg; change above its leg.
        let card_change = r#"{"items":[],"payments":[{"name":"Card","sum_kop":20000,"type_code":"1","rm":5000}]}"#;
        let msg = case(
            r#"<M N="2" NM="Card" RM="5000" SM="20000" T="1"></M>"#,
            15000,
            15000,
            card_change,
            LINE_150,
        );
        assert!(msg.contains("change legality"), "{msg}");
        let msg = case(
            r#"<M N="2" NM="Cash" RM="15001" SM="15000" T="0"></M>"#,
            15000,
            15000,
            cash,
            LINE_150,
        );
        assert!(msg.contains("change legality"), "{msg}");
        // 2. overpayment with no change (E30).
        let msg = case(
            r#"<M N="2" NM="Cash" SM="20000" T="0"></M>"#,
            15000,
            15000,
            cash,
            LINE_150,
        );
        assert!(msg.contains("payments = total"), "{msg}");
        // 3. the signed total is not the stored one; the signed legs are not the stored ones.
        let msg = case(
            r#"<M N="2" NM="Cash" SM="15001" T="0"></M>"#,
            15001,
            15000,
            cash,
            LINE_150,
        );
        assert!(msg.contains("signed = stored"), "{msg}");
        let msg = case(
            r#"<M N="2" NM="Cash" SM="15000" T="1"></M>"#,
            15000,
            15000,
            cash,
            LINE_150,
        );
        assert!(msg.contains("signed = stored"), "{msg}");
        // 4. a total other than the lines (E31–E38).
        let msg = case(
            r#"<M N="2" NM="Cash" SM="15000" T="0"></M>"#,
            15000,
            15000,
            cash,
            r#"<P C="1" N="1" NM="Item" PRC="15000" Q="1000" SM="15000"></P><D N="2" NI="1" SM="100" TY="0"></D>"#,
        );
        assert!(msg.contains("total = lines"), "{msg}");
    }

    #[test]
    fn z_numbers_rise_by_exactly_one_over_issued_reports() {
        let row = |lnd: i64, state: &str, n: Option<i64>| (lnd, state.to_string(), n);
        check_z_numbers("f", &[row(3, "ACK", Some(7)), row(9, "ACK", Some(8))])
            .expect("a run may start anywhere and rise by one");
        check_z_numbers(
            "f",
            &[
                row(3, "ACK", Some(1)),
                row(5, "REJECTED", None),
                row(9, "OFFLINE_LOCAL_ACK", Some(2)),
            ],
        )
        .expect("a refused Z with no number is not in the sequence");
        // #520: the refused Z keeps #2 as REJECTED and the retry carries #2 again.
        check_z_numbers(
            "f",
            &[
                row(1, "ACK", Some(1)),
                row(6, "REJECTED", Some(2)),
                row(7, "ACK", Some(2)),
            ],
        )
        .expect("the retry of a refused Z carries its number");
        let skip = check_z_numbers("f", &[row(3, "ACK", Some(1)), row(9, "ACK", Some(3))]);
        assert!(skip.expect_err("a skip").0.contains("Z continuity"));
        // Before #520: the refused Z held #2 and the retry skipped to #3 — a gap, even though a
        // refused row holds the missing number.
        let skip_past_refused = check_z_numbers(
            "f",
            &[
                row(1, "ACK", Some(1)),
                row(6, "REJECTED", Some(2)),
                row(7, "ACK", Some(3)),
            ],
        );
        assert!(
            skip_past_refused.is_err(),
            "a refused Z's number skipped by the retry"
        );
        let repeat = check_z_numbers("f", &[row(3, "ACK", Some(2)), row(9, "SENT", Some(2))]);
        assert!(repeat.is_err(), "a repeated number");
        let unnumbered = check_z_numbers("f", &[row(3, "ACK", None)]);
        assert!(unnumbered.is_err(), "an issued Z without a number");
    }

    #[test]
    fn z_turnover_is_the_receipts_totals_net_of_change() {
        let receipts = vec![
            (
                "SELL".to_string(),
                r#"{"items":[],"payments":[{"name":"Cash","sum_kop":20000,"type_code":"0","rm":5000}]}"#.to_string(),
                Some(15000),
            ),
            (
                "RETURN".to_string(),
                r#"{"items":[],"payments":[{"name":"Cash","sum_kop":4000,"type_code":"0"}]}"#
                    .to_string(),
                Some(4000),
            ),
            (
                "SELL".to_string(),
                r#"{"items":[],"payments":[]}"#.to_string(),
                Some(999),
            ),
        ];
        let net = r#"{"payments":[{"name":"Cash","sum_in_kop":15000,"sum_out_kop":4000,"type_code":"0"}],"sell_count":2,"return_count":1}"#;
        check_z_turnover("z", net, &receipts).expect("forms net of change = turnover");
        // E30: the cash form summed gross (20000) exceeds the turnover (15000).
        let gross = r#"{"payments":[{"name":"Cash","sum_in_kop":20000,"sum_out_kop":4000,"type_code":"0"}],"sell_count":2,"return_count":1}"#;
        let msg = check_z_turnover("z", gross, &receipts)
            .expect_err("gross Z")
            .0;
        assert!(msg.contains("forms = turnover"), "{msg}");
    }

    #[test]
    fn z_aggregation_oracle_catches_tax_drift() {
        let z = r#"{"payments":[{"name":"Cash","sum_in_kop":15000,"sum_out_kop":0,"type_code":"0"}],"tax_summaries":[{"tx":1,"tx_short_form":false,"txpr":"20.00","txal":0,"txty":0,"dtpr":"0.00","smi":15000,"smo":0,"txi":2499,"txo":0}],"sell_count":1,"return_count":0}"#;
        assert!(
            check_z_payload_against_receipts(z, &taxable_receipt_rows()).is_err(),
            "wrong Z TXS amount must fail the oracle"
        );
    }
}
