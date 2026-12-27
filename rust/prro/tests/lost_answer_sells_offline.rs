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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{
    drain_tick_for_testing, probe_tick_for_testing, HeldProbeLoopForTesting,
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
    held_loop
        .tick(&g.app, &g.registry, &[FN.to_string()])
        .await;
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

/// The automatic entry of an `ONLINE` register keeps its own count: one unused code is enough to
/// enter (the first sale then waits for the close reserve).
#[tokio::test]
async fn s1_the_entry_of_an_online_register_still_asks_for_one_code() {
    let g = shift_with_codes(1).await;
    let (g, _) = with_probe(g, false, None);
    let refused = drive(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    assert_eq!(refused.code, "OFFLINE_CODE_RESERVE_HELD", "{refused:?}");
    assert_eq!(node_mode(g.app.db()).await, "OFFLINE");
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
