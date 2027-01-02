//! A lost answer and then no link: the register goes on selling offline while the disputed document
//! waits (bd `PRRO_GATE-hdgz`). A document sent ONLINE whose answer was lost rests `SENDING` and
//! stops the register; when the tax service cannot be asked either, the register sells offline over
//! it — by the supervisor's held-probe tick or by the next request that finds no connection. Once
//! the tax service answers, the document is settled FIRST; if it was taken, the offline documents
//! are chained onto it anew before they are delivered.
//!
//! Over the real ingress, write path, held resolver, drain and supervisor ticks, a stub tax service
//! that checks its chain and refuses copies (`tests/drain_stop_common`); made-up names; the ledger
//! oracle clean after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use futures::FutureExt;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::offline_sync::auto_entry::{DpsReachability, NotEntered};
use prro::services::offline_sync::drain_interrupt::{Cause, NotInterrupted};
use prro::services::time_budget::FixedClock;
use sqlx::SqlitePool;

const ENTERED: &str = "AUTO_GO_OFFLINE";
const NOT_ENTERED: &str = "AUTO_GO_OFFLINE_NOT_ENTERED";
const INTERRUPTED: &str = "OFFLINE_DRAIN_INTERRUPTED";
const ENDED: &str = "OFFLINE_DRAIN_INTERRUPT_ENDED";
const NEEDS_A_PERSON: &str = "HELD_NEEDS_A_PERSON";

const SERVICE_IN: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":90000,"return_kopecks":0}}"#;
const SERVICE_OUT: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":0,"return_kopecks":100}}"#;
const CASH_RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;
const EPZ: &str = r#"{"direction":"SALE","goods":[],"payments":[{"type":"CASHLESS_1","amount_kopecks":20000,"acquirer_slip":{"payment_form_index":2,"merchant_id":"M-1","terminal_id":"T-1","operation_type":"PURCHASE","pan":"**** 4242","approval_code":"APPR1","payment_system":"Visa","transaction_code":"RRN-1","fee_kopecks":0,"cashier_signature_placeholder":false,"cardholder_signature_placeholder":false}}],"totals":{"sale_kopecks":0,"return_kopecks":0}}"#;

/// The documents a register sells offline over: the command and its payload.
const DISPUTED: [(&str, &str); 5] = [
    ("SELL", CASH_SALE),
    ("RETURN", CASH_RETURN),
    ("SERVICE_IN", SERVICE_IN),
    ("SERVICE_OUT", SERVICE_OUT),
    ("CASH_ADVANCE_EPZ", EPZ),
];

/// What became of the document whose answer never came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Taken,
    NotTaken,
}

// ─── drivers ─────────────────────────────────────────────────────────────────

async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// A shift opened online with cash in the drawer and `codes` unused offline codes; the tax service
/// checks its chain and refuses a copy of what it holds.
async fn shift_with_codes(codes: usize) -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    g.tax.refuse_copies();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SERVICE_IN", "cash-in", SERVICE_IN).await;
    let codes: Vec<String> = (0..codes).map(|i| format!("LAO-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
    clean(g.app.db()).await;
    g
}

/// `command` goes online, its answer is lost (`fate`), and the link is gone with it: the document
/// rests `SENDING`, the register is stopped.
async fn lose(g: &Gateway, command: &str, payload: &str, fate: Fate) {
    match fate {
        Fate::Taken => g.tax.lose_answer_in(0),
        Fate::NotTaken => g.tax.drop_send_in(0),
    }
    let answer = drive(g, CASHIER_A, command, "disputed", payload).await;
    assert_eq!(answer.status, 202, "in progress: {answer:?}");
    g.tax.last_chk_down(true);
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "disputed").await, "SENDING", "{command}");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "{command}");
    clean(pool).await;
}

/// One pass of the supervisor's held-probe loop, from a fresh loop state.
async fn held_pass(g: &Gateway) {
    let mut held_loop = HeldProbeLoopForTesting::default();
    held_loop.tick(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// The held-probe pass cannot ask: the register sells offline, the disputed document waits, nothing
/// was sent.
async fn moved_offline(g: &Gateway) {
    let pool = g.app.db();
    let sends = g.tax.sends();
    held_pass(g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING", "it waits");
    assert_eq!(session_states(pool).await.last().unwrap(), "OPEN");
    clean(pool).await;
}

/// `n` more offline sales `off-<from>…`.
async fn sales_offline(g: &Gateway, from: usize, n: usize) {
    for i in from..from + n {
        issue(g, CASHIER_A, "SELL", &format!("off-{i}"), CASH_SALE).await;
        clean(g.app.db()).await;
    }
}

/// `(unsigned_xml_sha256, previous_hash)` of the document of request `idem`.
async fn chain_of(pool: &SqlitePool, idem: &str) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    sqlx::query_as(
        "SELECT fd.unsigned_xml_sha256, fd.previous_hash FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The same of the register's newest offline session BEGIN.
async fn chain_of_begin(pool: &SqlitePool) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    sqlx::query_as(
        "SELECT unsigned_xml_sha256, previous_hash FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The document id (lower hex) of request `idem`.
async fn doc_hex(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The issued documents of request `idem`: one request, one document.
async fn documents_of(pool: &SqlitePool, idem: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key LIKE ? || '%' AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn attention(pool: &SqlitePool) -> Vec<String> {
    prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .expect("the status")
        .attention
}

/// The write path with the automatic entry on, its connection probe answering `connected`.
struct Probe {
    connected: AtomicBool,
    calls: AtomicUsize,
}

#[async_trait]
impl DpsReachability for Probe {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.connected.load(Ordering::SeqCst)
    }
}

/// `g` with the automatic entry on (`clock`: another clock for the limits).
fn with_probe(mut g: Gateway, connected: bool, clock: Option<&str>) -> (Gateway, Arc<Probe>) {
    let probe = Arc::new(Probe {
        connected: AtomicBool::new(connected),
        calls: AtomicUsize::new(0),
    });
    let binding = match clock {
        None => InlineWritePath::new(g.app.clone(), g.registry.clone()),
        Some(at) => InlineWritePath::new_with_clock(
            g.app.clone(),
            g.registry.clone(),
            Arc::new(FixedClock::from_rfc3339(at)),
        ),
    };
    g.wp = Arc::new(binding.with_reachability(probe.clone()));
    (g, probe)
}

// ─── S1: the entry ───────────────────────────────────────────────────────────

/// Scenario 1, every type: the answer lost, the link gone; one held-probe pass and the register
/// sells offline in a new session (one Warning `AUTO_GO_OFFLINE` naming the document that waits).
/// The offline documents chain from what stood BEFORE the disputed one; it stays `SENDING`; the
/// status says so. Its own repeat is answered "in progress" and makes no second document.
#[tokio::test]
async fn s1_a_lost_answer_then_no_link_the_next_sale_is_issued_offline() {
    for (command, payload) in DISPUTED {
        for fate in [Fate::Taken, Fate::NotTaken] {
            let g = shift_with_codes(10).await;
            let pool = g.app.db();
            lose(&g, command, payload, fate).await;
            moved_offline(&g).await;

            let rows = audit_rows(pool, ENTERED).await;
            assert_eq!(rows.len(), 1, "{command} {fate:?}: {rows:?}");
            assert_eq!(rows[0].0, FN);
            assert_eq!(rows[0].1["cause"], "held_lastchk_unreachable");
            assert_eq!(rows[0].1["mode_before"], "STOP_MODE");
            assert_eq!(rows[0].1["mode_after"], "OFFLINE");
            assert_eq!(
                rows[0].1["held_document_id"].as_str(),
                Some(doc_hex(pool, "disputed").await.as_str())
            );
            assert!(rows[0].1["offline_session_id"].is_string());
            assert!(audit_rows(pool, INTERRUPTED).await.is_empty());

            sales_offline(&g, 1, 2).await;
            let (_, before) = chain_of(pool, "disputed").await;
            let (begin, root) = chain_of_begin(pool).await;
            assert_eq!(root, before, "{command}: rooted at what stood before it");
            assert_eq!(chain_of(pool, "off-1").await.1, begin, "{command}");
            assert_eq!(
                chain_of(pool, "off-2").await.1,
                chain_of(pool, "off-1").await.0
            );
            assert_eq!(doc_state(pool, "disputed").await, "SENDING");
            let status = attention(pool).await;
            assert!(
                status.contains(&"DELIVERY_HELD_SELLING_OFFLINE".to_string()),
                "{command}: {status:?}"
            );

            let sends = g.tax.sends();
            let again = drive(&g, CASHIER_A, command, "disputed", payload).await;
            assert_eq!(again.status, 202, "{command}: {again:?}");
            assert_eq!(g.tax.sends(), sends, "a repeat sends nothing");
            assert_eq!(documents_of(pool, "disputed").await, 1);
            clean(pool).await;
        }
    }
}

/// The next request moves the register itself when it finds no connection, without waiting for the
/// tick: the sale is issued offline. With a connection the stop stays (the tax service may answer
/// about the document) and the sale is refused.
#[tokio::test]
async fn s1_the_next_request_finds_no_connection_and_is_issued_offline() {
    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    let (g, probe) = with_probe(g, true, None);
    let pool = g.app.db();
    let refused = drive(&g, CASHIER_A, "SELL", "off-0", CASH_SALE).await;
    assert_eq!(refused.status, 503, "{refused:?}");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "a connection: the stop");
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert!(audit_rows(pool, NOT_ENTERED).await.is_empty());

    probe.connected.store(false, Ordering::SeqCst);
    sales_offline(&g, 1, 2).await;
    assert_eq!(node_mode(pool).await, "OFFLINE");
    let rows = audit_rows(pool, ENTERED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["cause"], "held_connection_down");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
}

/// Asserts that neither the tick nor a request with no connection moves the register, and that
/// `why` is said once.
async fn the_stop_stays(g: Gateway, why: &str, clock: Option<&str>) {
    let (g, _) = with_probe(g, false, clock);
    let pool = g.app.db();
    for i in 0..2 {
        let refused = drive(&g, CASHIER_A, "SELL", &format!("no-{i}"), CASH_SALE).await;
        assert_eq!(refused.status, 503, "{why}: {refused:?}");
        if clock.is_none() {
            held_pass(&g).await;
        }
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{why}");
    }
    assert!(session_states(pool)
        .await
        .iter()
        .all(|state| state == "CLOSED"));
    assert!(audit_rows(pool, ENTERED).await.is_empty(), "{why}");
    let said = audit_rows(pool, NOT_ENTERED).await;
    assert_eq!(said.len(), 1, "{why}: said once: {said:?}");
    assert_eq!(said[0].1["why"], why);
    assert_eq!(
        said[0].1["held_document_id"].as_str(),
        Some(doc_hex(pool, "disputed").await.as_str())
    );
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
}

/// The register may not work offline: the stop stays, said once. Too few codes is the write
/// path's own count — the first offline document needs four (the BEGIN, itself, the Z, the next
/// session's BEGIN): with three nothing moves, with four the sale is issued.
#[tokio::test]
async fn s1_offline_not_allowed_the_stop_stays() {
    let g = shift_with_codes(3).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    the_stop_stays(g, "NO_OFFLINE_CODES", None).await;

    let g = shift_with_codes(4).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    moved_offline(&g).await;
    sales_offline(&g, 1, 1).await;

    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    sqlx::query("UPDATE fiscal_number_config SET offline_enabled = 0 WHERE fiscal_number = ?")
        .bind(FN)
        .execute(g.app.db())
        .await
        .unwrap();
    the_stop_stays(g, "OFFLINE_NOT_ENABLED", None).await;

    // 168 hours of offline work earlier this month, by the write path's clock.
    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', '2026-07-01T00:00:00Z', '2026-07-08T00:00:00Z')",
    )
    .bind(FN)
    .execute(g.app.db())
    .await
    .unwrap();
    the_stop_stays(g, "MONTH_LIMIT_REACHED", Some("2026-07-08T12:30:00Z")).await;

    // The shift is not open (a state no document of these types is held in: put there by hand).
    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSING' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(g.app.db())
        .await
        .unwrap();
    let refused = g
        .app
        .interrupt_drain(FN, Cause::HeldLastChkUnreachable)
        .await
        .unwrap();
    assert_eq!(
        refused,
        Err(NotInterrupted::MayNotWorkOffline(
            NotEntered::ShiftNotOpened
        ))
    );
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE");
}

/// The automatic entry of an `ONLINE` register counts the codes the document that asks needs
/// (`PRRO_GATE-66oy`; the numbers: `registration_check.rs`): a sale cut off with one code is
/// answered `DPS_UNREACHABLE` and moves nothing.
#[tokio::test]
async fn s1_an_online_register_with_too_few_codes_for_the_sale_stays_online() {
    let g = shift_with_codes(1).await;
    let (g, _) = with_probe(g, false, None);
    let refused = drive(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    assert_eq!(refused.code, "DPS_UNREACHABLE", "{refused:?}");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    assert!(session_states(g.app.db()).await.is_empty());
}

/// A shift's opening and closing document stop the register as before: the tick cannot ask, the
/// request finds no connection, nothing moves.
#[tokio::test]
async fn s1_a_shift_document_is_not_sold_over() {
    for command in ["Z_REPORT", "SHIFT_OPEN"] {
        let g = shift_with_codes(10).await;
        if command == "SHIFT_OPEN" {
            issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
        }
        lose(&g, command, NO_GOODS, Fate::Taken).await;
        let (g, _) = with_probe(g, false, None);
        held_pass(&g).await;
        let refused = drive(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
        assert_ne!(refused.status, 200, "{command}: {refused:?}");
        assert_eq!(node_mode(g.app.db()).await, "STOP_MODE", "{command}");
        assert!(session_states(g.app.db()).await.is_empty(), "{command}");
        clean(g.app.db()).await;
    }
}

/// The entry looks at the hold again under the lease: a stopped register with nothing resting that
/// may be sold over is not moved, whoever asked.
#[tokio::test]
async fn s1_the_entry_reads_the_hold_again() {
    let g = shift_with_codes(10).await;
    let pool = g.app.db();
    sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let refused = prro::services::offline_sync::drain_interrupt::sell_over_online_hold(
        pool,
        &prro::services::time_budget::SystemClock,
        g.app.config().offline.enforcement_toggles(),
        FN,
        Cause::HeldLastChkUnreachable,
    )
    .await
    .unwrap();
    assert_eq!(refused, Err(NotInterrupted::NoOnlineHold));
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert!(session_states(pool).await.is_empty());
}

/// The entry goes on only in the session a restored stop left `OPEN`: over a live session in any
/// other state (none rests beside such a hold today: put there by hand) nothing moves and nothing is
/// said. The same register with its session `OPEN` again goes on in it.
#[tokio::test]
async fn s1_the_entry_goes_on_only_in_an_open_session() {
    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    moved_offline(&g).await;
    let pool = g.app.db();
    assert!(
        prro::services::offline_sync::drain_interrupt::restore_stop(pool, FN, "test")
            .await
            .unwrap()
    );
    for (state, expected) in [("DRAINING", false), ("OPENING", false), ("OPEN", true)] {
        sqlx::query("UPDATE offline_sessions SET state = ? WHERE fiscal_number = ?")
            .bind(state)
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        let moved = g
            .app
            .interrupt_drain(FN, Cause::HeldLastChkUnreachable)
            .await
            .unwrap();
        if expected {
            assert!(moved.is_ok(), "{state}: {moved:?}");
            assert_eq!(node_mode(pool).await, "OFFLINE", "{state}");
        } else {
            assert_eq!(moved, Err(NotInterrupted::SessionNotOpen), "{state}");
            assert_eq!(node_mode(pool).await, "STOP_MODE", "{state}");
        }
        assert_eq!(session_states(pool).await, vec![state], "one session");
        assert_eq!(
            audit_rows(pool, INTERRUPTED).await.len(),
            usize::from(expected),
            "{state}"
        );
    }
    assert!(audit_rows(pool, NOT_ENTERED).await.is_empty());
    clean(pool).await;
}

/// A verdict for a person ends it: a latest check that is not ours, or the resolver's attempts
/// spent. Marked once per reservation; from there the register does not go offline over it.
#[tokio::test]
async fn s1_a_persons_verdict_keeps_the_register_stopped() {
    for spent in [false, true] {
        let g = shift_with_codes(10).await;
        let pool = g.app.db();
        lose(&g, "SELL", CASH_SALE, Fate::NotTaken).await;
        moved_offline(&g).await;
        sales_offline(&g, 1, 1).await;
        if spent {
            for _ in 0..2 {
                link_is_back(&g).await;
                g.tax.drop_send_in(0);
                held_pass(&g).await;
                assert_eq!(node_mode(pool).await, "STOP_MODE", "asked: the stop");
                assert!(audit_rows(pool, NEEDS_A_PERSON).await.is_empty());
                clean(pool).await;
            }
            assert_eq!(wire_attempts(pool, "disputed").await, 3);
        } else {
            g.tax.show_a_foreign_check();
        }
        for _ in 0..2 {
            link_is_back(&g).await;
            held_pass(&g).await;
            assert_eq!(node_mode(pool).await, "STOP_MODE");
        }
        let marked = audit_rows(pool, NEEDS_A_PERSON).await;
        assert_eq!(marked.len(), 1, "spent {spent}: {marked:?}");
        clean(pool).await;

        // The link gone again: the stop stays.
        g.tax.last_chk_down(true);
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE", "spent {spent}");
        let (g, _) = with_probe(g, false, None);
        let refused = drive(&g, CASHIER_A, "SELL", "no-1", CASH_SALE).await;
        assert_eq!(refused.status, 503, "{refused:?}");
        clean(g.app.db()).await;
    }
}

/// The link is back (asking and sending), the minimum gap of the sends passed.
async fn link_is_back(g: &Gateway) {
    g.tax.last_chk_down(false);
    let_the_window_pass(g.app.db()).await;
}

/// A start while the document waits: the stop first (`by: boot`), nothing sent, nothing recovered
/// over the hold; the link still down, the next pass sells offline again in the SAME session.
#[tokio::test]
async fn s1_a_restart_restores_the_stop_and_the_next_pass_sells_again() {
    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::NotTaken).await;
    moved_offline(&g).await;
    sales_offline(&g, 1, 1).await;
    let sends = g.tax.sends();
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(g.tax.sends(), sends, "a start sends nothing");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
    let ended = audit_rows(pool, ENDED).await;
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].1["by"], "boot");
    clean(pool).await;

    moved_offline(&g).await;
    let again = audit_rows(pool, INTERRUPTED).await;
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0].1["session_from"], "OPEN");
    assert_eq!(again[0].1["mode_from"], "STOP_MODE");
    assert_eq!(audit_rows(pool, ENTERED).await.len(), 1, "one session");
    assert_eq!(session_states(pool).await, vec!["OPEN"]);
    sales_offline(&g, 2, 1).await;
    assert_eq!(
        chain_of(pool, "off-2").await.1,
        chain_of(pool, "off-1").await.0
    );
}

/// The register sells offline over the disputed sale (`fate`) and closes its shift there: the BEGIN,
/// a sale, the Z; with `next` also the opening of the next shift and a sale in it.
async fn shift_closed_offline(fate: Fate, next: bool) -> Gateway {
    let g = shift_with_codes(14).await;
    lose(&g, "SELL", CASH_SALE, fate).await;
    moved_offline(&g).await;
    sales_offline(&g, 1, 1).await;
    issue(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    if next {
        issue(&g, CASHIER_A, "SHIFT_OPEN", "open-2", NO_GOODS).await;
        sales_offline(&g, 2, 1).await;
    }
    clean(g.app.db()).await;
    g
}

/// The register's shift as the node has it.
async fn shift_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// One session through it all, and nothing said about a register that went on selling.
async fn one_session_nothing_said(pool: &SqlitePool) {
    assert_eq!(audit_rows(pool, ENTERED).await.len(), 1, "one session");
    let said = audit_rows(pool, NOT_ENTERED).await;
    assert!(said.is_empty(), "{said:?}");
}

/// A restart with the link down, the shift opened offline over the disputed document: the register
/// goes back to its own open session and sells (bd `PRRO_GATE-9dvx`); the link back, everything is
/// delivered.
#[tokio::test]
async fn s1_a_restart_in_a_shift_opened_offline_sells_again() {
    let g = shift_closed_offline(Fate::NotTaken, true)
        .await
        .restart()
        .await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(shift_state(pool).await, "OPENED_LOCAL_PENDING_DRAIN");
    moved_offline(&g).await;
    sales_offline(&g, 3, 1).await;
    one_session_nothing_said(pool).await;

    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    let idems = ["disputed", "off-1", "z", "open-2", "off-2", "off-3"];
    the_drain_finishes(&g, &idems).await;
    sells_online_again(&g).await;
}

/// The same without a restart: the tax service answers once — the stop is put back — and the link is
/// gone again. The pass that cannot ask moves the register, and so does a request that finds no
/// connection.
#[tokio::test]
async fn s1_an_answer_then_no_link_in_a_shift_opened_offline_sells_again() {
    for by_the_request in [false, true] {
        let g = shift_closed_offline(Fate::NotTaken, true).await;
        link_is_back(&g).await;
        g.tax.drop_send_in(0);
        held_pass(&g).await;
        assert_eq!(node_mode(g.app.db()).await, "STOP_MODE", "it answered");
        g.tax.last_chk_down(true);
        let (g, _) = with_probe(g, false, None);
        if !by_the_request {
            moved_offline(&g).await;
        }
        sales_offline(&g, 3, 1).await;
        assert_eq!(node_mode(g.app.db()).await, "OFFLINE");
        one_session_nothing_said(g.app.db()).await;
    }
}

/// A restart with the shift closed offline and the next one not opened yet: back in the session, the
/// next shift is opened offline and sells.
#[tokio::test]
async fn s1_a_restart_after_an_offline_z_opens_the_next_shift_offline() {
    let g = shift_closed_offline(Fate::NotTaken, false)
        .await
        .restart()
        .await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(shift_state(pool).await, "CLOSING_LOCAL_PENDING_DRAIN");
    moved_offline(&g).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "open-2", NO_GOODS).await;
    sales_offline(&g, 2, 1).await;
    one_session_nothing_said(pool).await;
}

/// A first entry judges the shift as ever, whatever sessions the register had before: a closed one is
/// no session to go back to. (The state is put there by hand, as above.)
#[tokio::test]
async fn s1_a_first_entry_with_the_shift_not_open_stays_stopped() {
    let g = shift_with_codes(10).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', '2026-07-01T00:00:00Z', '2026-07-01T01:00:00Z')",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    for state in ["CLOSING", "OPENED_LOCAL_PENDING_DRAIN"] {
        sqlx::query("UPDATE node_state SET shift_state = ? WHERE fiscal_number = ?")
            .bind(state)
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{state}");
    }
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    let said = audit_rows(pool, NOT_ENTERED).await;
    assert_eq!(said.len(), 1, "once per hold and reason: {said:?}");
    assert_eq!(said[0].1["why"], "SHIFT_NOT_OPENED");
}

/// Nothing is said about a register that sells offline already, though the codes have run down to
/// the reserve; once it is stopped and that is what keeps it stopped, it is said — once.
#[tokio::test]
async fn s1_a_reason_is_said_when_it_keeps_the_register_stopped_and_not_before() {
    let g = shift_with_codes(5).await;
    lose(&g, "SELL", CASH_SALE, Fate::Taken).await;
    moved_offline(&g).await;
    sales_offline(&g, 1, 2).await;
    for _ in 0..2 {
        held_pass(&g).await;
        assert_eq!(node_mode(g.app.db()).await, "OFFLINE");
    }
    one_session_nothing_said(g.app.db()).await;

    let g = g.restart().await;
    let pool = g.app.db();
    for _ in 0..2 {
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE");
    }
    let said = audit_rows(pool, NOT_ENTERED).await;
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].1["why"], "NO_OFFLINE_CODES");
    clean(pool).await;
}

// ─── S2, S3: the link is back ────────────────────────────────────────────────

const COMPLETED: &str = "OPERATOR_COMPLETION";
const RECHAINED: &str = "OFFLINE_TAIL_RECHAINED";
const REFUSED: &str = "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED";
const BEHIND: &str = "SENT_PROBE_LAST_CHK_BEHIND";

/// The disputed document of `command` rests, the register sells offline: the BEGIN and two sales.
async fn sold_over(command: &str, payload: &str, fate: Fate) -> Gateway {
    let g = shift_with_codes(12).await;
    lose(&g, command, payload, fate).await;
    moved_offline(&g).await;
    sales_offline(&g, 1, 2).await;
    g
}

async fn seed(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The offline documents not delivered yet, `(id, lnd)` in order.
async fn undelivered(pool: &SqlitePool) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT lower(hex(document_id)), lnd FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'OFFLINE_LOCAL_ACK' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The disputed document is accepted, the offline ones are not delivered yet: the seed stays at the
/// last of them, the acceptance's own row names every one, the oracle is clean.
async fn accepted_under_the_tail(g: &Gateway) {
    let pool = g.app.db();
    assert!(server_number(pool, "disputed").await.is_some(), "accepted");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    let tail = undelivered(pool).await;
    let last: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE fiscal_number = ? \
         ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(seed(pool).await, last, "the seed is left at the tail");
    let rows = audit_rows(pool, COMPLETED).await;
    let kept: Vec<(String, i64)> = rows.last().expect("the acceptance's row").1["kept_tail"]
        .as_array()
        .expect("the tail is named")
        .iter()
        .map(|d| {
            (
                d["doc"].as_str().unwrap().to_string(),
                d["lnd"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(kept, tail);
    assert!(!kept.is_empty());
    clean(pool).await;
}

/// The supervisor's drain, its back-off passed.
async fn supervisor_drain(g: &Gateway) {
    g.app
        .advance_drain_backoff_for_testing(FN, Duration::from_secs(3600))
        .await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

async fn supervisor_probe(g: &Gateway) {
    g.app
        .advance_drain_backoff_for_testing(FN, Duration::from_secs(3600))
        .await;
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// The minutes go by until the register is `ONLINE` again: the session closed, everything of `idems`
/// delivered.
async fn the_drain_finishes(g: &Gateway, idems: &[&str]) {
    let pool = g.app.db();
    for _ in 0..3 {
        supervisor_probe(g).await;
        supervisor_drain(g).await;
        clean(pool).await;
        if node_mode(pool).await == "ONLINE" {
            break;
        }
    }
    assert_eq!(node_mode(pool).await, "ONLINE", "the drain finished");
    assert_eq!(session_states(pool).await.last().unwrap(), "CLOSED");
    // The disputed document is an online one: the online convergence confirms it, behind whatever
    // was delivered after it.
    for _ in 0..3 {
        convergence_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
        clean(pool).await;
    }
    for idem in idems {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
    }
    g.tax.assert_nothing_registered_twice();
}

/// The offline documents went after the disputed one, chained onto it anew: one re-chain, its cause
/// and the document named; the tax service took everything once, in order.
async fn delivered_after_it(g: &Gateway, idems: &[&str]) {
    let pool = g.app.db();
    let (own, _) = chain_of(pool, "disputed").await;
    let (begin, root) = chain_of_begin(pool).await;
    assert_eq!(root, own, "the BEGIN chains from the disputed document");
    assert_eq!(chain_of(pool, idems[0]).await.1, begin);
    let rows = audit_rows(pool, RECHAINED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["cause"], "held_online_accepted");
    assert_eq!(
        rows[0].1["accepted_document"]["document_id"].as_str(),
        Some(doc_hex(pool, "disputed").await.as_str())
    );
    let accepted = g.tax.accepted();
    assert_eq!(accepted.len(), idems.len() + 5, "{accepted:?}");
    assert_eq!(
        Some(&accepted[2]),
        server_number(pool, "disputed").await.as_ref()
    );
    for (i, idem) in idems.iter().enumerate() {
        assert_eq!(accepted[4 + i], offline_number(pool, idem).await, "{idem}");
    }
    assert_eq!(documents_of(pool, "disputed").await, 1);
}

/// The register works online after it all: the next sale chains from the session's END.
async fn sells_online_again(g: &Gateway) {
    issue_online(g, CASHIER_A, "SELL", "online-again", CASH_SALE).await;
    clean(g.app.db()).await;
}

/// Scenarios 2 and 3, every type: the link is back. The disputed document first — its number from
/// the latest check, or the same bytes sent again when it was not taken; then the offline ones,
/// chained onto it anew.
#[tokio::test]
async fn s3_the_link_is_back_the_disputed_document_first_then_the_offline_ones_after_it() {
    for (command, payload) in DISPUTED {
        for fate in [Fate::Taken, Fate::NotTaken] {
            let g = sold_over(command, payload, fate).await;
            let pool = g.app.db();
            let printed = chain_of(pool, "off-1").await.0;
            let sends = g.tax.sends();
            link_is_back(&g).await;
            held_pass(&g).await;
            let resent = usize::from(fate == Fate::NotTaken);
            assert_eq!(g.tax.sends(), sends + resent, "{command} {fate:?}");
            accepted_under_the_tail(&g).await;

            the_drain_finishes(&g, &["disputed", "off-1", "off-2"]).await;
            delivered_after_it(&g, &["off-1", "off-2"]).await;
            assert_ne!(chain_of(pool, "off-1").await.0, printed, "signed anew");
            assert!(audit_rows(pool, NEEDS_A_PERSON).await.is_empty());
            let again = drive(&g, CASHIER_A, command, "disputed", payload).await;
            assert_eq!(again.status, 200, "{command}: {again:?}");
            sells_online_again(&g).await;
        }
    }
}

/// The link was gone but nothing was sold meanwhile: the acceptance is today's — the seed moves
/// onto the document, no tail is named, the empty session closes without an END.
#[tokio::test]
async fn s2_nothing_sold_meanwhile_the_acceptance_is_as_before() {
    for fate in [Fate::Taken, Fate::NotTaken] {
        let g = shift_with_codes(10).await;
        lose(&g, "SELL", CASH_SALE, fate).await;
        moved_offline(&g).await;
        link_is_back(&g).await;
        held_pass(&g).await;
        let pool = g.app.db();
        assert_eq!(seed(pool).await, chain_of(pool, "disputed").await.0);
        let rows = audit_rows(pool, COMPLETED).await;
        assert!(rows.last().unwrap().1["kept_tail"].is_null(), "{rows:?}");
        the_drain_finishes(&g, &["disputed"]).await;
        assert!(audit_rows(pool, RECHAINED).await.is_empty());
        assert_eq!(g.tax.accepted().len(), 3, "no BEGIN, no END");
        sells_online_again(&g).await;
    }
}

/// Where the service goes down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Killed {
    WhileItWaits,
    InsideTheResend,
    BeforeTheRechain,
}

/// Scenario 4: a kill in every resting state, then the link is back. A start sends nothing and blocks
/// nothing; the end is the same as without the kill.
#[tokio::test]
async fn s3_a_kill_in_every_resting_state_ends_the_same() {
    for fate in [Fate::Taken, Fate::NotTaken] {
        for killed in [
            Killed::WhileItWaits,
            Killed::InsideTheResend,
            Killed::BeforeTheRechain,
        ] {
            if killed == Killed::InsideTheResend && fate == Fate::Taken {
                continue; // it is not sent again
            }
            let mut g = sold_over("SELL", CASH_SALE, fate).await;
            if killed == Killed::WhileItWaits {
                g = g.restart().await;
                assert_eq!(node_mode(g.app.db()).await, "STOP_MODE");
                clean(g.app.db()).await;
            }
            link_is_back(&g).await;
            if killed == Killed::InsideTheResend {
                g.tax.die_in_send(0, true);
                let died = AssertUnwindSafe(held_pass(&g)).catch_unwind().await;
                assert!(died.is_err(), "the service went down inside the resend");
                g = g.restart().await;
                clean(g.app.db()).await;
            }
            held_pass(&g).await;
            accepted_under_the_tail(&g).await;
            if killed == Killed::BeforeTheRechain {
                let sends = g.tax.sends();
                g = g.restart().await;
                assert_eq!(g.tax.sends(), sends, "a start sends nothing");
                assert_ne!(node_mode(g.app.db()).await, "BLOCKED");
                clean(g.app.db()).await;
            }
            the_drain_finishes(&g, &["disputed", "off-1", "off-2"]).await;
            delivered_after_it(&g, &["off-1", "off-2"]).await;
            sells_online_again(&g).await;
        }
    }
}

/// Scenario 5: the link flaps during the settle. It answers once and is gone again — before the
/// resend is through, and once more after the acceptance: each time the register goes back to
/// selling offline in the same session, and what it sold meanwhile goes with the rest.
#[tokio::test]
async fn s3_the_link_flaps_during_the_settle() {
    let g = sold_over("SELL", CASH_SALE, Fate::NotTaken).await;
    let pool = g.app.db();
    // It answers, the resend is lost, and it is gone.
    link_is_back(&g).await;
    g.tax.drop_send_in(0);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "it answered: the stop");
    clean(pool).await;
    g.tax.last_chk_down(true);
    moved_offline(&g).await;
    sales_offline(&g, 3, 1).await;

    // It answers, the disputed document is accepted, and it is gone before the drain asks.
    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent on an unknown tip");
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(session_states(pool).await, vec!["OPEN"]);
    sales_offline(&g, 4, 1).await;

    g.tax.last_chk_down(false);
    let idems = ["off-1", "off-2", "off-3", "off-4"];
    the_drain_finishes(&g, &idems).await;
    delivered_after_it(&g, &idems).await;
    assert_eq!(audit_rows(pool, ENTERED).await.len(), 1, "one session");
}

/// The tax service's answer is behind the document it took (it names what stood before): nothing is
/// sent, the document is named as waiting for a late answer, nothing is counted; the register sells
/// offline until the answer is there.
#[tokio::test]
async fn s3_an_answer_behind_the_accepted_document_sends_nothing() {
    let g = sold_over("SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    let sends = g.tax.sends();
    g.tax.lag_in(0);
    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, doc_hex(pool, "disputed").await);
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    assert!(audit_rows(pool, HALTED).await.is_empty());
    assert_eq!(node_mode(pool).await, "OFFLINE");
    let holds: i64 = sqlx::query_scalar(
        "SELECT SUM(consecutive_holds) FROM fiscal_documents WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(holds, 0, "not counted");
    sales_offline(&g, 3, 1).await;

    let idems = ["off-1", "off-2", "off-3"];
    the_drain_finishes(&g, &idems).await;
    delivered_after_it(&g, &idems).await;
}

/// The answer is further behind: it names a document older than the one the offline documents chain
/// from. Behind all the same: nothing is sent, and the documents are delivered once it is there.
#[tokio::test]
async fn s3_an_answer_older_than_the_tails_root_sends_nothing_either() {
    let g = sold_over("SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    let accepted = g.tax.accepted();
    let sends = g.tax.sends();
    g.tax.show_as_latest(&accepted[0]);
    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, doc_hex(pool, "disputed").await);
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    assert!(audit_rows(pool, HALTED).await.is_empty());

    g.tax.show_as_latest(accepted.last().unwrap());
    the_drain_finishes(&g, &["disputed", "off-1", "off-2"]).await;
    delivered_after_it(&g, &["off-1", "off-2"]).await;
}

/// A drain that was given no keys (an explicit one) cannot chain the offline documents anew: it
/// sends nothing and says so.
#[tokio::test]
async fn s3_a_drain_without_keys_sends_nothing() {
    let g = sold_over("SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    link_is_back(&g).await;
    held_pass(&g).await;
    let sends = g.tax.sends();
    let summary = drain_tick(&g).await.expect("the explicit drain");
    assert!(!summary.finalized());
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let rows = audit_rows(pool, REFUSED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["cause"], "held_online_accepted");
    assert_eq!(rows[0].1["code"], "NO_KEYS");
    clean(pool).await;
    the_drain_finishes(&g, &["disputed", "off-1", "off-2"]).await;
    delivered_after_it(&g, &["off-1", "off-2"]).await;
}

async fn press(g: &Gateway) -> ActionReport {
    let action = ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    }
    .parse()
    .unwrap();
    let result = runner(g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    operator_actions::report("retry-delivery", &result)
}

async fn rule(g: &Gateway, resolution: &str, number: Option<String>) -> ActionReport {
    let action = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(g.app.db()).await,
        resolution: resolution.into(),
        accepted_fiscal_number: number,
        mac_seed: None,
    }
    .parse()
    .unwrap();
    let result = runner(g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    operator_actions::report("resolve-operator-pending", &result)
}

/// The document not taken, sent again twice in vain: the resolver's attempts are spent, the
/// offline documents stand over it.
async fn attempts_spent() -> Gateway {
    let g = sold_over("SELL", CASH_SALE, Fate::NotTaken).await;
    for _ in 0..2 {
        link_is_back(&g).await;
        g.tax.drop_send_in(0);
        held_pass(&g).await;
        clean(g.app.db()).await;
    }
    link_is_back(&g).await;
    let sends = g.tax.sends();
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends, "no more by itself");
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE");
    assert_eq!(audit_rows(g.app.db(), NEEDS_A_PERSON).await.len(), 1);
    clean(g.app.db()).await;
    g
}

/// A resend exhausted with a tail: a person's. «Передати ще раз» sends the same bytes once more over
/// the undelivered tail; or the ruling "not accepted" — then the offline documents are delivered
/// as they were printed (they chain from what the tax service holds).
#[tokio::test]
async fn s2_the_attempts_spent_a_person_sends_again_or_rules_not_accepted() {
    let g = attempts_spent().await;
    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    accepted_under_the_tail(&g).await;
    the_drain_finishes(&g, &["disputed", "off-1", "off-2"]).await;
    delivered_after_it(&g, &["off-1", "off-2"]).await;

    let g = attempts_spent().await;
    let pool = g.app.db();
    let printed = (chain_of(pool, "off-1").await, chain_of(pool, "off-2").await);
    let before = seed(pool).await;
    let report = rule(&g, "not-accepted", None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(doc_state(pool, "disputed").await, RMR);
    assert_eq!(seed(pool).await, before, "the chain does not move");
    clean(pool).await;
    the_drain_finishes(&g, &["off-1", "off-2"]).await;
    assert_eq!(
        (chain_of(pool, "off-1").await, chain_of(pool, "off-2").await),
        printed,
        "delivered as printed"
    );
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    assert_eq!(g.tax.accepted().len(), 6, "all but the disputed one");
    sells_online_again(&g).await;
}

/// A cashier's key that signs nothing.
mod broken_key {
    use super::*;
    use prro::crypto::errors::{CryptoError, SignKind};
    use prro::crypto::provider::{
        CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    };
    use prro::crypto::session::SigningSession;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::ingress::seam::WritePathEntry;
    use prro::services::write_path::stage_sign::SigningContext;
    use prro::transports::dps::channel::DpsChannel;

    struct NoSignature;
    #[async_trait]
    impl CryptoProvider for NoSignature {
        async fn sign_cms_detached(
            &self,
            _: SignCmsRequest<'_>,
        ) -> Result<SignedCmsBytes, CryptoError> {
            Err(CryptoError::CmsSign {
                reason: SignKind::BackendError,
            })
        }
        async fn verify_dstu(
            &self,
            _: &[u8],
            _: &[u8],
            _: &[u8],
        ) -> Result<DstuVerifyResult, CryptoError> {
            unreachable!("not exercised")
        }
        async fn unwrap_envelope(
            &self,
            _: &[u8],
            _: &[u8],
            _: &SigningSession,
        ) -> Result<Vec<u8>, CryptoError> {
            unreachable!("not exercised")
        }
        async fn fetch_cert_by_ski(
            &self,
            _: &[String],
            _: &[u8; 32],
            _: Duration,
        ) -> Result<CertDer, CryptoError> {
            unreachable!("not exercised")
        }
    }

    struct Loader;
    #[async_trait]
    impl OperatorKeyLoader for Loader {
        async fn load(
            &self,
            operator_id: &str,
            _: &std::path::Path,
            _: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            let mut ctx = signing_ctx_for(operator_id);
            ctx.provider = Arc::new(NoSignature);
            Ok(ctx)
        }
    }

    /// The register's write path with that key.
    pub async fn write_path(g: &Gateway) -> Arc<dyn WritePathEntry> {
        let dps: Arc<dyn DpsChannel> = g.tax.clone();
        let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
            .await
            .expect("build_from_db");
        Arc::new(InlineWritePath::new(g.app.clone(), Arc::new(registry)))
    }
}

/// A shift of its own trouble under a ruling on an online document. The register sold offline over
/// the disputed sale; the key signed nothing for the offline Z, so the Z was aborted. The start puts
/// the stop back. Then the shift is left without its Z by hand (CRAFTED: today it is open again with
/// the abort, and a start heals the one an older version left); the ruling "not accepted" on the
/// disputed sale sends that shift to manual reconciliation (the step after the ruling's
/// transaction). "Resume delivery" is not
/// asked about it: the drain never stopped over this shift. No outcome, no row, the shift stays.
#[tokio::test]
async fn s2_a_not_accepted_ruling_does_not_ask_to_resume_a_shift_stopped_by_something_else() {
    let mut g = sold_over("SELL", CASH_SALE, Fate::NotTaken).await;
    let shift = current(g.app.db()).await;
    g.wp = broken_key::write_path(&g).await;
    let z = drive(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    assert_eq!((z.status, z.code.as_str()), (500, "SIGN_FAILED"), "{z:?}");
    assert_eq!(doc_state(g.app.db(), "z").await, "ABORTED");

    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "STOP_MODE", "the start stops it");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING", "it waits");
    for left_closing in [
        "UPDATE shifts SET state = 'CLOSING_LOCAL_PENDING_DRAIN' WHERE state = 'OPENED'",
        "UPDATE node_state SET shift_state = 'CLOSING_LOCAL_PENDING_DRAIN' \
         WHERE shift_state = 'OPENED'",
    ] {
        let put = sqlx::query(left_closing).execute(pool).await.unwrap();
        assert_eq!(put.rows_affected(), 1, "{left_closing}");
    }
    assert_eq!(projection(pool).await, (CLPD.to_string(), Some(shift)));

    link_is_back(&g).await;
    let action = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(pool).await,
        resolution: "not-accepted".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    }
    .parse()
    .unwrap();
    let ruled = runner(&g)
        .run_in_service(action, Entry::ControlChannel)
        .await
        .expect("the ruling is carried out");
    let operator_actions::ActionOutcome::PendingResolved(ruled) = ruled else {
        panic!("a ruling's outcome: {ruled:?}");
    };
    assert_eq!(doc_state(pool, "disputed").await, RMR, "ruled out");
    assert!(ruled.orphaned_shift_escalated, "the shift without its Z");
    assert!(
        ruled.delivery_resume.is_none(),
        "the ruling asked to resume: {:?}",
        ruled.delivery_resume
    );
    for event in ["DELIVERY_RESUME_REFUSED", RESUMED] {
        let rows = audit_rows(pool, event).await;
        assert!(rows.is_empty(), "{event}: {rows:?}");
    }
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(shift)));
    assert_eq!(row_state(pool, shift).await, RMR);
    clean(pool).await;
}

/// A person's `Accepted` over a tail is the resolver's own: the tail named, the seed left.
#[tokio::test]
async fn s2_an_accepted_ruling_over_a_tail_leaves_the_seed() {
    let g = sold_over("RETURN", CASH_RETURN, Fate::Taken).await;
    let number = g.tax.accepted().last().unwrap().clone();
    link_is_back(&g).await;
    let report = rule(&g, "accepted", Some(number)).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    accepted_under_the_tail(&g).await;
    the_drain_finishes(&g, &["disputed", "off-1", "off-2"]).await;
    delivered_after_it(&g, &["off-1", "off-2"]).await;
}

/// The bytes of an offline document standing over it have ever left (a state nothing drives a
/// register into — the schema allows no second reservation while the first is unresolved, so its
/// trigger and index are taken away here — put there by hand): the disputed document is not sent
/// again, by the resolver or by a person — what the tax service holds is no longer known to be what
/// stood before it.
#[tokio::test]
async fn s2_a_tail_that_has_left_refuses_the_resend() {
    let g = sold_over("SELL", CASH_SALE, Fate::NotTaken).await;
    let pool = g.app.db();
    let off = doc_hex(pool, "off-1").await;
    let of = format!("lower(hex(document_id)) = '{off}'");
    for statement in [
        "DROP TRIGGER delivery_reservation_no_replace".to_string(),
        "DROP INDEX ux_reservation_active".to_string(),
        format!(
            "INSERT INTO delivery_reservation(reservation_id, document_id, fiscal_number, \
                attempt_no, dps_protocol_id, protocol_contract_version, envelope_hash) \
             SELECT randomblob(16), document_id, fiscal_number, 1, 'FSCO_ZZD', 1, randomblob(32) \
             FROM fiscal_documents WHERE {of}"
        ),
        format!(
            "UPDATE delivery_reservation SET state = 'CALL_STARTED', \
                call_started_at = '2026-12-22T00:00:00Z', authorized_generation = 1 WHERE {of}"
        ),
        format!(
            "UPDATE delivery_reservation SET state = 'OUTCOME_OBSERVED', \
                submission_certainty = 'SUBMITTED_UNKNOWN', response_provenance = 'NO_RESPONSE', \
                routing_class = 'TransientRetry', node_effect = 'NoNodeEffect', \
                evidence_kind = 'NoResponse', evidence_text = 'Timeout', \
                apply_state = 'PENDING_APPLY' WHERE {of}"
        ),
        format!("UPDATE delivery_reservation SET apply_state = 'APPLIED' WHERE {of}"),
    ] {
        sqlx::query(&statement).execute(pool).await.unwrap();
    }
    let sends = g.tax.sends();
    link_is_back(&g).await;
    held_pass(&g).await;
    let report = press(&g).await;
    assert_ne!(report.exit_code, 0, "{report:?}");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
}

/// The offline documents stand over the disputed one only when they join it to the seed: the first
/// chains from what stood before it AND the last is the seed. Either end elsewhere (put there by hand)
/// — the disputed document is not sent again, by the resolver or by a person.
#[tokio::test]
async fn s2_a_tail_that_does_not_join_the_document_to_the_seed_refuses_the_resend() {
    for (end, statement) in [
        (
            "the last is not the seed",
            "UPDATE node_state SET last_known_unsigned_xml_sha256 = zeroblob(32)",
        ),
        (
            "the first is rooted elsewhere",
            "UPDATE fiscal_documents SET previous_hash = zeroblob(32) \
             WHERE doc_type = 'OFFLINE_SESSION_BEGIN'",
        ),
    ] {
        let g = sold_over("SELL", CASH_SALE, Fate::NotTaken).await;
        let pool = g.app.db();
        sqlx::query(statement).execute(pool).await.unwrap();
        let sends = g.tax.sends();
        link_is_back(&g).await;
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends, "{end}: the resolver sends nothing");
        let report = press(&g).await;
        assert_ne!(report.exit_code, 0, "{end}: {report:?}");
        assert_eq!(g.tax.sends(), sends, "{end}: a person sends nothing");
        assert_eq!(doc_state(pool, "disputed").await, "SENDING", "{end}");
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{end}");
    }
}

/// After the acceptance the tax service's latest check is nothing of ours: no cause explains it, so
/// nothing is chained anew. The drain goes on as it is, the tax service refuses the first offline
/// document, and the register stops for a person.
#[tokio::test]
async fn s3_a_foreign_check_after_the_acceptance_is_no_cause_to_chain_anew() {
    let g = sold_over("SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    let printed = (chain_of_begin(pool).await, chain_of(pool, "off-1").await);
    let sends = g.tax.sends();
    g.tax.show_a_foreign_check();
    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends + 1, "the first one is sent as it is");
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    assert!(audit_rows(pool, REFUSED).await.is_empty());
    assert_eq!(audit_rows(pool, HALTED).await.len(), 1, "a person's");
    assert_eq!(
        (chain_of_begin(pool).await, chain_of(pool, "off-1").await),
        printed
    );
}

/// The first of the named documents is exempt only on the hash the accepted document itself chains
/// from: on another one it is a break, though the accepted document is the live tip right before it.
#[tokio::test]
async fn s2_the_oracle_holds_the_first_of_the_tail_to_the_accepted_documents_root() {
    use prro::db::invariant_scan::{scan, Violation};
    let g = sold_over("SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    sqlx::query(
        "UPDATE fiscal_documents SET previous_hash = zeroblob(32) \
         WHERE doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .execute(pool)
    .await
    .unwrap();
    let found = scan(pool).await.unwrap();
    let (_, begin_lnd) = undelivered(pool).await[0];
    assert!(
        matches!(&found[..], [Violation::ChainBreak { lnd, .. }] if *lnd == begin_lnd),
        "{found:?}"
    );
}

/// The oracle's exemption is exact and bound to the WHOLE list: the tail the acceptance named is
/// clean until it is re-chained; any document of it left out of the row — the first, one in the
/// middle — or the list in another order, is a break again; so is a named document that does not
/// chain from the one before it, or the first one on another hash.
#[tokio::test]
async fn s2_the_oracle_exempts_only_the_tail_the_acceptance_named() {
    use prro::db::invariant_scan::{scan, Violation};
    async fn broken(pool: &SqlitePool) -> bool {
        scan(pool)
            .await
            .unwrap()
            .iter()
            .any(|v| matches!(v, Violation::ChainBreak { .. }))
    }
    let g = sold_over("SELL", CASH_SALE, Fate::Taken).await;
    let pool = g.app.db();
    link_is_back(&g).await;
    held_pass(&g).await;
    accepted_under_the_tail(&g).await;
    assert!(!broken(pool).await);

    // A document of the session is not in the list (the BEGIN; the first sale), or the list is not
    // in the ledger's order.
    let row: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'OPERATOR_COMPLETION'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let changed = |how: fn(&mut Vec<serde_json::Value>)| {
        let mut row: serde_json::Value = serde_json::from_str(&row).unwrap();
        how(row["kept_tail"].as_array_mut().unwrap());
        row.to_string()
    };
    for (payload, expected) in [
        (changed(|list| drop(list.remove(0))), true),
        (changed(|list| drop(list.remove(1))), true),
        (changed(|list| list.swap(0, 1)), true),
        (row.clone(), false),
    ] {
        sqlx::query(
            "UPDATE audit_log SET event_payload_json = ? WHERE event_type = 'OPERATOR_COMPLETION'",
        )
        .bind(payload)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(broken(pool).await, expected);
    }

    // A named document that is not rooted where the disputed one is; and a break further in.
    for idem in ["off-1", "off-2"] {
        let (_, before) = chain_of(pool, idem).await;
        for (hash, expected) in [(Some(vec![7u8; 32]), true), (before, false)] {
            sqlx::query(
                "UPDATE fiscal_documents SET previous_hash = ? WHERE lower(hex(document_id)) = ?",
            )
            .bind(hash)
            .bind(doc_hex(pool, idem).await)
            .execute(pool)
            .await
            .unwrap();
            assert_eq!(broken(pool).await, expected, "{idem}");
        }
    }

    // One of the list that chains from what stood before the disputed document, but is not the
    // first over it: no place for it.
    let (_, root) = chain_of(pool, "disputed").await;
    sqlx::query("UPDATE fiscal_documents SET previous_hash = ? WHERE lower(hex(document_id)) = ?")
        .bind(root)
        .bind(doc_hex(pool, "off-2").await)
        .execute(pool)
        .await
        .unwrap();
    assert!(broken(pool).await);
}

// ─── S9: the disputed receipt stands behind our own lost code request (bd `PRRO_GATE-7xpb`) ───

const REFUSED_BEHIND: &str = "HELD_REFUSED_BEHIND_OWN_REQUEST";
const LOST_REQUEST: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";
const REQUEST_CLEARED: &str = "OFFLINE_CODES_REQUEST_CLEARED";
const RESEND_RESULT: &str = "HELD_RESEND_RESULT";

/// A code request whose answer is lost; the tax service processes it right after it was asked.
async fn lose_a_code_request(g: &Gateway) {
    use prro::services::offline_sync::offline_code_replenish::OfflineCodeReplenishService;
    let dps: Arc<dyn prro::transports::dps::channel::DpsChannel> = g.tax.clone();
    let asked =
        OfflineCodeReplenishService::new(g.app.clone(), dps, Arc::new(signing_ctx_for(CASHIER_A)))
            .replenish(FN, "12345678", 1, 1)
            .await;
    assert!(asked.is_err(), "the answer is lost: {asked:?}");
    g.tax.process_code_request();
}

/// Two answers lost in a row: the code request's, which the tax service processed, and the one of
/// `command` signed on what stood before it — never taken. The link is gone.
async fn behind_our_own_request(command: &str, payload: &str) -> Gateway {
    let g = shift_with_codes(12).await;
    lose_a_code_request(&g).await;
    g.tax.last_chk_down(true);
    lose(&g, command, payload, Fate::NotTaken).await;
    g
}

/// The lost request's own hash and the seed it was built on, lower hex.
async fn the_request(pool: &SqlitePool) -> (String, String) {
    let rows = audit_rows(pool, LOST_REQUEST).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let field = |name: &str| rows[0].1[name].as_str().unwrap().to_string();
    (field("request_sha256"), field("built_on_seed"))
}

fn hex_of(bytes: Option<Vec<u8>>) -> String {
    let bytes = bytes.expect("a hash");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// How loud the row of the resend's answer is.
async fn the_answers_severity(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ?")
        .bind(RESEND_RESULT)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The disputed receipt is out: never registered, its request closed, one row that says so.
async fn taken_out(g: &Gateway, settled: bool, behind: i64) {
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "disputed").await, "REJECTED");
    assert!(server_number(pool, "disputed").await.is_none());
    let rows = audit_rows(pool, REFUSED_BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["request_settled"], settled);
    assert_eq!(rows[0].1["undelivered_behind_it"], behind);
    assert_eq!(rows[0].1["request_sha256"], the_request(pool).await.0);
    assert!(audit_rows(pool, NEEDS_A_PERSON).await.is_empty());
    clean(pool).await;
}

/// The disputed receipt still rests, the register stopped over it, and it is a person's.
async fn left_to_a_person(g: &Gateway, what: &str) {
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "disputed").await, "SENDING", "{what}");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "{what}");
    assert_eq!(audit_rows(pool, NEEDS_A_PERSON).await.len(), 1, "{what}");
    assert!(audit_rows(pool, REFUSED_BEHIND).await.is_empty(), "{what}");
    clean(pool).await;
}

/// The plain case, every type: the receipt is sent once more, refused as standing behind the
/// request, and taken out; the register sells again on the request. The same key is told what a
/// receipt refused on its first send is told; a new key is issued.
#[tokio::test]
async fn s9_a_receipt_behind_our_own_request_is_refused_and_the_register_sells_again() {
    let control = shift_with_codes(2).await;
    control.tax.reject_send_in(0);
    drive(&control, CASHIER_A, "SELL", "refused", CASH_SALE).await;
    assert_eq!(doc_state(control.app.db(), "refused").await, "REJECTED");
    let told = drive(&control, CASHIER_A, "SELL", "refused", CASH_SALE).await;
    assert_eq!(told.status, 422, "{told:?}");

    for (command, payload) in DISPUTED {
        let g = behind_our_own_request(command, payload).await;
        let pool = g.app.db();
        let sends = g.tax.sends();
        link_is_back(&g).await;
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + 1, "{command}: sent once more");
        taken_out(&g, true, 0).await;
        let severity = the_answers_severity(pool).await;
        assert_eq!(severity, "WARNING", "a tip the ledger knows");
        assert_eq!(node_mode(pool).await, "ONLINE", "{command}");
        let (request, _) = the_request(pool).await;
        assert_eq!(hex_of(seed(pool).await), request, "{command}");
        let cleared = audit_rows(pool, REQUEST_CLEARED).await;
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert_eq!(cleared[0].1["trigger"], "held_document");
        assert_eq!(cleared[0].1["outcome"], "processed");

        let again = drive(&g, CASHIER_A, command, "disputed", payload).await;
        assert_eq!(
            (again.status, again.code.as_str()),
            (told.status, told.code.as_str()),
            "{command}: as after a first send's refusal"
        );
        issue_online(&g, CASHIER_A, command, "again", payload).await;
        assert_eq!(
            hex_of(chain_of(pool, "again").await.1),
            request,
            "{command}"
        );
        assert_eq!(documents_of(pool, "disputed").await, 1, "{command}");
        g.tax.assert_nothing_registered_twice();
        clean(pool).await;
    }
}

/// The register sold offline over the receipt: it is taken out alone, and the drain puts the
/// offline documents onto the request and delivers them.
#[tokio::test]
async fn s9_with_offline_documents_over_it_the_drain_puts_them_onto_the_request() {
    let g = behind_our_own_request("SELL", CASH_SALE).await;
    moved_offline(&g).await;
    sales_offline(&g, 1, 2).await;
    let pool = g.app.db();
    let tail = seed(pool).await;
    link_is_back(&g).await;
    held_pass(&g).await;
    taken_out(&g, false, 3).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(
        seed(pool).await,
        tail,
        "the chain is the offline documents'"
    );
    assert!(audit_rows(pool, REQUEST_CLEARED).await.is_empty());

    the_drain_finishes(&g, &["off-1", "off-2"]).await;
    assert_eq!(doc_state(pool, "disputed").await, "REJECTED");
    let rows = audit_rows(pool, RECHAINED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["cause"], "codes_request_confirmed_late");
    let (request, _) = the_request(pool).await;
    assert_eq!(hex_of(chain_of_begin(pool).await.1), request);
    sells_online_again(&g).await;
}

/// The transaction fails at its last step, and the service goes down: nothing of it stays, and the
/// answer on record settles the receipt after the start — nothing is sent again.
#[tokio::test]
async fn s9_a_death_between_the_answer_and_the_settle_sends_nothing_again() {
    let g = behind_our_own_request("SELL", CASH_SALE).await;
    let before = seed(g.app.db()).await;
    sqlx::query(&format!(
        "CREATE TRIGGER dies_here BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = '{REFUSED_BEHIND}' BEGIN SELECT RAISE(ABORT, 'died'); END"
    ))
    .execute(g.app.db())
    .await
    .unwrap();
    link_is_back(&g).await;
    held_pass(&g).await;
    let pool = g.app.db();
    assert_eq!(audit_rows(pool, RESEND_RESULT).await.len(), 1);
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(seed(pool).await, before);
    assert!(audit_rows(pool, REQUEST_CLEARED).await.is_empty());
    clean(pool).await;
    sqlx::query("DROP TRIGGER dies_here")
        .execute(pool)
        .await
        .unwrap();

    let g = g.restart().await;
    let sends = g.tax.sends();
    link_is_back(&g).await;
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing is sent again");
    taken_out(&g, true, 0).await;
    sells_online_again(&g).await;
}

/// A refusal that says anything else — another tip, another previous hash, none, another code — is
/// a person's: the receipt was sent once, and is not sent again.
#[tokio::test]
async fn s9_any_other_refusal_is_a_persons_after_one_send() {
    for what in ["store", "chk", "no chk", "code"] {
        let g = behind_our_own_request("SELL", CASH_SALE).await;
        let pool = g.app.db();
        let (request, built_on) = the_request(pool).await;
        let other = "ab".repeat(32);
        let says = |store: &str, chk: &str| format!("ERROR_BAD_HASH_PREV  store {store}{chk}");
        let right = format!(" chk {built_on}");
        let (code, text) = match what {
            "store" => (-12, says(&other, &right)),
            "chk" => (-12, says(&request, &format!(" chk {other}"))),
            "no chk" => (-12, says(&request, "")),
            _ => (-5, says(&request, &right)),
        };
        let (sends, before) = (g.tax.sends(), seed(pool).await);
        link_is_back(&g).await;
        g.tax.reject_send_saying(0, code, &text);
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + 1, "{what}");
        link_is_back(&g).await;
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + 1, "{what}: never by itself again");
        left_to_a_person(&g, what).await;
        let foreign = the_answers_severity(pool).await == "CRITICAL";
        assert_eq!(foreign, what == "store", "{what}: a tip nobody here knows");
        assert_eq!(seed(pool).await, before, "{what}");
    }
}

/// No answer to the resend is no verdict: another attempt after the gap, three in all; then a
/// person's.
#[tokio::test]
async fn s9_a_resend_without_an_answer_may_be_repeated_within_the_cap() {
    for answered in [true, false] {
        let g = behind_our_own_request("SELL", CASH_SALE).await;
        let pool = g.app.db();
        let sends = g.tax.sends();
        link_is_back(&g).await;
        g.tax.drop_send_in(0);
        held_pass(&g).await;
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + 1, "not inside the gap");
        assert_eq!(doc_state(pool, "disputed").await, "SENDING");
        assert!(audit_rows(pool, NEEDS_A_PERSON).await.is_empty());
        link_is_back(&g).await;
        if !answered {
            g.tax.drop_send_in(0);
        }
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + 2);
        if answered {
            taken_out(&g, true, 0).await;
            sells_online_again(&g).await;
        } else {
            link_is_back(&g).await;
            held_pass(&g).await;
            assert_eq!(
                g.tax.sends(),
                sends + 2,
                "three in all, the first one included"
            );
            left_to_a_person(&g, "the attempts are spent").await;
        }
    }
}

/// The tax service takes the resend after all: accepted, as after any resend.
#[tokio::test]
async fn s9_taken_after_all_it_is_accepted() {
    let g = gateway(Seam::Closed).await; // a tax service that does not check its chain
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_a_code_request(&g).await;
    g.tax.last_chk_down(true);
    lose(&g, "SELL", CASH_SALE, Fate::NotTaken).await;
    link_is_back(&g).await;
    held_pass(&g).await;
    let pool = g.app.db();
    assert!(server_number(pool, "disputed").await.is_some());
    assert_eq!(doc_state(pool, "disputed").await, "ACK");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(seed(pool).await, chain_of(pool, "disputed").await.0);
    assert!(audit_rows(pool, REFUSED_BEHIND).await.is_empty());
    clean(pool).await;
}

/// A Z that stands has the receipt's money in it: taking the receipt out is a person's to decide,
/// and nothing is sent.
#[tokio::test]
async fn s9_a_receipt_a_standing_z_counted_is_left_to_a_person() {
    let g = behind_our_own_request("SELL", CASH_SALE).await;
    moved_offline(&g).await;
    issue(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    clean(g.app.db()).await;
    let sends = g.tax.sends();
    link_is_back(&g).await;
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    left_to_a_person(&g, "a Z over it").await;
}

/// A Z held behind the request is a person's as before; so is a receipt the request does not stand
/// before: one built on another tip, or made after the receipt. Nothing is sent.
#[tokio::test]
async fn s9_a_shift_document_or_a_request_that_is_not_before_it_is_left_to_a_person() {
    for (what, doctored) in [
        ("a Z", None),
        (
            "another tip",
            Some(
                "UPDATE audit_log SET event_payload_json = json_set(event_payload_json, \
                     '$.built_on_seed', lower(hex(zeroblob(32)))) \
                 WHERE event_type = 'OFFLINE_CODES_REQUEST_AMBIGUOUS'",
            ),
        ),
        (
            "made after it",
            Some(
                "UPDATE audit_log SET audit_id = audit_id + 1000000 WHERE event_type IN \
                     ('OFFLINE_CODES_REQUEST_INTENT', 'OFFLINE_CODES_REQUEST_AMBIGUOUS')",
            ),
        ),
    ] {
        let g = match doctored {
            None => behind_our_own_request("Z_REPORT", NO_GOODS).await,
            Some(_) => behind_our_own_request("SELL", CASH_SALE).await,
        };
        if let Some(sql) = doctored {
            sqlx::query(sql).execute(g.app.db()).await.unwrap();
        }
        let sends = g.tax.sends();
        link_is_back(&g).await;
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends, "{what}: nothing is sent");
        left_to_a_person(&g, what).await;
    }
}
