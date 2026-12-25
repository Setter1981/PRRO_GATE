//! Migration 052 — a register's cash in the drawer across shifts (operator decision 2026-12-14).
//!
//! - `reset` (the default; no `cash_carry_settings` row): a new shift opens with 0, like WebCheck's
//!   `Nal()` — the X report, the cash-out guards (a cash return, a service withdrawal, a card
//!   cash-out) count only the shift's own cash; the cashiers record the morning float with a
//!   service deposit.
//! - `carry`: a new shift opens with the previous shift's closing drawer (the behaviour before).
//!
//! The closing drawer is still stored on every close (#515); only its use as the next opening
//! depends on the mode. The shift records the mode it opened in (`shifts.opening_cash_mode`), so a
//! change applies from the next shift open, and the invariant scan's cash-anchor check re-derives
//! every shift's opening under its own mode.
//!
//! Driven through the production write path with the fuzzer's interpreter (reused verbatim
//! through `#[path]`, as `fuzz_finding_cash_anchor_drift.rs` does): the cash amount of every sale,
//! return, service deposit / withdrawal and card cash-out is 15 000 kop. Nothing contacts a server.
//!
//! Canaries (build server; each RED, then reverted): the reset opening made the carry
//! (`CashCarryMode::opening_kop`), the scan reading every shift as CARRY, the write path recording
//! the register's mode as CARRY on every shift, the default made CARRY — see the report of the
//! change for the tests each one turned RED.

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

/// The production start entry the interpreter's `Reboot` drives — the same shim as
/// `fuzz_finding_cash_anchor_drift.rs` (no op here reboots).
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

use op::{DpsScript, Op};
use prro::admin_w4_z0::set_cash_carry_by;
use prro::db::invariant_scan::{scan, Violation};
use prro::db::repositories::cash_carry_settings::{self, CashCarryMode};
use sqlx::SqlitePool;

/// The interpreter's cash amount (`model::CASH_AMOUNT_KOP`).
const KOP: i64 = 15_000;

/// One shift row: `(state, cash_balance_kop, opening_cash_mode)`.
type ShiftRow = (String, i64, String);

async fn run(ctx: &mut interp::FuzzCtx, ops: &[Op]) {
    for op in ops {
        let out = interp::run_op(ctx, op).await;
        eprintln!("TRACE op {op:?} -> {out:?}");
    }
}

/// Every shift of the register in creation order.
async fn shifts(pool: &SqlitePool, fn_id: &str) -> Vec<ShiftRow> {
    let rows: Vec<ShiftRow> = sqlx::query_as(
        "SELECT state, cash_balance_kop, opening_cash_mode FROM shifts \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(fn_id)
    .fetch_all(pool)
    .await
    .unwrap();
    eprintln!("TRACE shifts={rows:?}");
    rows
}

fn row(state: &str, kop: i64, mode: &str) -> ShiftRow {
    (state.to_string(), kop, mode.to_string())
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

async fn violations(pool: &SqlitePool) -> Vec<Violation> {
    let v = scan(pool).await.unwrap();
    eprintln!("TRACE scan={v:?}");
    v
}

/// The operator's setting, through the function both entries call (CLI and admin page).
async fn set_mode(ctx: &interp::FuzzCtx, mode: CashCarryMode) {
    set_cash_carry_by(&ctx.pool, ctx.fn_id(), mode, None)
        .await
        .expect("set the register's cash mode");
}

async fn docs_of(ctx: &interp::FuzzCtx, doc_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(ctx.fn_id())
    .bind(doc_type)
    .fetch_one(&ctx.pool)
    .await
    .unwrap()
}

/// A cash-out refused by the in-lease cash guard (INV-21): no document.
fn refused_for_cash(out: &interp::RealOutcome) -> bool {
    matches!(out, interp::RealOutcome::Refused(s)
        if s.contains("CASH_INSUFFICIENT") || s.contains("CashInsufficient"))
}

/// Seed `n` offline codes (the operator's command) and take the register offline (production's
/// entry) — what slice 3 of the fuzzer does before an offline open.
async fn go_offline(ctx: &interp::FuzzCtx, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("CC-{}-{i}", ctx.fn_id())).collect();
    prro::admin::seed_dps_offline_codes(&ctx.pool, ctx.fn_id(), &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(
        &ctx.pool,
        ctx.fn_id(),
        "test: the tax service is unreachable",
    )
    .await
    .expect("go offline");
}

// ── reset (the default) ─────────────────────────────────────────────────────

/// A register nobody configured is RESET: yesterday's cash stays in yesterday's shift (its closing
/// drawer is still stored), the next shift opens with 0, and the X report shows only this
/// shift's cash.
#[tokio::test]
async fn reset_is_the_default_after_a_z_the_next_shift_opens_with_zero() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    assert_eq!(
        cash_carry_settings::get(&ctx.pool, &fn_id).await.unwrap(),
        CashCarryMode::Reset,
        "no row: the default"
    );
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    assert_eq!(
        shifts(&ctx.pool, &fn_id).await,
        vec![
            // The fixture's shift (created raw, as a pre-052 row: CARRY), closed by its Z with its
            // closing drawer stored.
            row("CLOSED", KOP, "CARRY"),
            row("OPENED", 0, "RESET"),
        ]
    );
    assert_eq!(
        x_report(&mut ctx).await,
        0,
        "yesterday's cash is not in the drawer"
    );

    run(&mut ctx, &[Op::OnlineSell(DpsScript::ack_path())]).await;
    assert_eq!(x_report(&mut ctx).await, KOP, "only this shift's sale");
    assert_eq!(
        prro::services::cash_ledger::reconcile_opening_anchor(&ctx.pool, &fn_id)
            .await
            .unwrap(),
        Some((0, 0))
    );
    assert!(violations(&ctx.pool).await.is_empty());
}

/// RESET: a withdrawal (and a cash return, and a card cash-out) larger than the SHIFT's cash is
/// refused although yesterday's 15 000 was left in the drawer; a morning service deposit then
/// allows the withdrawal.
#[tokio::test]
async fn reset_a_withdrawal_over_the_shifts_cash_is_refused_until_a_morning_deposit() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;

    for op in [
        Op::OnlineServiceOut(DpsScript::ack_path()),
        Op::OnlineReturn(DpsScript::ack_path()),
        Op::OnlineEpz(DpsScript::ack_path()),
    ] {
        let out = interp::run_op(&mut ctx, &op).await;
        eprintln!("TRACE op {op:?} -> {out:?}");
        assert!(
            refused_for_cash(&out),
            "{op:?} over an empty drawer: {out:?}"
        );
    }
    assert_eq!(docs_of(&ctx, "SERVICE_OUT").await, 0);
    assert_eq!(docs_of(&ctx, "RETURN").await, 0);
    assert_eq!(docs_of(&ctx, "CASH_ADVANCE_EPZ").await, 0);
    assert_eq!(x_report(&mut ctx).await, 0);

    // The morning float, then the withdrawal.
    run(&mut ctx, &[Op::OnlineServiceIn(DpsScript::ack_path())]).await;
    assert_eq!(x_report(&mut ctx).await, KOP);
    let out = interp::run_op(&mut ctx, &Op::OnlineServiceOut(DpsScript::ack_path())).await;
    eprintln!("TRACE op OnlineServiceOut -> {out:?}");
    assert!(
        matches!(out, interp::RealOutcome::Doc(_)),
        "a 15 000 withdrawal from the deposited 15 000 is admitted: {out:?}"
    );
    assert_eq!(docs_of(&ctx, "SERVICE_OUT").await, 1);
    assert_eq!(x_report(&mut ctx).await, 0);
    assert!(violations(&ctx.pool).await.is_empty());
}

// ── carry (pinned explicitly) ───────────────────────────────────────────────

/// CARRY, set explicitly: today's behaviour before 052 — the next shift opens with the previous
/// shift's closing drawer, and yesterday's cash can be withdrawn.
#[tokio::test]
async fn carry_pinned_the_next_shift_opens_with_the_previous_closing_drawer() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    set_mode(&ctx, CashCarryMode::Carry).await;
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    assert_eq!(
        shifts(&ctx.pool, &fn_id).await,
        vec![row("CLOSED", KOP, "CARRY"), row("OPENED", KOP, "CARRY")]
    );
    assert_eq!(x_report(&mut ctx).await, KOP);
    let out = interp::run_op(&mut ctx, &Op::OnlineServiceOut(DpsScript::ack_path())).await;
    eprintln!("TRACE op OnlineServiceOut -> {out:?}");
    assert!(
        matches!(out, interp::RealOutcome::Doc(_)),
        "the carried 15 000 can be withdrawn: {out:?}"
    );
    assert_eq!(x_report(&mut ctx).await, 0);
    assert!(violations(&ctx.pool).await.is_empty());
}

// ── a change applies from the next shift ────────────────────────────────────

/// The setting changed while a shift is open: that shift keeps the opening (and the mode) it got,
/// the next one opens under the new mode — in both directions — and the scan stays clean across
/// each switch (it judges every shift by the mode it opened in, not by today's setting).
#[tokio::test]
async fn switching_mid_shift_changes_only_the_next_shift_and_the_scan_stays_clean() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    set_mode(&ctx, CashCarryMode::Carry).await;
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
            Op::OnlineSell(DpsScript::ack_path()),
        ],
    )
    .await;
    assert_eq!(x_report(&mut ctx).await, 2 * KOP);

    // CARRY → RESET with shift 2 open: shift 2 is unchanged.
    set_mode(&ctx, CashCarryMode::Reset).await;
    assert_eq!(x_report(&mut ctx).await, 2 * KOP);
    assert_eq!(
        shifts(&ctx.pool, &fn_id).await[1],
        row("OPENED", KOP, "CARRY")
    );
    assert!(violations(&ctx.pool).await.is_empty());

    // Its Z stores its 30 000; shift 3 opens under RESET.
    run(
        &mut ctx,
        &[
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    assert_eq!(
        shifts(&ctx.pool, &fn_id).await,
        vec![
            row("CLOSED", KOP, "CARRY"),
            row("CLOSED", 2 * KOP, "CARRY"),
            row("OPENED", 0, "RESET"),
        ]
    );
    assert_eq!(x_report(&mut ctx).await, 0);
    assert!(violations(&ctx.pool).await.is_empty());

    // RESET → CARRY with shift 3 open (after one sale): shift 3 is unchanged.
    run(&mut ctx, &[Op::OnlineSell(DpsScript::ack_path())]).await;
    set_mode(&ctx, CashCarryMode::Carry).await;
    assert_eq!(x_report(&mut ctx).await, KOP);
    assert_eq!(
        shifts(&ctx.pool, &fn_id).await[2],
        row("OPENED", 0, "RESET")
    );
    assert!(violations(&ctx.pool).await.is_empty());

    // Its Z stores its own 15 000; shift 4 opens under CARRY on it.
    run(
        &mut ctx,
        &[
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    assert_eq!(
        shifts(&ctx.pool, &fn_id).await,
        vec![
            row("CLOSED", KOP, "CARRY"),
            row("CLOSED", 2 * KOP, "CARRY"),
            row("CLOSED", KOP, "RESET"),
            row("OPENED", KOP, "CARRY"),
        ]
    );
    assert_eq!(x_report(&mut ctx).await, KOP);
    assert_eq!(
        prro::services::cash_ledger::reconcile_opening_anchor(&ctx.pool, &fn_id)
            .await
            .unwrap(),
        Some((KOP, KOP)),
        "shift 3 re-derived from 0 (its own RESET), not from shift 2's 30 000"
    );
    assert!(violations(&ctx.pool).await.is_empty());
}

// ── offline shift open ──────────────────────────────────────────────────────

/// An online shift closed with 15 000, the register goes offline, a shift opens OFFLINE (edge 2,
/// `OpenedLocalPendingDrain`), sells, and drains when the register is back online. Returns the
/// opening of the offline shift (its row while pending drain), its mode, and the X reports.
async fn offline_open_after_an_online_z(carry: bool) -> (ShiftRow, i64, i64, ShiftRow) {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    if carry {
        set_mode(&ctx, CashCarryMode::Carry).await;
    }
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
        ],
    )
    .await;
    go_offline(&ctx, 8).await;
    run(&mut ctx, &[Op::OfflineShiftOpen]).await;
    let pending = shifts(&ctx.pool, &fn_id).await[1].clone();
    let x_open = x_report(&mut ctx).await;
    run(&mut ctx, &[Op::OfflineSell]).await;
    let x_sold = x_report(&mut ctx).await;
    run(&mut ctx, &[Op::GoOnline(DpsScript::ack_path())]).await;
    let drained = shifts(&ctx.pool, &fn_id).await[1].clone();
    assert!(violations(&ctx.pool).await.is_empty());
    (pending, x_open, x_sold, drained)
}

#[tokio::test]
async fn reset_an_offline_shift_open_opens_with_zero() {
    let (pending, x_open, x_sold, drained) = offline_open_after_an_online_z(false).await;
    assert_eq!(pending, row("OPENED_LOCAL_PENDING_DRAIN", 0, "RESET"));
    assert_eq!(x_open, 0);
    assert_eq!(x_sold, KOP);
    assert_eq!(
        drained,
        row("OPENED", 0, "RESET"),
        "the drain keeps the opening"
    );
}

#[tokio::test]
async fn carry_an_offline_shift_open_opens_with_the_closing_drawer() {
    let (pending, x_open, x_sold, drained) = offline_open_after_an_online_z(true).await;
    assert_eq!(pending, row("OPENED_LOCAL_PENDING_DRAIN", KOP, "CARRY"));
    assert_eq!(x_open, KOP);
    assert_eq!(x_sold, 2 * KOP);
    assert_eq!(drained, row("OPENED", KOP, "CARRY"));
}

// ── the #515 path: an offline Z closed by the drain, then the next open ─────

/// Offline sale, offline Z, back online — the drain finalize closes the shift and stores its
/// closing drawer (#515) in both modes — then a new shift. Returns the two shift rows and the X.
async fn offline_z_drain_then_next_open(carry: bool) -> (Vec<ShiftRow>, i64) {
    let mut ctx = interp::FuzzCtx::new_offline_open_shift(6).await;
    let fn_id = ctx.fn_id().to_string();
    if carry {
        set_mode(&ctx, CashCarryMode::Carry).await;
    }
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
    let x = x_report(&mut ctx).await;
    assert!(violations(&ctx.pool).await.is_empty());
    (shifts(&ctx.pool, &fn_id).await, x)
}

#[tokio::test]
async fn reset_offline_z_drain_stores_the_closing_drawer_and_the_next_shift_opens_with_zero() {
    let (s, x) = offline_z_drain_then_next_open(false).await;
    assert_eq!(
        s,
        vec![row("CLOSED", KOP, "CARRY"), row("OPENED", 0, "RESET")]
    );
    assert_eq!(x, 0);
}

#[tokio::test]
async fn carry_offline_z_drain_the_next_shift_opens_with_the_closing_drawer() {
    let (s, x) = offline_z_drain_then_next_open(true).await;
    assert_eq!(
        s,
        vec![row("CLOSED", KOP, "CARRY"), row("OPENED", KOP, "CARRY")]
    );
    assert_eq!(x, KOP);
}

// ── the scan's teeth ────────────────────────────────────────────────────────

/// Sell, Z, open — then overwrite the open shift's stored opening with `tamper`.
async fn tampered_opening(carry: bool, tamper: i64) -> (interp::FuzzCtx, String) {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    if carry {
        set_mode(&ctx, CashCarryMode::Carry).await;
    }
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    assert!(violations(&ctx.pool).await.is_empty(), "clean before");
    sqlx::query(
        "UPDATE shifts SET cash_balance_kop = ? WHERE fiscal_number = ? AND state = 'OPENED'",
    )
    .bind(tamper)
    .bind(&fn_id)
    .execute(&ctx.pool)
    .await
    .unwrap();
    (ctx, fn_id)
}

/// RESET: a shift that opened with the carry instead of 0 is drift.
#[tokio::test]
async fn reset_the_scan_reports_a_reset_shift_opened_with_the_carry() {
    let (ctx, fn_id) = tampered_opening(false, KOP).await;
    assert_eq!(
        violations(&ctx.pool).await,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id,
            stored: KOP,
            re_derived: 0,
        }]
    );
}

/// CARRY: a shift that opened with 0 instead of the carry is drift (the #515 class).
#[tokio::test]
async fn carry_the_scan_reports_a_carry_shift_opened_with_zero() {
    let (ctx, fn_id) = tampered_opening(true, 0).await;
    assert_eq!(
        violations(&ctx.pool).await,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id,
            stored: 0,
            re_derived: KOP,
        }]
    );
}

/// The mode the scan applies is the one the SHIFT recorded, not the register's setting: a RESET
/// shift relabelled CARRY (its opening 0 left as it was) is drift, though the register says RESET.
#[tokio::test]
async fn the_scan_judges_a_shift_by_the_mode_it_recorded() {
    let mut ctx = interp::FuzzCtx::new_online_open_shift().await;
    let fn_id = ctx.fn_id().to_string();
    run(
        &mut ctx,
        &[
            Op::OnlineSell(DpsScript::ack_path()),
            Op::OnlineZReport(DpsScript::ack_path()),
            Op::OnlineShiftOpen(DpsScript::ack_path()),
        ],
    )
    .await;
    assert!(violations(&ctx.pool).await.is_empty());
    sqlx::query(
        "UPDATE shifts SET opening_cash_mode = 'CARRY' \
         WHERE fiscal_number = ? AND state = 'OPENED'",
    )
    .bind(&fn_id)
    .execute(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        cash_carry_settings::get(&ctx.pool, &fn_id).await.unwrap(),
        CashCarryMode::Reset
    );
    assert_eq!(
        violations(&ctx.pool).await,
        vec![Violation::CashAnchorDrift {
            fiscal_number: fn_id,
            stored: 0,
            re_derived: KOP,
        }]
    );
}
