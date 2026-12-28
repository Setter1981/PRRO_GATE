//! The next shift opened during an outage beside the one closed offline, through the PRODUCTION
//! write path (`production_write_path`, what the service itself is built with): there is no switch
//! to turn (slice 6 of the design "a new shift during a long outage"; its test-only seam and that
//! seam's source pin, `shift_open_beside_closing_seam_pin.rs`, are gone).
//!
//! Every condition of the open, and what becomes of the shifts at every kind of return, is in
//! `shift_open_beside_closing.rs`, `shift_detached_drain.rs` and `shift_detached_three_days.rs`.
//! Made-up register and names; nothing leaves the machine.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use drain_stop_common::*;
use prro::db::invariant_scan::assert_clean;
use prro::db::models::ids::ShiftId;
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";

/// Every document of the register in order: its type and state.
async fn documents(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn codes_consumed(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(sell_count, cash taken)` of the Z of request `idem`.
async fn z_totals(pool: &SqlitePool, idem: &str) -> (i64, i64) {
    sqlx::query_as(
        "SELECT json_extract(d.payload_json, '$.sell_count'), \
                json_extract(d.payload_json, '$.payments[0].sum_in_kop') \
         FROM fiscal_documents d JOIN ingress_inbox i ON i.request_id = d.request_id \
         WHERE i.idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Two full days without the link: a shift opened offline, its sales, its offline Z; the next shift
/// opened beside it, its sale, its Z. (The first day is Drill B, once of
/// `pilot_offline_shift_lifecycle_e2e.rs`, where the second open was refused.) The link returns:
/// everything is delivered in order — the BEGIN first, the END last — and both shifts are closed.
#[tokio::test]
async fn two_full_offline_days_the_second_shift_opens_and_both_drain() {
    let mut g = gateway(Seam::Open).await;
    g.wp = production_write_path(g.app.clone(), g.registry.clone());
    let pool = g.app.db();
    go_offline(&g, 12).await;

    issue(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    assert_eq!(projection(pool).await.0, "OPENED_LOCAL_PENDING_DRAIN");
    issue(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, SELL, "sell-2", CASH_SALE).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSING_LOCAL_PENDING_DRAIN");
    assert_eq!(z_totals(pool, "z-1").await, (2, 3000));
    assert_eq!(codes_consumed(pool).await, 5, "BEGIN, open, two sales, Z");
    assert_clean(pool).await;

    issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    assert_ne!(first, second);
    assert_eq!(
        row_state(pool, first).await,
        "CLOSING_LOCAL_PENDING_DRAIN",
        "the first shift is left as it was"
    );
    assert_eq!(projection(pool).await.0, "OPENED_LOCAL_PENDING_DRAIN");
    issue(&g, CASHIER_B, SELL, "sell-3", CASH_SALE).await;
    issue(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
    assert_eq!(z_totals(pool, "z-2").await, (1, 1500));
    assert_eq!(codes_consumed(pool).await, 8);
    assert_clean(pool).await;

    link_back(&g).await;
    assert_eq!(tick(&g).await, (8, 8, true), "one drain delivers it all");
    let delivered = [
        "OFFLINE_SESSION_BEGIN",
        OPEN,
        SELL,
        SELL,
        Z,
        OPEN,
        SELL,
        Z,
        "OFFLINE_SESSION_END",
    ]
    .map(|t| (t.to_string(), "ACK".to_string()));
    assert_eq!(documents(pool).await, delivered);
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(row_state(pool, second).await, "CLOSED");
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

// ─── the outage began with a lost answer (portion 5) ─────────────────────────

/// What became of the document whose answer never came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Taken,
    NotTaken,
}

const FATES: [Fate; 2] = [Fate::Taken, Fate::NotTaken];

/// One request by `cashier`: the HTTP status and the code (an issued document: its state).
async fn ask(g: &Gateway, cashier: &str, command: &str, idem: &str) -> (u16, String) {
    let payload = if command == SELL { CASH_SALE } else { NO_GOODS };
    let answer = drive(g, cashier, command, idem, payload).await;
    assert_clean(g.app.db()).await;
    (answer.status, answer.code)
}

fn answer(status: u16, code: &str) -> (u16, String) {
    (status, code.to_string())
}

/// A shift opened online by A with one sale; `command`'s answer is lost and the link gone with it:
/// the document rests `SENDING`, the register is stopped.
async fn cut_off_over(command: &str, fate: Fate) -> Gateway {
    let g = gateway(Seam::Open).await;
    g.tax.check_the_chain();
    g.tax.refuse_copies();
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    let codes: Vec<String> = (0..15).map(|i| format!("NSO-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
    match fate {
        Fate::Taken => g.tax.lose_answer_in(0),
        Fate::NotTaken => g.tax.drop_send_in(0),
    }
    assert_eq!(ask(&g, CASHIER_A, command, "disputed").await.0, 202);
    g.tax.last_chk_down(true);
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    g
}

/// One pass of the supervisor's held-probe loop, from a fresh loop state.
async fn held_pass(g: &Gateway) {
    let mut held_loop = HeldProbeLoopForTesting::default();
    held_loop.tick(&g.app, &g.registry, &[FN.to_string()]).await;
    assert_clean(g.app.db()).await;
}

/// The supervisor's drain, its back-off passed.
async fn supervisor_drain(g: &Gateway) {
    g.app
        .advance_drain_backoff_for_testing(FN, Duration::from_secs(3600))
        .await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    assert_clean(g.app.db()).await;
}

/// The link is back (asking and sending): the minutes go by until the register is `ONLINE` and
/// everything is confirmed.
async fn the_link_is_back_for_good(g: &Gateway) {
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    for _ in 0..4 {
        held_pass(g).await;
        g.app
            .advance_drain_backoff_for_testing(FN, Duration::from_secs(3600))
            .await;
        probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        supervisor_drain(g).await;
        convergence_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        assert_clean(pool).await;
    }
    assert_eq!(
        node_mode(pool).await,
        "ONLINE",
        "{:?} {:?}",
        audit_rows(pool, "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED").await,
        audit_rows(pool, "HELD_RESEND_BYTES_DIFFER").await
    );
}

/// Every document of the register is accepted, taken by the tax service in the order of the local
/// numbers, each once.
async fn everything_delivered_in_order(g: &Gateway) {
    let pool = g.app.db();
    for (doc_type, state) in documents(pool).await {
        assert_eq!(state, "ACK", "{doc_type}");
    }
    let numbers: Vec<String> = sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(numbers, g.tax.accepted(), "in order");
    g.tax.assert_nothing_registered_twice();
}

/// The hours go by: the documents the tax service has answered with a number and the offline session
/// move `hours` back. Not the others: a document's time is in its signed XML and in its envelope,
/// and the re-chain (`INPUTS_DIFFER`) and the resend (`HELD_RESEND_BYTES_DIFFER`) send nothing when
/// the row says another time.
async fn hours_pass(pool: &SqlitePool, hours: i64) {
    let back = format!("-{hours} hours");
    for (table, column, which) in [
        (
            "fiscal_documents",
            "business_ts",
            "server_fiscal_no IS NOT NULL",
        ),
        ("offline_sessions", "opened_at", "state = 'OPEN'"),
    ] {
        sqlx::query(&format!(
            "UPDATE {table} SET {column} = strftime('%Y-%m-%dT%H:%M:%S+00:00', {column}, ?) \
             WHERE {which}"
        ))
        .bind(&back)
        .execute(pool)
        .await
        .unwrap();
    }
    assert_clean(pool).await;
}

/// A sale's answer is lost and the link gone: the register sells offline over it, and in the evening
/// its Z passes over it too and counts it (`z_builder::z_gate`, operator's decision 2026-12-27; the
/// shift's age does not matter). The next shift opens beside the closed one, sells and closes. The
/// link is back: the sale is settled first — accepted from the tax service's latest check, or the
/// same bytes sent once more — then everything is delivered in order, each document once, and both
/// shifts end `CLOSED`.
#[tokio::test]
async fn over_a_sale_with_no_answer_the_evening_z_passes_and_the_next_shift_opens() {
    for fate in FATES {
        let g = cut_off_over(SELL, fate).await;
        let pool = g.app.db();
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "{fate:?}");
        issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
        let first = current(pool).await;

        issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
        assert_eq!(z_totals(pool, "z-1").await, (3, 4500), "{fate:?}");
        assert_eq!(doc_state(pool, "disputed").await, "SENDING");
        assert_clean(pool).await;

        issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        let second = current(pool).await;
        assert_ne!(first, second);
        assert_eq!(row_state(pool, first).await, CLPD);
        issue(&g, CASHIER_B, SELL, "off-2", CASH_SALE).await;
        issue(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
        assert_eq!(z_totals(pool, "z-2").await, (1, 1500), "{fate:?}");
        assert_clean(pool).await;

        let bytes = stored_signed(pool, "disputed").await;
        the_link_is_back_for_good(&g).await;
        assert_eq!(stored_signed(pool, "disputed").await, bytes, "{fate:?}");
        let sent = if fate == Fate::Taken { 1 } else { 2 };
        assert_eq!(wire_attempts(pool, "disputed").await, sent, "{fate:?}");
        assert_eq!(row_state(pool, first).await, "CLOSED", "{fate:?}");
        assert_eq!(row_state(pool, second).await, "CLOSED", "{fate:?}");
        everything_delivered_in_order(&g).await;
        issue_online(&g, CASHIER_A, OPEN, "open-3", NO_GOODS).await;
        assert_clean(pool).await;
    }
}

/// The shift's Z rests `SENDING`, and the hold the register sells offline over is ANOTHER document —
/// the lost sale (CRAFTED: two documents are never on their way at once). Nothing says what became
/// of that Z, so no shift opens beside it.
#[tokio::test]
async fn no_shift_opens_beside_a_z_on_its_way_that_is_not_the_hold() {
    let g = cut_off_over(SELL, Fate::NotTaken).await;
    let pool = g.app.db();
    held_pass(&g).await;
    issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    sqlx::query("UPDATE fiscal_documents SET state = 'SENDING' WHERE doc_type = 'Z_REPORT'")
        .execute(pool)
        .await
        .unwrap();
    let before = documents(pool).await;
    let refused = drive(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let told = (refused.status, refused.code.as_str());
    assert_eq!(told, (422, "SHIFT_CLOSING_IN_FLIGHT"));
    assert_eq!(documents(pool).await, before, "nothing minted");
}

/// The same past the 36 h of the offline session: a sale is refused, the Z passes, and the next
/// shift is refused by the session's limit — until the link is back.
#[tokio::test]
async fn over_a_sale_with_no_answer_past_36_hours_the_z_passes_and_no_shift_opens() {
    for fate in FATES {
        let g = cut_off_over(SELL, fate).await;
        let pool = g.app.db();
        held_pass(&g).await;
        issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
        let first = current(pool).await;
        hours_pass(pool, 37).await;
        assert_eq!(ask(&g, CASHIER_A, SELL, "off-2").await.0, 503, "{fate:?}");
        issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
        let before = documents(pool).await;
        assert_eq!(
            ask(&g, CASHIER_B, OPEN, "open-2").await,
            answer(503, "OFFLINE_SESSION_LIMIT_EXCEEDED"),
            "{fate:?}"
        );
        assert_eq!(documents(pool).await, before, "nothing minted");

        the_link_is_back_for_good(&g).await;
        assert_eq!(row_state(pool, first).await, "CLOSED", "{fate:?}");
        everything_delivered_in_order(&g).await;
        issue_online(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        assert_clean(pool).await;
    }
}

/// The same outage, the link back for a minute: the lost sale is accepted (it has its number now)
/// and the link drops again before anything of the offline tail has left.
async fn accepted_and_cut_off_again(fate: Fate) -> (Gateway, ShiftId) {
    let g = cut_off_over(SELL, fate).await;
    let pool = g.app.db();
    held_pass(&g).await;
    issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{fate:?}");
    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends, "{fate:?}: nothing has left");
    assert_eq!(node_mode(pool).await, "OFFLINE", "{fate:?}");
    assert_eq!(doc_state(pool, "disputed").await, "SENT", "{fate:?}");
    let first = current(pool).await;
    (g, first)
}

/// The shift closes offline over that sale at any age, and the next shift opens beside it, sells and
/// closes. The link is back: the tail is chained anew behind the sale, everything is delivered in
/// order, each document once, and both shifts end `CLOSED`.
#[tokio::test]
async fn over_a_sale_accepted_meanwhile_the_shift_closes_and_the_next_one_opens() {
    for fate in FATES {
        let (g, first) = accepted_and_cut_off_again(fate).await;
        let pool = g.app.db();
        issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
        assert_eq!(z_totals(pool, "z-1").await, (3, 4500), "{fate:?}");
        assert_clean(pool).await;

        issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        let second = current(pool).await;
        assert_ne!(first, second);
        assert_eq!(row_state(pool, first).await, CLPD);
        issue(&g, CASHIER_B, SELL, "off-2", CASH_SALE).await;
        issue(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
        assert_eq!(z_totals(pool, "z-2").await, (1, 1500), "{fate:?}");
        assert_clean(pool).await;

        the_link_is_back_for_good(&g).await;
        assert_eq!(row_state(pool, first).await, "CLOSED", "{fate:?}");
        assert_eq!(row_state(pool, second).await, "CLOSED", "{fate:?}");
        everything_delivered_in_order(&g).await;
        issue_online(&g, CASHIER_A, OPEN, "open-3", NO_GOODS).await;
        assert_clean(pool).await;
    }
}

/// The same past the 36 h of the offline session: a sale is refused, the Z passes, and the next
/// shift is refused by the session's limit — until the link is back.
#[tokio::test]
async fn over_a_sale_accepted_meanwhile_past_36_hours_the_z_passes_and_no_shift_opens() {
    for fate in FATES {
        let (g, first) = accepted_and_cut_off_again(fate).await;
        let pool = g.app.db();
        hours_pass(pool, 37).await;
        assert_eq!(ask(&g, CASHIER_A, SELL, "off-2").await.0, 503, "{fate:?}");
        issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
        let before = documents(pool).await;
        assert_eq!(
            ask(&g, CASHIER_B, OPEN, "open-2").await,
            answer(503, "OFFLINE_SESSION_LIMIT_EXCEEDED"),
            "{fate:?}"
        );
        assert_eq!(documents(pool).await, before, "nothing minted");
        assert_eq!(current(pool).await, first);

        the_link_is_back_for_good(&g).await;
        assert_eq!(row_state(pool, first).await, "CLOSED", "{fate:?}");
        everything_delivered_in_order(&g).await;
        issue_online(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        assert_clean(pool).await;
    }
}

/// The lost answer is the online Z's own: the stop stays with the link down too, and a shift open
/// is told that the register waits for the tax service (`NODE_WAITS_TAX_SERVICE`, what the contract
/// page says), its key left free. The link is back: the Z settles by itself, the shift is closed,
/// and the same request opens the next one.
#[tokio::test]
async fn over_an_online_z_with_no_answer_a_shift_open_is_told_to_wait() {
    for fate in FATES {
        let g = cut_off_over(Z, fate).await;
        let pool = g.app.db();
        let first = current(pool).await;
        for _ in 0..2 {
            assert_eq!(
                ask(&g, CASHIER_B, OPEN, "open-2").await,
                answer(503, "NODE_WAITS_TAX_SERVICE"),
                "{fate:?}"
            );
            held_pass(&g).await;
            assert_eq!(node_mode(pool).await, "STOP_MODE", "{fate:?}");
        }
        assert_eq!(row_state(pool, first).await, "CLOSING");
        assert!(session_states(pool).await.is_empty(), "never offline");

        the_link_is_back_for_good(&g).await;
        assert_eq!(row_state(pool, first).await, "CLOSED", "{fate:?}");
        issue_online(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        everything_delivered_in_order(&g).await;
        assert_clean(pool).await;
    }
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir src") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Nothing in the production source names the switch that kept the open refused.
#[test]
fn no_switch_of_the_shift_opened_beside_a_closing_one_is_left() {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 100, "the whole tree is read");
    for file in files {
        let text = std::fs::read_to_string(&file).expect("a source file");
        for word in [
            "BesideClosingSwitch",
            "shift_open_beside_closing",
            "shift_beside_closing::",
        ] {
            assert!(!text.contains(word), "{word} in {}", file.display());
        }
    }
}
