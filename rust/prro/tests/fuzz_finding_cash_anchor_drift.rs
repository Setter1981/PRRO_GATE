//! Fuzzer finding 2026-12-13 — `CashAnchorDrift { fiscal_number: "4000000001", stored: 0,
//! re_derived: 15000 }` from `harness_online_seeded`, seed
//! `cc 3457a5d5f8629a3e2465c4acd91c4c6fa08e4d081129b810ee7501916802f960` (PR #486's mutation-gate
//! baseline run; reproduces on `main` 3fafe83b). Shrunk sequence:
//!
//! ```text
//! [L5Probe(Valid), SellWithClosedShift, OnlineShiftOpen([Superseded]),
//!  OperatorComplete(NotAccepted), OnlineShiftOpen([Ack, Ack])]
//! ```
//!
//! Three pins live here, each of TODAY's behaviour:
//!
//! 1. `seed_3457a5d5_*` — the finding itself is a FALSE POSITIVE of the scan. The 15 000 lives in
//!    the fixture shift that `SellWithClosedShift` closed through the test-only
//!    `FuzzCtx::force_shift_closed` (interp.rs), which flips `state` to CLOSED without persisting
//!    the closing cash. Check 16's skip for that seam (invariant_scan.rs, the `latest_closed`
//!    block) looks only at the LATEST closed shift; here the latest is the empty shift the operator
//!    rolled back (`Opening → Closed`, no counted document), so the skip does not fire and the
//!    re-derivation sums the seam shift's 15 000. A fix of the scan guard flips this pin.
//! 2. `operator_accepted_held_z_*` — a PRODUCTION defect the same check exposes once the seam is out
//!    of the way: an online Z whose answer is held, resolved by the operator as Accepted, closes the
//!    shift through `operator_completion` → `apply_shift_transition` WITHOUT the closing-cash write
//!    (`shifts::update_cash_balance_tx` has one caller: `confirm_shift_edge` on the live apply).
//!    The next shift opens on the closed shift's OPENING balance. A fix flips this pin.
//! 3. `offline_z_drain_*` — the same defect on the offline Z: the drain finalize closes the shift
//!    (`ClosingLocalPendingDrain → Closed`, backlog_drain.rs) without the closing-cash write.
//!
//! Canaries run on the build server 2026-12-13 (scratch branches, never merged):
//! - scan guard replaced by "any CLOSED shift that moved cash without a Z / SHIFT_CLOSE document"
//!   (`fuzz/canary-cash-oracle`): pin 1 RED (scan clean), the zero-opening operator pin and the
//!   offline pin RED (scan now reports the drift), the non-zero-opening operator pin stays GREEN;
//! - closing cash persisted in `shift::transition::apply_shift_transition` on every `→ Closed`
//!   (`fuzz/canary-cash-prod`): pin 1 stays GREEN (the seam bypasses production), the three
//!   production pins RED with the correct values (30 000 / 15 000 / 15 000).
//!
//! The fuzzer's interpreter is reused verbatim through `#[path]`; only `tip_guard` is replaced by a
//! shim carrying the one function the interpreter calls (its `Reboot`), because the real module's
//! directed pins need the full `run_harness` of `invariant_fuzzer.rs`. No op here reboots.

#![allow(dead_code)]

#[path = "invariant_fuzzer/model.rs"]
mod model;
#[path = "invariant_fuzzer/op.rs"]
mod op;

mod common;
#[path = "invariant_fuzzer/interp.rs"]
mod interp;
#[path = "invariant_fuzzer/oracle.rs"]
mod oracle;
#[path = "invariant_fuzzer/attached_crypto.rs"]
mod attached_crypto;

/// The production start entry the interpreter's `Reboot` drives — the same body as
/// `invariant_fuzzer/tip_guard.rs::start_one_fn`, without that module's harness-bound pins.
mod tip_guard {
    use std::collections::HashSet;

    use prro::services::reconciliation::boot_phase::ReconciliationSummary;
    use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
    use prro::BootError;

    pub async fn start_one_fn(
        app: &prro::App,
        fiscal_number: &str,
        view: RuntimeView<'_>,
    ) -> Result<ReconciliationSummary, BootError> {
        let register = fiscal_number.to_string();
        let runtime = ReconciliationRuntime::with_resolver(move |fn_id: &str| {
            (fn_id == register).then_some(view)
        });
        let start_set: HashSet<String> = HashSet::from([fiscal_number.to_string()]);
        let summary = app.reconcile_pending_for(runtime, &start_set).await?;
        let _ = prro::services::reconciliation::inbox_reaper::sweep(app.db(), None).await;
        Ok(summary)
    }
}

use op::{DpsScript, L5Kind, Op, OperatorResolutionKind};
use prro::db::invariant_scan::{scan, Violation};
use prro::db::repositories::fiscal_documents::counted_in_turnover;
use sqlx::SqlitePool;

/// One shift row as the scan and the carry see it.
#[derive(Debug)]
struct ShiftView {
    rowid: i64,
    state: String,
    cash_balance_kop: i64,
    closed_at: Option<String>,
    /// Documents of the shift the turnover counts (`counted_in_turnover`).
    counted_docs: usize,
    /// Closing documents (`Z_REPORT` / `SHIFT_CLOSE`) of the shift, in any state.
    close_docs: usize,
}

async fn run(ctx: &mut interp::FuzzCtx, ops: &[Op]) {
    for op in ops {
        let out = interp::run_op(ctx, op).await;
        eprintln!("TRACE op {op:?} -> {out:?}");
    }
}

/// Every shift of the register in insertion order, with its documents folded in; also printed.
async fn shifts(pool: &SqlitePool, fn_id: &str) -> Vec<ShiftView> {
    let rows: Vec<(i64, Vec<u8>, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT rowid, shift_id, state, cash_balance_kop, closed_at FROM shifts \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(fn_id)
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out = Vec::new();
    for (rowid, shift_id, state, cash_balance_kop, closed_at) in rows {
        let docs: Vec<(String, String, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT doc_type, state, offline_fiscal_no, server_fiscal_no FROM fiscal_documents \
             WHERE fiscal_number = ? AND shift_id = ? ORDER BY lnd",
        )
        .bind(fn_id)
        .bind(&shift_id)
        .fetch_all(pool)
        .await
        .unwrap();
        let counted_docs = docs
            .iter()
            .filter(|(_, st, ofn, sfn)| counted_in_turnover(st, *ofn, sfn.as_deref()))
            .count();
        let close_docs = docs
            .iter()
            .filter(|(t, ..)| t == "Z_REPORT" || t == "SHIFT_CLOSE")
            .count();
        let doc_list: Vec<String> = docs.iter().map(|(t, st, ..)| format!("{t}:{st}")).collect();
        eprintln!(
            "TRACE shift rowid={rowid} state={state} cash_balance_kop={cash_balance_kop} \
             closed_at={closed_at:?} docs={doc_list:?}"
        );
        out.push(ShiftView {
            rowid,
            state,
            cash_balance_kop,
            closed_at,
            counted_docs,
            close_docs,
        });
    }
    out
}

async fn drawer(pool: &SqlitePool, fn_id: &str) -> i64 {
    let kop = prro::services::cash_ledger::cash_on_hand_for_fn(pool, fn_id)
        .await
        .unwrap();
    eprintln!("TRACE cash_on_hand_for_fn={kop}");
    kop
}

/// `(re_derived, stored)` of the open shift's opening anchor — the pair Check 16 compares,
/// computed even where the scan's seam guard skips the comparison.
async fn anchor(pool: &SqlitePool, fn_id: &str) -> Option<(i64, i64)> {
    let a = prro::services::cash_ledger::reconcile_opening_anchor(pool, fn_id)
        .await
        .unwrap();
    eprintln!("TRACE reconcile_opening_anchor(re_derived, stored)={a:?}");
    a
}

async fn violations(pool: &SqlitePool) -> Vec<Violation> {
    let v = scan(pool).await.unwrap();
    eprintln!("TRACE scan={v:?}");
    v
}

/// PIN OF TODAY'S FALSE POSITIVE (oracle defect, not production). The exact shrunk sequence of
/// seed `3457a5d5…`: the scan reports drift, and every number of it comes from the shift closed by
/// the test seam. When the scan's seam guard is fixed this pin flips (the scan comes back clean).
#[tokio::test]
async fn seed_3457a5d5_cash_anchor_drift_comes_from_the_force_close_seam() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    run(
        &mut ctx,
        &[
            Op::L5Probe(L5Kind::Valid),
            Op::SellWithClosedShift,
            Op::OnlineShiftOpen(DpsScript::superseded_tip()),
            Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let s = shifts(&ctx.pool, &fn_id).await;
    let v = violations(&ctx.pool).await;
    drawer(&ctx.pool, &fn_id).await;

    // The finding, byte for byte as CI printed it.
    assert_eq!(
        v,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id.clone(),
            stored: 0,
            re_derived: 15_000,
        }]
    );
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 0)));
    assert_eq!(s.len(), 3, "fixture shift + rolled-back open + the open shift");
    // Shift 1 — the fixture shift: it holds the 15 000 cash sale and was closed by the TEST SEAM
    // (`force_shift_closed`): CLOSED with no closing document and its opening (0) still stored.
    // Production cannot produce this: its only close that leaves counted documents behind is a
    // closing document's (online Z apply / offline Z drain / operator ruling on a held Z).
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].cash_balance_kop, 0);
    assert!(s[0].counted_docs >= 1, "the L5 sale counts in shift 1");
    assert_eq!(s[0].close_docs, 0, "no Z / SHIFT_CLOSE: closed by the test seam");
    // Shift 2 — opened on the carry 0, its SHIFT_OPEN held and ruled NotAccepted: production's
    // operator rollback `Opening → Closed`. Nothing counts in it, so its opening IS its closing.
    assert_eq!(s[1].state, "CLOSED");
    assert_eq!(s[1].cash_balance_kop, 0);
    assert_eq!(s[1].counted_docs, 0);
    // This empty shift is the LATEST closed one, which is why the scan's seam guard
    // (latest closed has cash 0 AND counted documents) does not fire.
    // Shift 3 — the open shift, carrying shift 2's (correct) 0.
    assert_eq!(s[2].state, "OPENED");
    assert_eq!(s[2].cash_balance_kop, 0);
}

/// PIN OF TODAY'S WRONG BEHAVIOUR (production defect). A held online Z ruled Accepted by the
/// operator closes the shift without persisting its closing cash; the next shift opens on the
/// previous shift's OPENING. Here the opening is non-zero, so the scan's seam guard stays out of
/// the way and Check 16 reports the drift a production-only sequence produced. A fix (persist
/// `derive_closing_cash` on the operator's Accepted close) flips: shift 2 stores 30 000, shift 3
/// opens on 30 000, the drawer reads 30 000 and the scan is clean.
#[tokio::test]
async fn operator_accepted_held_z_loses_the_shift_cash_from_the_next_opening() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::superseded_tip()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let s = shifts(&ctx.pool, &fn_id).await;
    let v = violations(&ctx.pool).await;
    let kop = drawer(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 3);
    // Shift 1 — closed by a live Z: closing 15 000 persisted (the correct path).
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].cash_balance_kop, 15_000);
    // Shift 2 — opened on 15 000, sold 15 000 more, closed by the operator's Accepted ruling on
    // its held Z: the row still holds its OPENING 15 000 (correct closing: 30 000).
    assert_eq!(s[1].state, "CLOSED");
    assert_eq!(s[1].close_docs, 1);
    assert_eq!(s[1].cash_balance_kop, 15_000, "TODAY: opening kept; correct is 30 000");
    // Shift 3 — opens on the stale 15 000; the drawer is really 30 000.
    assert_eq!(s[2].state, "OPENED");
    assert_eq!(s[2].cash_balance_kop, 15_000, "TODAY: correct is 30 000");
    assert_eq!(kop, 15_000, "TODAY: the drawer reads 15 000 of the real 30 000");
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((30_000, 15_000)));
    assert_eq!(
        v,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id.clone(),
            stored: 15_000,
            re_derived: 30_000,
        }]
    );
}

/// The same defect from a zero opening — the fuzzer's fixture — where the scan's seam guard MASKS
/// it: the latest closed shift has cash 0 and counted documents, so Check 16 is skipped and the
/// scan is clean while the next shift opens on 0 instead of 15 000.
#[tokio::test]
async fn operator_accepted_held_z_from_a_zero_opening_is_masked_by_the_scan_guard() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::superseded_tip()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let s = shifts(&ctx.pool, &fn_id).await;
    let v = violations(&ctx.pool).await;
    let kop = drawer(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 2);
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].cash_balance_kop, 0, "TODAY: correct closing is 15 000");
    assert_eq!(s[1].cash_balance_kop, 0, "TODAY: correct opening is 15 000");
    assert_eq!(kop, 0, "TODAY: the drawer reads 0 of the real 15 000");
    // The journal itself knows: re-derived 15 000 against the stored 0.
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 0)));
    assert!(v.is_empty(), "TODAY: the seam guard hides the drift");
}

/// PIN OF TODAY'S WRONG BEHAVIOUR (production defect) on the offline Z: the drain finalize closes
/// the shift (`ClosingLocalPendingDrain → Closed`) without the closing-cash write, so the next
/// shift opens on the offline shift's OPENING. From the fixture's zero opening the scan guard masks
/// it (as above).
#[tokio::test]
async fn offline_z_drain_close_loses_the_shift_cash_from_the_next_opening() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(3).await;
    let fn_id = ctx.fn_id().to_string();
    run(
        &mut ctx,
        &[
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::GoOnline(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let s = shifts(&ctx.pool, &fn_id).await;
    let v = violations(&ctx.pool).await;
    let kop = drawer(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 2);
    assert_eq!(s[0].state, "CLOSED");
    assert!(s[0].counted_docs >= 1, "the offline sale counts in shift 1");
    assert_eq!(s[0].close_docs, 1, "closed by its own (offline) Z");
    assert_eq!(s[0].cash_balance_kop, 0, "TODAY: correct closing is 15 000");
    assert_eq!(s[1].state, "OPENED");
    assert_eq!(s[1].cash_balance_kop, 0, "TODAY: correct opening is 15 000");
    assert_eq!(kop, 0, "TODAY: the drawer reads 0 of the real 15 000");
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 0)));
    assert!(v.is_empty(), "TODAY: the seam guard hides the drift");
}
