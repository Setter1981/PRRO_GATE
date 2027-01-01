//! An outage of several days with a new shift opened every day beside the ones closed offline
//! (design "a new shift during a long outage", slice 5): the whole way through the REAL ingress
//! core, write path, automatic Z, the supervisor's own probe and drain, the operator's actions —
//! over a stub tax service that checks the chain.
//!
//! * three days under the emergency regime (the 36 h / 168 h limits lifted; the offline codes stay
//!   mandatory): the ledger oracle clean after every step;
//! * the same without it: what is refused once the session passes 36 h;
//! * an outage of 30 hours inside the law;
//! * the link lost again while a closing Z itself is being delivered: the next shift opens beside
//!   it, and what becomes of both;
//! * two stopped shifts: every way out but the resend refused by its code;
//! * the drawer a detaching open hands on, and what becomes of it when a receipt is escalated
//!   afterwards.
//!
//! Time passes by moving the ledger's own times back ([`hours_pass`]): what the limits read are the
//! SHIFT_OPEN's `business_ts` and the sessions' times. Made-up register and names; nothing leaves
//! the machine.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::admin::AdminError;
use prro::db::invariant_scan::assert_clean;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use prro::db::repositories::cashier_roles::{self, CashierRole};
use prro::operator_actions::{ActionOutcome, ActionRequest};
use prro::runtime::supervisor::{
    drain_tick_for_testing, probe_tick_for_testing, HeldProbeLoopForTesting,
};
use prro::services::reconciliation::delivery_resume;
use prro::services::reconciliation::operator_completion::DeliverRestRefused;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::{compute_budgets_for_fn, SystemClock};
use prro::services::write_path::AutoZOutcome;
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
/// The cash of one [`CASH_SALE`].
const KOP: i64 = 1500;
const EMERGENCY: &str = "\n[offline]\nemergency_regime = true\n";

// ─── drivers ─────────────────────────────────────────────────────────────────

/// `hours` go by: every time the offline limits read moves back by them.
async fn hours_pass(pool: &SqlitePool, hours: i64) {
    let back = format!("-{hours} hours");
    for (table, column) in [
        ("fiscal_documents", "business_ts"),
        ("offline_sessions", "opened_at"),
        ("offline_sessions", "closed_at"),
        ("offline_sessions", "aborted_at"),
    ] {
        sqlx::query(&format!(
            "UPDATE {table} SET {column} = strftime('%Y-%m-%dT%H:%M:%S+00:00', {column}, ?) \
             WHERE {column} IS NOT NULL"
        ))
        .bind(&back)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn carry(pool: &SqlitePool, mode: CashCarryMode) {
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, mode, None)
        .await
        .expect("the cash mode");
}

/// One tick of the automatic Z, as the service's loop runs it.
async fn auto_z(g: &Gateway) -> AutoZOutcome {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    g.app
        .auto_z_close_over_limit_for_fn(FN, &SystemClock, &view)
        .await
        .expect("an automatic Z tick")
}

/// One online-convergence tick, as the service's loop runs it.
async fn tick_online(g: &Gateway) {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    g.app
        .converge_online_for_fn(FN, &view)
        .await
        .expect("a convergence tick");
}

/// The link is back: the supervisor's return-online probe moves the register and drains it in the
/// same pass.
async fn the_link_returns(g: &Gateway) {
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE", "delivered in one pass");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert_clean(pool).await;
}

/// Issue offline, the oracle clean after it.
async fn issue_clean(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    issue(g, cashier, command, idem, payload).await;
    assert_clean(g.app.db()).await;
}

/// The answer of a refused request: its status and code.
async fn refused(g: &Gateway, cashier: &str, command: &str, idem: &str) -> (u16, String) {
    let payload = if command == SELL { CASH_SALE } else { NO_GOODS };
    let answer = drive(g, cashier, command, idem, payload).await;
    assert_clean(g.app.db()).await;
    (answer.status, answer.code)
}

// ─── probes ──────────────────────────────────────────────────────────────────

/// The register's detached shifts, oldest first, by the repository's one definition.
async fn detached(pool: &SqlitePool) -> Vec<ShiftId> {
    prro::db::repositories::shifts::detached_for_fn(pool, FN)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.shift_id)
        .collect()
}

/// `cash_balance_kop`: the opening of a shift until it is closed, its closing drawer after.
async fn cash(pool: &SqlitePool, id: ShiftId) -> i64 {
    sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
        .bind(id.as_bytes().to_vec())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The numbers of the register's Z reports, in the order they were made.
async fn z_numbers(pool: &SqlitePool) -> Vec<Option<i64>> {
    sqlx::query_scalar(
        "SELECT z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The numbers the register's documents carry at the tax service, by local number.
async fn numbers_in_order(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'ACK' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Every document of the register is accepted, and the tax service took them in the order of
/// their local numbers, each once.
async fn assert_all_delivered_in_order(g: &Gateway) {
    let pool = g.app.db();
    let waiting: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND state <> 'ACK'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(waiting, 0, "every document accepted");
    assert_eq!(numbers_in_order(pool).await, g.tax.accepted(), "in order");
    g.tax.assert_nothing_registered_twice();
}

/// Hours of the register's open offline session.
async fn session_hours(pool: &SqlitePool) -> i64 {
    let budgets = compute_budgets_for_fn(pool, &SystemClock, FN)
        .await
        .unwrap();
    budgets.session_seconds.expect("an open session") / 3600
}

// ─── 1. three days, the emergency regime ─────────────────────────────────────

/// Day 1: cashier A opens a shift online and sells; the link is lost; two more sales. 24 hours:
/// the automatic Z closes the shift OFFLINE. Day 2: cashier B opens the next shift beside it, sells
/// twice and closes with an offline Z. Day 3: cashier A opens a third shift beside both and sells;
/// the session is over 36 hours old and nothing is refused. The link returns: one pass of the
/// supervisor delivers the whole session in order, and its finalize closes BOTH detached shifts and
/// opens the third. Then the third closes online. The Z numbers are 1, 2, 3; the stub refuses a
/// document out of the chain; the oracle is clean after every step. The drawers: under `CARRY` each
/// shift opens with the drawer of the one before it, under `RESET` with nothing.
async fn three_days(mode: CashCarryMode) {
    let g = gateway_with(Seam::Open, EMERGENCY).await;
    let pool = g.app.db();
    carry(pool, mode).await;
    let carried = |kop: i64| match mode {
        CashCarryMode::Carry => kop,
        CashCarryMode::Reset => 0,
    };
    g.tax.check_the_chain();

    // Day 1.
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue_online(&g, CASHIER_A, SELL, "sell-1-online", CASH_SALE).await;
    assert_clean(pool).await;
    go_offline(&g, 40).await;
    for idem in ["sell-1-a", "sell-1-b"] {
        issue_clean(&g, CASHIER_A, SELL, idem, CASH_SALE).await;
    }
    hours_pass(pool, 25).await;
    assert_eq!(auto_z(&g).await, AutoZOutcome::Issued);
    assert_clean(pool).await;
    assert_eq!(projection(pool).await, (CLPD.to_string(), Some(first)));
    assert_eq!(detached(pool).await, vec![], "still the current shift");

    // Day 2.
    issue_clean(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
    assert_eq!(detached(pool).await, vec![first]);
    assert_eq!(cash(pool, second).await, carried(3 * KOP));
    for idem in ["sell-2-a", "sell-2-b"] {
        issue_clean(&g, CASHIER_B, SELL, idem, CASH_SALE).await;
    }
    hours_pass(pool, 12).await;
    issue_clean(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;

    // Day 3.
    hours_pass(pool, 12).await;
    assert!(session_hours(pool).await > 36, "past the ordinary limit");
    issue_clean(&g, CASHIER_A, OPEN, "open-3", NO_GOODS).await;
    let third = current(pool).await;
    assert_eq!(detached(pool).await, vec![first, second]);
    assert_eq!(cash(pool, third).await, carried(5 * KOP));
    issue_clean(&g, CASHIER_A, SELL, "sell-3-a", CASH_SALE).await;
    assert_eq!(row_state(pool, first).await, CLPD);
    assert_eq!(row_state(pool, second).await, CLPD);
    assert_eq!(session_states(pool).await, vec!["OPEN"], "one session");

    // The link returns.
    the_link_returns(&g).await;
    let completed = audit_rows(pool, "OFFLINE_DRAIN_COMPLETED").await;
    assert_eq!(completed.len(), 1, "{completed:?}");
    assert_eq!(
        completed[0].1["detached_shifts_closed"],
        serde_json::json!([hex(first), hex(second)]),
        "both, oldest first, in the finalizing transaction"
    );
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(row_state(pool, second).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(third)));
    assert_eq!(cash(pool, first).await, 3 * KOP, "its closing drawer");
    assert_eq!(cash(pool, second).await, carried(3 * KOP) + 2 * KOP);
    assert_eq!(cash(pool, third).await, carried(5 * KOP), "as it opened");
    assert_eq!(z_numbers(pool).await, vec![Some(1), Some(2)]);
    assert_all_delivered_in_order(&g).await;

    // The third shift is an ordinary one now.
    issue_online(&g, CASHIER_A, SELL, "sell-3-online", CASH_SALE).await;
    issue_online(&g, CASHIER_A, Z, "z-3", NO_GOODS).await;
    assert_eq!(row_state(pool, third).await, "CLOSED");
    assert_eq!(cash(pool, third).await, carried(5 * KOP) + 2 * KOP);
    assert_eq!(z_numbers(pool).await, vec![Some(1), Some(2), Some(3)]);
    assert_all_delivered_in_order(&g).await;
    assert_clean(pool).await;
    issue_online(&g, CASHIER_B, OPEN, "open-4", NO_GOODS).await;
    assert_eq!(
        cash(pool, current(pool).await).await,
        carried(7 * KOP),
        "the drawer went through all three"
    );
    assert_clean(pool).await;
}

#[tokio::test]
async fn three_days_offline_a_shift_a_day_all_delivered_when_the_link_returns() {
    three_days(CashCarryMode::Carry).await;
}

#[tokio::test]
async fn three_days_offline_each_shift_from_an_empty_drawer() {
    three_days(CashCarryMode::Reset).await;
}

/// The emergency regime lifts the hours, not the codes: the next shift opens only when the pool
/// covers its open, its Z and a next session's BEGIN. Two codes left — refused by name, nothing
/// issued; one more code — open.
#[tokio::test]
async fn the_emergency_regime_does_not_lift_the_codes_a_new_shift_needs() {
    let g = gateway_with(Seam::Open, EMERGENCY).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    go_offline(&g, 5).await; // the BEGIN, a sale, the Z; two are left
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    issue_clean(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    hours_pass(pool, 40).await;
    let was = ledger(pool).await;
    assert_eq!(
        refused(&g, CASHIER_B, OPEN, "open-2").await,
        (503, "OFFLINE_CODES_TOO_FEW_FOR_SHIFT".to_string())
    );
    assert_eq!(ledger(pool).await, was, "nothing issued");
    prro::admin::seed_dps_offline_codes(pool, FN, &["ONE-MORE".to_string()])
        .await
        .expect("a code");
    issue_clean(&g, CASHIER_B, OPEN, "open-2-again", NO_GOODS).await;
}

// ─── 2. the ordinary limits ──────────────────────────────────────────────────

/// The same outage WITHOUT the emergency regime: once the session is over 36 hours old every
/// document but the close is refused `OFFLINE_SESSION_LIMIT_EXCEEDED` — on day 3 the next shift is
/// not opened, by its cashier or another (operator's decision 2026-12-27; before it the open passed,
/// which the test's name still says: the test inventory counts tests by name). The link returns:
/// everything is delivered, and the next shift opens and sells online.
#[tokio::test]
async fn past_36_hours_a_shift_still_opens_and_cannot_sell() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    let limit = (503, "OFFLINE_SESSION_LIMIT_EXCEEDED".to_string());
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    go_offline(&g, 40).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    hours_pass(pool, 25).await;
    assert_eq!(auto_z(&g).await, AutoZOutcome::Issued);
    issue_clean(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    issue_clean(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;

    hours_pass(pool, 12).await;
    assert_eq!(session_hours(pool).await, 37);
    assert_eq!(refused(&g, CASHIER_B, SELL, "sell-2-late").await, limit);
    issue_clean(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;

    hours_pass(pool, 12).await;
    let was = ledger(pool).await;
    for (cashier, idem) in [(CASHIER_A, "open-3-a"), (CASHIER_B, "open-3-b")] {
        assert_eq!(refused(&g, cashier, OPEN, idem).await, limit);
    }
    assert_eq!(ledger(pool).await, was, "nothing issued");
    assert_eq!(projection(pool).await.0, CLPD, "the second shift, closed");

    the_link_returns(&g).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    issue_online(&g, CASHIER_A, OPEN, "open-3-online", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sell-3-online", CASH_SALE).await;
    issue_online(&g, CASHIER_A, Z, "z-3", NO_GOODS).await;
    assert_eq!(z_numbers(pool).await, vec![Some(1), Some(2), Some(3)]);
    assert_all_delivered_in_order(&g).await;
    assert_clean(pool).await;
}

/// An outage of 30 hours inside the law (no emergency regime): the link is lost 6 hours into cashier
/// A's shift; at its 24 hours the automatic Z closes it offline (18 hours of the session); cashier
/// B opens the next one beside it and sells until the session is 36 hours old — the sale at 35 is
/// issued, the one at 36 refused; the link returns, one pass delivers everything, the first shift is
/// closed, the second open; it closes online the same day.
#[tokio::test]
async fn an_outage_of_30_hours_the_second_shift_sells_until_the_sessions_36() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    hours_pass(pool, 6).await;
    go_offline(&g, 40).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    hours_pass(pool, 17).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1-at-23", CASH_SALE).await;
    hours_pass(pool, 1).await;
    assert_eq!(
        refused(&g, CASHIER_A, SELL, "sell-1-at-24").await,
        (503, "SHIFT_DURATION_LIMIT_EXCEEDED".to_string())
    );
    assert_eq!(auto_z(&g).await, AutoZOutcome::Issued);
    assert_clean(pool).await;

    issue_clean(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    issue_clean(&g, CASHIER_B, SELL, "sell-2-at-18", CASH_SALE).await;
    hours_pass(pool, 12).await;
    assert_eq!(session_hours(pool).await, 30);
    issue_clean(&g, CASHIER_B, SELL, "sell-2-at-30", CASH_SALE).await;
    hours_pass(pool, 5).await;
    issue_clean(&g, CASHIER_B, SELL, "sell-2-at-35", CASH_SALE).await;
    hours_pass(pool, 1).await;
    assert_eq!(
        refused(&g, CASHIER_B, SELL, "sell-2-at-36").await,
        (503, "OFFLINE_SESSION_LIMIT_EXCEEDED".to_string())
    );

    the_link_returns(&g).await;
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    issue_online(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
    assert_eq!(row_state(pool, second).await, "CLOSED");
    assert_eq!(z_numbers(pool).await, vec![Some(1), Some(2)]);
    assert_all_delivered_in_order(&g).await;
    assert_clean(pool).await;
}

// ─── 3. the link lost while the closing Z is being delivered ─────────────────

/// How the drain is spoiled at the closing Z (the BEGIN, the open, the sale go before it), and where
/// the Z rests after it.
type OnItsWay = (&'static str, fn(&TaxService));

/// The Z's send was lost on its way: it rests `SENDING`, held (`TransientRetry`).
const SEND_LOST: OnItsWay = ("SENDING", |tax| tax.drop_send_in(3));
/// The Z was taken, and the link went before `lastChk` confirmed it: it rests `SENT`, no hold.
const UNCONFIRMED: OnItsWay = ("SENT", |tax| tax.last_chk_down_after(Some(3)));

/// One shift closed offline (open, sale, Z), the link back, `way` spoils the drain at its Z, the
/// drain's tick, then the link gone for good and the supervisor's own interruption: the register
/// sells offline again — with the Z on its way.
async fn interrupted_over_the_z(way: OnItsWay) -> (Gateway, ShiftId) {
    let (rests, how) = way;
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    carry(pool, CashCarryMode::Carry).await;
    go_offline(&g, 20).await;
    issue_clean(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    issue_clean(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    link_back(&g).await;
    how(&g.tax);
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    assert_eq!(doc_state(pool, "z-1").await, rests);
    g.tax.last_chk_down(true);
    HeldProbeLoopForTesting::default()
        .tick(&g.app, &g.registry, &[FN.to_string()])
        .await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "interrupted");
    assert_eq!(session_states(pool).await, vec!["OPEN"]);
    assert_eq!(doc_state(pool, "z-1").await, rests, "it still rests there");
    assert_eq!(projection(pool).await, (CLPD.to_string(), Some(first)));
    assert_eq!(
        audit_rows(pool, "HELD_NEEDS_A_PERSON").await.len(),
        0,
        "not a hold for a person: the tax service has not answered for the Z"
    );
    assert_clean(pool).await;
    (g, first)
}

/// The next shift opened beside the Z on its way, and a sale in it: it opens with the drawer of the
/// shift before it, which is detached and waits for its Z.
async fn the_next_shift_beside(g: &Gateway, first: ShiftId) -> ShiftId {
    let pool = g.app.db();
    issue_clean(g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    assert_ne!(second, first);
    issue_clean(g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
    assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
    assert_eq!(detached(pool).await, vec![first]);
    assert_eq!(row_state(pool, first).await, CLPD);
    assert_eq!(cash(pool, second).await, KOP, "the first shift's drawer");
    second
}

/// The link is back for good: the supervisor's loops, three rounds, the oracle clean after each —
/// everything delivered once and in order, the first shift closed, the second working online; and
/// it closes.
async fn both_shifts_come_through(g: &Gateway, first: ShiftId, second: ShiftId) {
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    g.tax.last_chk_down_after(None);
    let_the_window_pass(pool).await;
    for _ in 0..3 {
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        g.app
            .advance_drain_backoff_for_testing(FN, std::time::Duration::from_secs(3600))
            .await;
        probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        assert_clean(pool).await;
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    assert_eq!(detached(pool).await, vec![]);
    g.tax.assert_nothing_registered_twice();
    assert_all_delivered_in_order(g).await;
    issue_online(g, CASHIER_B, Z, "z-2-online", NO_GOODS).await;
    assert_eq!(row_state(pool, second).await, "CLOSED");
    assert_eq!(z_numbers(pool).await, vec![Some(1), Some(2)]);
    assert_clean(pool).await;
}

/// The Z's send lost: the next shift opens beside the held Z and sells; the link back, the Z is
/// sent again and accepted, and both shifts end as after any outage.
#[tokio::test]
async fn the_next_shift_opens_beside_a_closing_z_held_after_a_lost_send() {
    let (g, first) = interrupted_over_the_z(SEND_LOST).await;
    let second = the_next_shift_beside(&g, first).await;
    both_shifts_come_through(&g, first, second).await;
}

/// The same with the Z taken and not confirmed yet.
#[tokio::test]
async fn the_next_shift_opens_beside_a_closing_z_waiting_for_its_confirmation() {
    let (g, first) = interrupted_over_the_z(UNCONFIRMED).await;
    let second = the_next_shift_beside(&g, first).await;
    both_shifts_come_through(&g, first, second).await;
}

/// The hold of the closing Z is a person's: the tax service has already answered about it with
/// such a verdict (each of the two rows it leaves). No open beside it, though the register is
/// `OFFLINE`. The state is made by hand — the oracle says it cannot rest: the answer that leaves
/// such a row restores the stop first (`drain_interrupt::restore_stop`), and there the open is
/// refused `NODE_STOP_MODE` ([`neither_not_accepted_ruling_over_the_z_beside_the_next_shift`]).
#[tokio::test]
async fn pinned_the_next_shift_is_refused_while_the_closing_z_is_a_resting_hold() {
    for (event, verdict) in [
        ("HELD_NEEDS_A_PERSON", None),
        ("HELD_RESEND_RESULT", Some("Refused")),
    ] {
        let (g, _) = interrupted_over_the_z(SEND_LOST).await;
        let pool = g.app.db();
        let held = pending_reservation_hex(pool).await;
        let payload = serde_json::json!({ "reservation_id": held, "verdict": verdict });
        prro::db::repositories::audit_log::append(
            pool,
            "delivery_reservation",
            &held,
            event,
            prro::db::models::enums::Severity::Warning,
            None,
            Some(&payload.to_string()),
        )
        .await
        .unwrap();
        let was = ledger(pool).await;
        let answer = drive(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (422, "SHIFT_CLOSING_IN_FLIGHT"),
            "{event}"
        );
        assert_eq!(ledger(pool).await, was, "nothing issued");
    }
}

/// The drain still at it — the Z taken, its confirmation asked and not come, nobody has
/// interrupted: the register is `GOING_ONLINE`, every document waits, the open too.
#[tokio::test]
async fn pinned_the_next_shift_is_refused_while_the_closing_z_waits_for_its_confirmation() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    go_offline(&g, 20).await;
    issue_clean(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    issue_clean(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    link_back(&g).await;
    (UNCONFIRMED.1)(&g.tax);
    let ran = drain_tick(&g).await.expect("the drain tick");
    assert!(!ran.finalized());
    assert_eq!(doc_state(pool, "z-1").await, "SENT");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    let was = ledger(pool).await;
    assert_eq!(
        refused(&g, CASHIER_B, OPEN, "open-2").await,
        (503, "NODE_GOING_ONLINE".to_string())
    );
    assert_eq!(ledger(pool).await, was, "nothing issued");
}

/// "Not accepted" over the held Z with the next shift beside it: both rulings are refused (the
/// rollback is not built across a shift boundary; the Z ruled out would open its shift again beside
/// the next one), each by its own name, and change nothing — before the resend and after
/// the tax service refused it, the register then stopped, both shifts where they were and neither
/// in manual reconciliation. The way out is the delivery: «Передати ще раз», the cause removed.
#[tokio::test]
async fn neither_not_accepted_ruling_over_the_z_beside_the_next_shift() {
    let (g, first) = interrupted_over_the_z(SEND_LOST).await;
    let pool = g.app.db();
    let second = the_next_shift_beside(&g, first).await;
    let both_stand = || async {
        assert_eq!(row_state(pool, first).await, CLPD);
        assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
        assert_eq!(doc_state(pool, "z-1").await, "SENDING");
        assert_eq!(doc_state(pool, "sell-2").await, "OFFLINE_LOCAL_ACK");
        assert_clean(pool).await;
    };
    let neither_ruling = || async {
        let cancel = ruling(&g, "not-accepted-offline", None).await;
        assert!(
            matches!(
                cancel,
                Err(AdminError::ResolutionRefusedAcrossShifts { .. })
            ),
            "{cancel:?}"
        );
        both_stand().await;
        let deliver = ruling(&g, "not-accepted-offline-deliver-rest", None).await;
        assert!(
            matches!(
                deliver,
                Err(AdminError::DeliverRestRefused {
                    refusal: DeliverRestRefused::DetachedShiftClose,
                    ..
                })
            ),
            "{deliver:?}"
        );
        both_stand().await;
    };
    g.tax.last_chk_down(false);
    neither_ruling().await;

    // The resend is refused: a person's hold now.
    let_the_window_pass(pool).await;
    g.tax.reject_send_in(0);
    HeldProbeLoopForTesting::default()
        .tick(&g.app, &g.registry, &[FN.to_string()])
        .await;
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    both_stand().await;
    let stopped = (503, "NODE_STOP_MODE".to_string());
    assert_eq!(refused(&g, CASHIER_B, SELL, "sell-3").await, stopped);
    let_the_window_pass(pool).await;
    neither_ruling().await;

    act(
        &g,
        ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await
    .expect("sent again and accepted");
    both_shifts_come_through(&g, first, second).await;
}

/// The tax service names a check nobody here knows, the closing Z on its way and the next shift
/// beside it. A held Z: the register stops for a person; an unconfirmed one: it waits, asking. In
/// both the two shifts stay where they were, neither in manual reconciliation. The tax service
/// names the right check again (and, for the held Z, a person sends it again): both come through.
#[tokio::test]
async fn a_foreign_check_over_the_z_beside_the_next_shift() {
    for (way, mode) in [(SEND_LOST, "STOP_MODE"), (UNCONFIRMED, "GOING_ONLINE")] {
        let (g, first) = interrupted_over_the_z(way).await;
        let pool = g.app.db();
        let second = the_next_shift_beside(&g, first).await;
        g.tax.last_chk_down(false);
        g.tax.last_chk_down_after(None);
        g.tax.show_a_foreign_check();
        let_the_window_pass(pool).await;
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        g.app
            .advance_drain_backoff_for_testing(FN, std::time::Duration::from_secs(3600))
            .await;
        probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        assert_eq!(node_mode(pool).await, mode);
        assert_eq!(doc_state(pool, "z-1").await, way.0);
        assert_eq!(row_state(pool, first).await, CLPD);
        assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
        assert_clean(pool).await;

        let latest = g.tax.accepted().pop().expect("a document it took");
        g.tax.show_as_latest(&latest);
        if way.0 == "SENDING" {
            let_the_window_pass(pool).await;
            act(
                &g,
                ActionRequest::RetryDelivery {
                    fiscal_number: FN.into(),
                },
            )
            .await
            .expect("sent again and accepted");
        }
        both_shifts_come_through(&g, first, second).await;
    }
}

// ─── 4. two stopped shifts ───────────────────────────────────────────────────

/// The service's own action runner.
async fn act(g: &Gateway, request: ActionRequest) -> Result<ActionOutcome, AdminError> {
    let action = request.parse().expect("well formed");
    let done = runner(g).execute(&action, None).await;
    eprintln!("TRACE action {action:?} -> {done:?}");
    done
}

async fn ruling(
    g: &Gateway,
    resolution: &str,
    number: Option<&str>,
) -> Result<ActionOutcome, AdminError> {
    let reservation_id = pending_reservation_hex(g.app.db()).await;
    act(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id,
            resolution: resolution.into(),
            accepted_fiscal_number: number.map(str::to_string),
            mac_seed: None,
        },
    )
    .await
}

/// Two shifts offline, the drain's send `reject_at` definitely refused (2 — the detached shift's
/// sale, 5 — the current one's): the register stops with BOTH shifts in manual reconciliation. Every
/// way out that keeps the receipt but one is refused, each by its own code, and changes no document,
/// shift, reservation, session or code: resuming before a ruling; "not accepted — cancel the rest"
/// (operator's decision 3); the release by a senior cashier's Z; an `Accepted` the tax service does
/// not confirm. The one way: the cause removed, «Передати ще раз» sends the same bytes, they are
/// accepted, and BOTH shifts go back to what they were; the drain delivers the rest and closes the
/// first. (Giving the receipt up and delivering the rest: `ruling_across_shifts.rs`.)
async fn two_stopped_shifts(reject_at: usize) {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    carry(pool, CashCarryMode::Carry).await;
    cashier_roles::replace_for_register(
        pool,
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: CASHIER_A.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-21T00:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
    go_offline(&g, 20).await;
    issue_clean(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    issue_clean(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    issue_clean(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    issue_clean(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(reject_at);
    stop(&g).await;
    assert_eq!(row_state(pool, first).await, RMR);
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(second)));
    assert_clean(pool).await;
    let was = ledger(pool).await;

    // What the cash program is told: come again with the same key, nothing was issued.
    let stopped = (503, "NODE_STOP_MODE".to_string());
    for cashier in [CASHIER_A, CASHIER_B] {
        for (command, idem) in [(SELL, "sell-stopped"), (OPEN, "open-stopped")] {
            let idem = format!("{idem}-{cashier}");
            assert_eq!(
                refused(&g, cashier, command, &idem).await,
                stopped,
                "{command} by {cashier}"
            );
        }
    }

    let resumed = act(
        &g,
        ActionRequest::ResumeDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await;
    match resumed {
        Err(AdminError::DeliveryResumeRefused { refusal, .. }) => {
            assert_eq!(refusal.code(), "DELIVERY_RESUME_NODE_MODE")
        }
        other => panic!("not refused: {other:?}"),
    }
    let ruled = ruling(&g, "not-accepted-offline", None).await;
    assert!(
        matches!(ruled, Err(AdminError::ResolutionRefusedAcrossShifts { .. })),
        "{ruled:?}"
    );
    assert_eq!(
        refused(&g, CASHIER_A, Z, "senior-z").await,
        (422, "SHIFT_RELEASE_NODE_MODE".to_string())
    );
    let refused_id = g.tax.refused_id();
    let ruled = ruling(&g, "accepted", Some(&refused_id)).await;
    assert!(
        matches!(ruled, Err(AdminError::AcceptedNotConfirmed { .. })),
        "{ruled:?}"
    );
    assert_eq!(ledger(pool).await, was, "nothing changed");
    assert_clean(pool).await;

    let_the_window_pass(pool).await;
    act(
        &g,
        ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await
    .expect("sent again and accepted");
    assert_eq!(row_state(pool, first).await, CLPD, "back to what it was");
    assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
    assert_eq!(detached(pool).await, vec![first]);
    assert_eq!(audit_rows(pool, RESUMED).await.len(), 1);
    assert_clean(pool).await;

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the drain finishes");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    assert_eq!(cash(pool, second).await, KOP, "opened with shift 1's cash");
    assert_all_delivered_in_order(&g).await;
    assert_clean(pool).await;
    // Nothing is left to resume.
    let again = delivery_resume::resume_delivery(pool, FN, None, &SystemClock).await;
    match again {
        Err(delivery_resume::ResumeError::Refused(refusal)) => {
            assert_eq!(refusal.code(), "DELIVERY_RESUME_NOTHING_TO_RESUME")
        }
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn two_stopped_shifts_leave_only_by_the_resend_of_the_detached_shifts_sale() {
    two_stopped_shifts(2).await;
}

#[tokio::test]
async fn two_stopped_shifts_leave_only_by_the_resend_of_the_current_shifts_sale() {
    two_stopped_shifts(5).await;
}

// ─── 5. the drawer a detaching open hands on ─────────────────────────────────

/// `CARRY`. An online shift of cashier A with a confirmed sale and the sale `waits` — numbered by
/// the tax service, the link lost before its confirmation; a sale offline; at 25 hours an offline Z
/// goes over `waits`; cashier B opens the next shift beside it: it opens with the cash of all three
/// sales. Returns (shift 1, shift 2).
async fn detached_over_an_unconfirmed_sale() -> (Gateway, ShiftId, ShiftId) {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    carry(pool, CashCarryMode::Carry).await;
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue_online(&g, CASHIER_A, SELL, "sure", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let answer = drive(&g, CASHIER_A, SELL, "waits", CASH_SALE).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (202, "IN_PROGRESS"),
        "fixture: {answer:?}"
    );
    go_offline(&g, 20).await;
    issue_clean(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    hours_pass(pool, 25).await;
    issue_clean(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    assert_eq!(
        audit_rows(pool, "Z_OVER_UNCONFIRMED_DOCUMENT").await.len(),
        1,
        "fixture: the Z went over the sale"
    );
    issue_clean(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    assert_eq!(cash(pool, second).await, 3 * KOP);
    issue_clean(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
    (g, first, second)
}

/// The service starts again while the register is offline and the tax service answers just that
/// once: the start's probe of `waits` is told of a check that is not ours — manual reconciliation.
async fn started_again_and_the_sale_escalated(g: Gateway) -> Gateway {
    g.tax.last_chk_down(false);
    g.tax
        .answer_last_chk_in(0, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "waits").await, RMR, "escalated");
    assert_eq!(node_mode(pool).await, "OFFLINE", "still offline");
    g
}

/// The sale is escalated AFTER the detaching open and BEFORE the session is closed. The next
/// shift's opening was fixed at the open and is never rewritten: it holds the sale's cash; the first
/// shift's drawer, stored later, by the drain, does not. That is not a drift, before the drain or
/// after it; the drawer stays through the next shift; the sale confirmed by the recheck, the journal
/// and the drawer agree.
#[tokio::test]
async fn a_sale_escalated_after_the_detaching_open_is_not_a_drift() {
    let (g, first, second) = detached_over_an_unconfirmed_sale().await;
    let g = started_again_and_the_sale_escalated(g).await;
    let pool = g.app.db();
    assert_eq!(cash(pool, second).await, 3 * KOP, "never rewritten");
    assert_clean(pool).await;

    the_link_returns(&g).await;
    assert_eq!(cash(pool, first).await, 2 * KOP, "stored by the drain");
    assert_eq!(cash(pool, second).await, 3 * KOP);
    assert_clean(pool).await;

    issue_online(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
    issue_online(&g, CASHIER_A, OPEN, "open-3", NO_GOODS).await;
    assert_eq!(cash(pool, current(pool).await).await, 4 * KOP);
    assert_clean(pool).await;
}

/// The next shift is closed offline too, and a third one opened beside both, before the sale is
/// escalated. The middle shift's opening holds the sale's cash, the first shift's journal no longer
/// does: the oracle's check of the drawer handed on (O4) finds the difference explained.
#[tokio::test]
async fn a_sale_escalated_under_two_detached_shifts_is_not_a_drift() {
    let (g, first, second) = detached_over_an_unconfirmed_sale().await;
    issue_clean(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
    issue_clean(&g, CASHIER_A, OPEN, "open-3", NO_GOODS).await;
    let g = started_again_and_the_sale_escalated(g).await;
    let pool = g.app.db();
    assert_eq!(detached(pool).await, vec![first, second]);
    assert_eq!(cash(pool, second).await, 3 * KOP, "never rewritten");
    assert_eq!(cash(pool, current(pool).await).await, 4 * KOP);
    assert_clean(pool).await;

    the_link_returns(&g).await;
    assert_eq!(cash(pool, first).await, 2 * KOP, "stored by the drain");
}

/// The sale is escalated after the session is closed: the drawer was stored with it both times.
#[tokio::test]
async fn a_sale_escalated_after_the_drain_is_not_a_drift_either() {
    let (g, first, second) = detached_over_an_unconfirmed_sale().await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    the_link_returns(&g).await;
    assert_eq!(cash(pool, first).await, 3 * KOP);
    assert_eq!(doc_state(pool, "waits").await, "SENT", "fixture");
    let latest = g.tax.last_id.lock().unwrap().clone().unwrap();
    g.tax.show_a_foreign_check();
    tick_online(&g).await;
    g.tax.show_as_latest(&latest);
    assert_eq!(doc_state(pool, "waits").await, RMR, "escalated");
    assert_eq!(cash(pool, second).await, 3 * KOP);
    assert_clean(pool).await;
}
