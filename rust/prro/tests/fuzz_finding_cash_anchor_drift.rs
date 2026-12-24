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
//! The finding had two halves, both fixed on `fix/closing-cash-every-close`:
//!
//! 1. A PRODUCTION defect: a shift's closing cash (`shifts.cash_balance_kop` at close — the carry
//!    the next shift opens with) was written only on the live apply of an online Z
//!    (`confirm_shift_edge`). The drain finalize of an offline Z (`ClosingLocalPendingDrain →
//!    Closed`) and the operator's Accepted ruling on a held online Z (`Closing → Closed`) closed the
//!    shift without it, so the next shift opened on the closed shift's OPENING and that shift's net
//!    cash vanished from the drawer (X report, return / withdrawal guards, the next Z). Fixed in
//!    `services::shift::transition::apply_shift_transition`, now the one writer of the closing cash
//!    on every close by a closing document. The three production pins below (`operator_accepted_*`,
//!    `offline_z_drain_*`) used to pin the wrong values; they now pin the carried drawer.
//! 2. An ORACLE defect: Check 16's skip for the fuzzer's test-only `FuzzCtx::force_shift_closed`
//!    (interp.rs) looked only at the LATEST closed shift — here the empty shift the operator rolled
//!    back — so the seam shift's 15 000 surfaced as drift (pin 1, `seed_3457a5d5_*`); and its "stored
//!    0 over counted documents" signature is exactly what the production defect left from a zero
//!    opening, so it MASKED that defect. Replaced by "a CLOSED shift whose cash moved and which holds
//!    no closing document the tax service accepted" (`invariant_scan::closed_by_seam_with_cash`).
//!
//! Canaries (build server, 2026-12-13, reverted after each):
//! - production fix removed (the closing-cash write in `apply_shift_transition` deleted): the
//!   three production pins RED on the old values (shift 2 keeps 15 000 / the next opening 0 / the
//!   drawer 0), and every carried-drawer test below RED;
//! - scan rule loosened back to the former latest-closed-shift guard: the masked cases RED (a
//!   register carrying the pre-fix rows scans clean again).
//!
//! The fuzzer's interpreter is reused verbatim through `#[path]`; only `tip_guard` is replaced by a
//! shim carrying the one function the interpreter calls (its `Reboot`), because the real module's
//! directed pins need the full `run_harness` of `invariant_fuzzer.rs`. No op here reboots.
//!
//! Migration 052 (operator decision 2026-12-14): the carry became a register's setting whose
//! default is RESET (a new shift opens with 0, like WebCheck). Every pin here is about the CARRY —
//! the closing drawer handed to the next shift — so each register is set to CARRY first
//! (`FuzzCtx::set_cash_carry`); the reset mode has its own pins in `cash_carry_setting.rs`.

#![allow(dead_code)]

#[path = "invariant_fuzzer/model.rs"]
mod model;
#[path = "invariant_fuzzer/op.rs"]
mod op;

#[path = "invariant_fuzzer/attached_crypto.rs"]
mod attached_crypto;
mod common;
#[path = "invariant_fuzzer/interp.rs"]
mod interp;
#[path = "invariant_fuzzer/oracle.rs"]
mod oracle;
// The fuzzer's time axis (PRRO_GATE-91b) — the model and the interpreter use it.
#[path = "invariant_fuzzer/time_model.rs"]
mod time_model;
// The fuzzer's cash rounding — likewise.
#[path = "invariant_fuzzer/cash_line.rs"]
mod cash_line;
#[path = "invariant_fuzzer/rounded_request.rs"]
mod rounded_request;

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

/// `(rowid, shift_id, state, cash_balance_kop, closed_at)` of a `shifts` row.
type ShiftRowRaw = (i64, Vec<u8>, String, i64, Option<String>);

/// Every shift of the register in insertion order, with its documents folded in; also printed.
async fn shifts(pool: &SqlitePool, fn_id: &str) -> Vec<ShiftView> {
    let rows: Vec<ShiftRowRaw> = sqlx::query_as(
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

/// The X report (поточний звіт) through the real ingress dispatch — the drawer the cashier sees.
async fn x_report(ctx: &mut interp::FuzzCtx) -> i64 {
    match interp::run_op(ctx, &Op::XReport).await {
        interp::RealOutcome::XReport {
            cash_on_hand_kop, ..
        } => {
            eprintln!("TRACE x_report cash_on_hand_kop={cash_on_hand_kop}");
            cash_on_hand_kop
        }
        other => panic!("X report not served: {other:?}"),
    }
}

/// Rewrite a closed shift and the shift opened after it to the values a register that ran the
/// binary BEFORE the fix holds: the closed shift still storing its opening, the next shift opened
/// on it. Check 16 must report such a register — this is how the scan rule's teeth are shown now
/// that production no longer writes these values.
async fn restore_pre_fix_rows(pool: &SqlitePool, closed: &ShiftView, open: &ShiftView, kop: i64) {
    for rowid in [closed.rowid, open.rowid] {
        sqlx::query("UPDATE shifts SET cash_balance_kop = ? WHERE rowid = ?")
            .bind(kop)
            .bind(rowid)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// THE FINDING ITSELF — an oracle false positive, now gone. The exact shrunk sequence of seed
/// `3457a5d5…`: every number of the old drift came from the shift closed by the TEST SEAM. The
/// journal still re-derives 15 000 against the stored 0 (the seam never writes the closing cash),
/// and the scan's seam skip now recognises that shift although it is not the latest closed one.
#[tokio::test]
async fn seed_3457a5d5_cash_anchor_drift_comes_from_the_force_close_seam() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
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

    // The seam's own drift is still in the journal ...
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 0)));
    // ... and the scan skips it: clean (was `[CashAnchorDrift { stored: 0, re_derived: 15000 }]`).
    assert!(
        v.is_empty(),
        "the force-close seam's shift must be skipped: {v:?}"
    );
    assert_eq!(
        s.len(),
        3,
        "fixture shift + rolled-back open + the open shift"
    );
    // Shift 1 — the fixture shift: it holds the 15 000 cash sale and was closed by the TEST SEAM
    // (`force_shift_closed`): CLOSED with no closing document and its opening (0) still stored.
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].cash_balance_kop, 0);
    assert!(s[0].counted_docs >= 1, "the L5 sale counts in shift 1");
    assert_eq!(
        s[0].close_docs, 0,
        "no Z / SHIFT_CLOSE: closed by the test seam"
    );
    // Shift 2 — opened on the carry 0, its SHIFT_OPEN held and ruled NotAccepted: production's
    // operator rollback `Opening → Closed` (edge 16). Nothing counts in it, and the rollback keeps
    // its opening as its carry (no closing-cash derivation on a never-opened shift).
    assert_eq!(s[1].state, "CLOSED");
    assert_eq!(s[1].cash_balance_kop, 0);
    assert_eq!(s[1].counted_docs, 0);
    // Shift 3 — the open shift, carrying shift 2's 0.
    assert_eq!(s[2].state, "OPENED");
    assert_eq!(s[2].cash_balance_kop, 0);
}

/// PRODUCTION PIN (flipped by the fix). A held online Z ruled Accepted by the operator closes the
/// shift through `operator_completion` → `apply_shift_transition`, which now persists the closing
/// drawer: shift 2 (opened on 15 000, sold 15 000) stores 30 000, shift 3 opens on it, the drawer
/// reads 30 000 and the scan is clean. Before the fix: 15 000 / 15 000 / 15 000 and a
/// `CashAnchorDrift { stored: 15000, re_derived: 30000 }`.
#[tokio::test]
async fn operator_accepted_held_z_loses_the_shift_cash_from_the_next_opening() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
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
    // Shift 1 — closed by a live Z: closing 15 000.
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].cash_balance_kop, 15_000);
    // Shift 2 — opened on 15 000, sold 15 000 more, closed by the operator's Accepted ruling on
    // its held Z: its closing 30 000 is stored.
    assert_eq!(s[1].state, "CLOSED");
    assert_eq!(s[1].close_docs, 1);
    assert_eq!(
        s[1].cash_balance_kop, 30_000,
        "the ruled close stores its drawer"
    );
    // Shift 3 — opens on 30 000.
    assert_eq!(s[2].state, "OPENED");
    assert_eq!(s[2].cash_balance_kop, 30_000);
    assert_eq!(kop, 30_000);
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((30_000, 30_000)));
    assert!(v.is_empty(), "{v:?}");
}

/// PRODUCTION PIN (flipped by the fix) — the same close from a zero opening (the fuzzer's
/// fixture), which the former seam guard MASKED: the shift stores 15 000 and the next opens on it.
/// The scan's teeth: rewrite the two rows as the binary before the fix left them (0 / 0) and the
/// scan must name the drift — the former guard (latest closed stores 0 over counted documents)
/// called that register clean.
#[tokio::test]
async fn operator_accepted_held_z_from_a_zero_opening_is_masked_by_the_scan_guard() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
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
    assert_eq!(s[0].close_docs, 1);
    assert_eq!(s[0].cash_balance_kop, 15_000, "closing 15 000 (was 0)");
    assert_eq!(s[1].cash_balance_kop, 15_000, "opening 15 000 (was 0)");
    assert_eq!(kop, 15_000);
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 15_000)));
    assert!(v.is_empty(), "{v:?}");

    // A register that ran the defect: the scan reports it.
    restore_pre_fix_rows(&ctx.pool, &s[0], &s[1], 0).await;
    assert_eq!(
        violations(&ctx.pool).await,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id.clone(),
            stored: 0,
            re_derived: 15_000,
        }],
        "a closed shift with an accepted Z is never the seam — its drift must be reported"
    );
}

/// PRODUCTION PIN (flipped by the fix) on the offline Z: the drain finalize closes the shift
/// (`ClosingLocalPendingDrain → Closed`, edge 13) and now persists the closing drawer, so the next
/// shift opens on 15 000. Same scan teeth as above on the pre-fix rows.
#[tokio::test]
async fn offline_z_drain_close_loses_the_shift_cash_from_the_next_opening() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(3).await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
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
    assert_eq!(s[0].cash_balance_kop, 15_000, "closing 15 000 (was 0)");
    assert_eq!(s[1].state, "OPENED");
    assert_eq!(s[1].cash_balance_kop, 15_000, "opening 15 000 (was 0)");
    assert_eq!(kop, 15_000);
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 15_000)));
    assert!(v.is_empty(), "{v:?}");

    restore_pre_fix_rows(&ctx.pool, &s[0], &s[1], 0).await;
    assert_eq!(
        violations(&ctx.pool).await,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id.clone(),
            stored: 0,
            re_derived: 15_000,
        }],
        "a shift closed by its drained Z is never the seam — its drift must be reported"
    );
}

/// The everyday offline flow, end to end: offline sale, offline Z, back online (the drain closes
/// the shift), a new shift with one more sale — the X report shows both sales.
#[tokio::test]
async fn offline_z_drain_next_shift_x_report_shows_the_carried_drawer() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(3).await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
    run(
        &mut ctx,
        &[
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::GoOnline(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
    )
    .await;
    let x = x_report(&mut ctx).await;
    let s = shifts(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 2);
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[1].state, "OPENED");
    assert_eq!(
        s[1].cash_balance_kop, 15_000,
        "carried from the drained close"
    );
    assert_eq!(x, 30_000, "carry 15 000 + this shift's sale 15 000");
    assert!(violations(&ctx.pool).await.is_empty());
}

/// A held online Z ruled Accepted: the next shift's X report shows the carried drawer, and a cash
/// withdrawal against it is admitted — before the fix the drawer read 0 and the in-lease cash
/// guard refused it.
#[tokio::test]
async fn operator_accepted_held_z_next_shift_x_report_shows_the_carried_drawer() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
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
    assert_eq!(x_report(&mut ctx).await, 15_000);

    let out = interp::run_op(&mut ctx, &Op::OnlineServiceOut(DpsScript::ack_path())).await;
    eprintln!("TRACE op OnlineServiceOut -> {out:?}");
    assert!(
        matches!(out, interp::RealOutcome::Doc(_)),
        "a 15 000 withdrawal from the carried 15 000 is admitted: {out:?}"
    );
    assert_eq!(x_report(&mut ctx).await, 0);
    let s = shifts(&ctx.pool, &fn_id).await;
    assert_eq!(s[0].cash_balance_kop, 15_000);
    assert_eq!(s[1].cash_balance_kop, 15_000);
    assert!(violations(&ctx.pool).await.is_empty());
}

/// The live online Z is unchanged by moving its closing-cash write into the transition service —
/// one writer, one value: two shifts closed by live Zs store 15 000 then 30 000 (a second write on
/// top of the first would add the shift's cash twice).
#[tokio::test]
async fn online_z_closes_store_the_same_values_with_one_writer() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let x = x_report(&mut ctx).await;
    let s = shifts(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 3);
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].cash_balance_kop, 15_000);
    assert_eq!(s[1].state, "CLOSED");
    assert_eq!(s[1].cash_balance_kop, 30_000);
    assert_eq!(s[2].state, "OPENED");
    assert_eq!(s[2].cash_balance_kop, 30_000);
    assert_eq!(x, 30_000);
    assert!(violations(&ctx.pool).await.is_empty());
}

/// A shift closed with no cash movement hands on its opening unchanged — on the live path and on
/// the operator's Accepted ruling alike.
#[tokio::test]
async fn a_close_with_no_cash_movement_hands_on_its_opening() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            // Shift 2: no cash, closed by a live Z.
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            // Shift 3: no cash, closed by the operator's Accepted ruling on a held Z.
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::superseded_tip()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let x = x_report(&mut ctx).await;
    let s = shifts(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 4);
    for closed in &s[..3] {
        assert_eq!(closed.state, "CLOSED");
        assert_eq!(closed.cash_balance_kop, 15_000);
    }
    assert_eq!(s[3].state, "OPENED");
    assert_eq!(s[3].cash_balance_kop, 15_000);
    assert_eq!(x, 15_000);
    assert!(violations(&ctx.pool).await.is_empty());
}

/// Returns and service cash-in / cash-out of a shift closed by an offline Z count in the carry:
/// 2 sales (+30 000), 1 return (−15 000), 2 cash-ins (+30 000), 1 cash-out (−15 000) = 30 000.
/// (Dropping any one kind gives 45 000 / 15 000 / 0 — never 30 000.)
#[tokio::test]
async fn offline_z_drain_counts_returns_and_service_cash_of_the_closed_shift() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(12).await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
    run(
        &mut ctx,
        &[
            Op::OfflineSell,
            Op::OfflineSell,
            Op::OfflineReturn,
            Op::OfflineServiceIn,
            Op::OfflineServiceIn,
            Op::OfflineServiceOut,
            Op::OfflineZReport,
            Op::GoOnline(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let x = x_report(&mut ctx).await;
    let s = shifts(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 2);
    assert_eq!(s[0].state, "CLOSED");
    assert!(
        s[0].counted_docs >= 7,
        "6 cash documents + the Z, all drained"
    );
    assert_eq!(s[0].cash_balance_kop, 30_000);
    assert_eq!(s[1].cash_balance_kop, 30_000);
    assert_eq!(x, 30_000);
    assert!(violations(&ctx.pool).await.is_empty());
}

/// The same on the operator's Accepted ruling on a held online Z.
#[tokio::test]
async fn operator_accepted_held_z_counts_returns_and_service_cash_of_the_closed_shift() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineReturn(DpsScript::ack_path()),
            Op::OnlineServiceIn(DpsScript::ack_path()),
            Op::OnlineServiceIn(DpsScript::ack_path()),
            Op::OnlineServiceOut(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::superseded_tip()),
            Op::OperatorComplete(OperatorResolutionKind::Accepted),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    let x = x_report(&mut ctx).await;
    let s = shifts(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 2);
    assert_eq!(s[0].state, "CLOSED");
    assert!(s[0].counted_docs >= 7, "6 cash documents + the ruled Z");
    assert_eq!(s[0].cash_balance_kop, 30_000);
    assert_eq!(s[1].cash_balance_kop, 30_000);
    assert_eq!(x, 30_000);
    assert!(violations(&ctx.pool).await.is_empty());
}

/// The scan's seam skip asks whether the tax service ACCEPTED a closing document, not whether one
/// exists: the seam can close a shift whose offline Z still rests `OFFLINE_LOCAL_ACK` (production
/// keeps such a shift pending-drain). Its 15 000 is the seam's, not a production close's.
#[tokio::test]
async fn seam_close_over_an_unaccepted_offline_z_is_skipped_by_the_scan() {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(6).await;
    let fn_id = ctx.fn_id().to_string();
    ctx.set_cash_carry().await;
    run(
        &mut ctx,
        &[
            Op::OfflineSell,
            Op::OfflineZReport,
            Op::SellWithClosedShift,
            Op::OfflineShiftOpen,
        ],
    )
    .await;
    let s = shifts(&ctx.pool, &fn_id).await;

    assert_eq!(s.len(), 2);
    assert_eq!(s[0].state, "CLOSED");
    assert_eq!(s[0].close_docs, 1, "its offline Z exists ...");
    assert_eq!(
        s[0].cash_balance_kop, 0,
        "... but the seam closed it, without the write"
    );
    assert_eq!(s[1].state, "OPENED_LOCAL_PENDING_DRAIN");
    assert_eq!(anchor(&ctx.pool, &fn_id).await, Some((15_000, 0)));
    assert!(violations(&ctx.pool).await.is_empty());
}

/// The seam itself, edge by edge: of the 18 whitelisted shift edges exactly the two closes by a
/// closing document — 10 `Closing → Closed` and 13 `ClosingLocalPendingDrain → Closed` — store the
/// closing drawer (opening 10 000 + a counted 15 000 cash sale). Every other edge leaves the stored
/// opening alone; in particular the operator's rollback moves to CLOSED (16 `Opening → Closed`,
/// 17 `OpenedLocalPendingDrain → Closed`), which run BEFORE the core cancels the shift's offline
/// cohort and so must not count it.
#[tokio::test]
async fn only_the_closes_by_a_closing_document_store_the_closing_cash() {
    use prro::db::models::enums::ShiftState as S;
    use prro::db::models::ids::ShiftId;
    use prro::db::repositories::shifts::{allowed_transition, TransitionOutcome};
    use prro::db::types::DbShiftId;

    const ALL: [S; 9] = [
        S::Created,
        S::Opening,
        S::OpenedLocalPendingDrain,
        S::Opened,
        S::ClosingLocalPendingDrain,
        S::Closing,
        S::Closed,
        S::RequiresManualReconciliation,
        S::Error,
    ];
    const OPENING: i64 = 10_000;
    const SALE: i64 = 15_000;

    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("seam.db"))
        .await
        .unwrap();
    let mut edges = 0u8;
    for from in ALL {
        for to in ALL {
            if !allowed_transition(from, to) {
                continue;
            }
            edges += 1;
            let fn_id = format!("41000000{edges:02}");
            let shift_id = ShiftId::new();
            sqlx::query(
                "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
                 VALUES (?, '12345678', 'test')",
            )
            .bind(&fn_id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
                    next_lnd) VALUES (?, 'ONLINE', ?, ?, 2)",
            )
            .bind(&fn_id)
            .bind(from.as_str())
            .bind(DbShiftId(shift_id))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
                    opened_by_cashier_id) VALUES (?, ?, ?, 'ONLINE', ?, 'test-cashier')",
            )
            .bind(DbShiftId(shift_id))
            .bind(&fn_id)
            .bind(from.as_str())
            .bind(OPENING)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, \
                    lnd, doc_type, state, backend_profile_id, transport_profile_id, fs_mode, \
                    business_ts, payload_json, payload_sha256_canonical) \
                 VALUES (?, ?, ?, ?, 1, 'SELL', 'ACK', 'b1', 't1', 'ONLINE', \
                    '2026-12-13T10:00:00Z', ?, ?)",
            )
            .bind(vec![edges; 16])
            .bind(vec![edges ^ 0xFF; 16])
            .bind(&fn_id)
            .bind(DbShiftId(shift_id))
            .bind(format!(
                r#"{{"payments":[{{"type_code":"0","sum_kop":{SALE}}}]}}"#
            ))
            .bind(vec![0u8; 32])
            .execute(&pool)
            .await
            .unwrap();

            let register = fn_id.clone();
            let outcome = prro::db::tx::with_immediate(&pool, move |tx| {
                Box::pin(async move {
                    prro::services::shift::transition::apply_shift_transition(
                        tx, &register, shift_id, from, to,
                    )
                    .await
                })
            })
            .await
            .unwrap();
            assert_eq!(outcome, TransitionOutcome::Applied, "{from:?} → {to:?}");

            let stored: i64 =
                sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
                    .bind(DbShiftId(shift_id))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let closes_by_closing_document = matches!(
                (from, to),
                (S::Closing, S::Closed) | (S::ClosingLocalPendingDrain, S::Closed)
            );
            let expected = if closes_by_closing_document {
                OPENING + SALE
            } else {
                OPENING
            };
            eprintln!("TRACE edge {from:?} -> {to:?}: cash_balance_kop={stored}");
            assert_eq!(stored, expected, "{from:?} → {to:?}");
        }
    }
    assert_eq!(edges, 18, "every whitelisted edge was driven");
}
