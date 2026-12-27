//! A shift over 24 h closes over a sale the tax service has not confirmed, offline and online
//! (operator's decision 2026-12-25; bd `PRRO_GATE-tqmr`).
//!
//! The rule is one function, `z_builder::z_gate`: the register `OFFLINE` or `ONLINE`, the shift over
//! 24 h, and everything the Z would wait for issued online, numbered by the tax service and only not
//! confirmed. Pinned here through the real ingress core, write path, automatic Z, drain, online
//! pass and recheck over a stub tax service that keeps what it took (`drain_stop_common`):
//! - the Z let through — asked for, or automatic — its totals, its one Warning row, the shift after
//!   it, and what becomes of the sale afterwards (confirmed; escalated);
//! - every neighbour of the rule, where the Z waits as it always did, asked for and automatic;
//! - a register that carries its cash between shifts: the drawer stored at the close, the one the
//!   journal gives today, and the ledger scan's verdict — with a difference that is not the sale's
//!   still reported.
//!
//! The shift's age is set on its SHIFT_OPEN (`business_ts`), what every reader of the 24 h limit
//! reads. Made-up register and names; nothing leaves the machine.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::db::invariant_scan::{assert_clean, scan, Violation};
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use prro::operator_actions::{report, ActionRequest};
use prro::services::cash_ledger::reconcile_opening_anchor;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::SystemClock;
use prro::services::write_path::AutoZOutcome;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
const OVER: &str = "Z_OVER_UNCONFIRMED_DOCUMENT";
const AUTO_WAITS: &str = "AUTO_Z_QUIESCENCE_PENDING";
/// The cash of one [`CASH_SALE`].
const KOP: i64 = 1500;

// ─── drivers ─────────────────────────────────────────────────────────────────

/// The shift was opened `hours` ago.
async fn shift_is_open_for(pool: &SqlitePool, hours: i64) {
    let opened_at = (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
    let set = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? WHERE doc_type = 'SHIFT_OPEN' \
         AND shift_id = (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?)",
    )
    .bind(opened_at)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(set.rows_affected(), 1, "one SHIFT_OPEN of the shift");
}

/// An ONLINE shift with a confirmed sale `sure` and the sale `waits`: the tax service took it and
/// answered with its number, and the link was lost before the confirmation. `lastChk` stays down.
async fn a_shift_with_an_unconfirmed_sale(mode: CashCarryMode) -> Gateway {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, mode, None)
        .await
        .expect("the cash mode");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sure", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let answer = drive(&g, CASHIER_A, SELL, "waits", CASH_SALE).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (202, "IN_PROGRESS"),
        "fixture: {answer:?}"
    );
    assert_eq!(doc_state(pool, "waits").await, "SENT", "fixture");
    g
}

/// …and the register offline for a while: one more sale, issued offline; the shift `hours` old.
async fn offline_shift(mode: CashCarryMode, hours: i64) -> Gateway {
    let g = a_shift_with_an_unconfirmed_sale(mode).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, SELL, "offline-sale", CASH_SALE).await;
    shift_is_open_for(g.app.db(), hours).await;
    g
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
    let outcome = g
        .app
        .auto_z_close_over_limit_for_fn(FN, &SystemClock, &view)
        .await
        .expect("an automatic Z tick");
    eprintln!("TRACE automatic Z -> {outcome:?}");
    outcome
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

/// The link is back: the drain delivers the session and closes the old shift.
async fn deliver(g: &Gateway) {
    g.tax.last_chk_down(false);
    link_back(g).await;
    let (_, _, finalized) = tick(g).await;
    assert!(finalized, "the session is delivered");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
}

/// The operator's «Перевірити в ДПС ще раз» on the document of request `idem`.
async fn recheck(g: &Gateway, idem: &str) {
    let request = ActionRequest::RecheckDocument {
        fiscal_number: FN.into(),
        document_id: document(g.app.db(), idem).await.0,
    };
    let command = request.command();
    let action = request.parse().expect("well formed");
    let said = report(command, &runner(g).execute(&action, None).await);
    assert_eq!(said.exit_code, 0, "{said:?}");
}

/// The document of request `idem`: `(document_id hex, lnd, server_fiscal_no)`.
async fn document(pool: &SqlitePool, idem: &str) -> (String, i64, Option<String>) {
    sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), fd.lnd, fd.server_fiscal_no FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn request_status(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE idempotency_key = ?")
        .bind(idem)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Constructed: columns of the document of request `idem`, `set` an SQL fragment.
async fn set_document(pool: &SqlitePool, idem: &str, set: &str) {
    let done = sqlx::query(&format!(
        "UPDATE fiscal_documents SET {set} WHERE lower(hex(document_id)) = ?"
    ))
    .bind(document(pool, idem).await.0)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(done.rows_affected(), 1);
}

async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// What the one Warning row must say of the document of `idem`, resting in `state`.
async fn named(pool: &SqlitePool, idem: &str, state: &str) -> Value {
    let (id, lnd, number) = document(pool, idem).await;
    json!({
        "document_id": id,
        "state": state,
        "lnd": lnd,
        "server_fiscal_no": number.expect("its number"),
    })
}

/// The one Z of the register, by the hex of its id: `(document_id, state, signed file)`.
async fn the_z(pool: &SqlitePool) -> (String, String, Vec<u8>) {
    let all: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), fd.state, df.content FROM fiscal_documents fd \
         JOIN document_files df ON df.document_id = fd.document_id AND df.kind = 'SIGNED_XML' \
         WHERE fd.fiscal_number = ? AND fd.doc_type IN ('Z_REPORT', 'SHIFT_CLOSE')",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(all.len(), 1, "one Z");
    all.into_iter().next().unwrap()
}

/// The register's one Z was issued offline over exactly `over`, said so in ONE Warning row on the
/// shift it closed, and its signed totals are `sales_kop` of cash sales.
async fn assert_the_z_went_over(pool: &SqlitePool, over: Vec<Value>, sales_kop: i64) {
    assert_the_z_went_over_in("OFFLINE_LOCAL_ACK", pool, over, sales_kop).await;
}

/// …and the same of a Z resting in `z_state`: an online one, `SENT` until it is confirmed.
async fn assert_the_z_went_over_in(
    z_state: &str,
    pool: &SqlitePool,
    over: Vec<Value>,
    sales_kop: i64,
) {
    let (z_id, state, signed) = the_z(pool).await;
    assert_eq!(state, z_state);
    let rows: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, severity, actor, event_payload_json FROM audit_log \
         WHERE event_type = ?",
    )
    .bind(OVER)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one row: {rows:?}");
    let shift = hex(current(pool).await);
    let (entity, entity_id, severity, actor, payload) = &rows[0];
    assert_eq!(
        (entity.as_str(), entity_id, severity.as_str(), actor),
        ("shift", &shift, "WARNING", &None)
    );
    // Exactly these keys: no money, no cashier.
    assert_eq!(
        serde_json::from_str::<Value>(payload).unwrap(),
        json!({ "shift_id": shift, "z_document_id": z_id, "documents": over })
    );
    let xml = prro_crypto::cms::signed_data::extract_econtent(&signed).expect("an attached CMS");
    // Windows-1251; what is read here is ASCII.
    let xml = String::from_utf8_lossy(&xml);
    assert!(
        xml.contains(&format!("SMI=\"{sales_kop}\"")),
        "the Z's cash sales are not {sales_kop}: {xml}"
    );
}

/// The Z waits, as it always did: asked for — `503 Z_QUIESCENCE_PENDING`, no request row left
/// (link-lane property P14) — and automatic — nothing made, its one Warning row. The ledger stands,
/// and nothing says a Z went over a document.
async fn assert_the_z_waits(g: &Gateway) {
    let pool = g.app.db();
    let was = ledger(pool).await;
    for command in [Z, "SHIFT_CLOSE"] {
        let answer = drive(g, CASHIER_A, command, "z-waits", NO_GOODS).await;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (503, "Z_QUIESCENCE_PENDING"),
            "{command}: {answer:?}"
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ingress_inbox WHERE idempotency_key = 'z-waits'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "{command}: the refused request leaves no row");
    }
    let waited = audit_rows(pool, AUTO_WAITS).await.len();
    assert_eq!(auto_z(g).await, AutoZOutcome::NotDue);
    assert_eq!(ledger(pool).await, was, "nothing changed");
    assert_eq!(audit_rows(pool, OVER).await.len(), 0);
    // Under 24 h with no schedule the automatic Z is not due at all: it asks nothing.
    let over_24h = prro::services::time_budget::compute_budgets_for_fn(pool, &SystemClock, FN)
        .await
        .unwrap()
        .shift_over_24h();
    assert_eq!(
        audit_rows(pool, AUTO_WAITS).await.len() - waited,
        usize::from(over_24h),
        "the automatic Z says what it waits for"
    );
}

/// The state of the shift row before the current one.
async fn previous_shift(pool: &SqlitePool) -> (String, i64) {
    sqlx::query_as(
        "SELECT state, cash_balance_kop FROM shifts WHERE fiscal_number = ? \
         ORDER BY rowid DESC LIMIT 1 OFFSET 1",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The next shift is open, the register sells, and nothing has moved either.
async fn assert_the_next_shift_works(g: &Gateway) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(projection(pool).await.0, "OPENED");
    assert_eq!(row_state(pool, current(pool).await).await, "OPENED");
    assert_eq!(previous_shift(pool).await.0, "CLOSED");
}

// ─── the Z let through ───────────────────────────────────────────────────────

/// Offline, the shift 25 h old, an online sale numbered and not confirmed: the Z is issued offline,
/// counts all three sales, and names that sale in its one Warning row; the caller gets the ordinary
/// answer and the request is on record like any offline one. The link returns: the drain delivers the Z and
/// closes the shift, the next one opens and sells, and the sale is then confirmed.
#[tokio::test]
async fn over_24h_offline_the_z_does_not_wait_and_the_sale_is_confirmed_later() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();

    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    let over = vec![named(pool, "waits", "SENT").await];
    assert_the_z_went_over(pool, over, 3 * KOP).await;
    assert_eq!(projection(pool).await.0, CLPD);
    // Its request is on record like any document's issued offline: open until the drain delivers it.
    assert_eq!(request_status(pool, "z").await, "PROCESSING");
    assert_eq!(request_status(pool, "offline-sale").await, "PROCESSING");
    assert_clean(pool).await;

    deliver(&g).await;
    assert_eq!(the_z(pool).await.1, "ACK");
    assert_eq!(request_status(pool, "z").await, "DONE");
    assert_eq!(request_status(pool, "offline-sale").await, "DONE");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "next-sale", CASH_SALE).await;
    assert_the_next_shift_works(&g).await;
    let next = current(pool).await;

    tick_online(&g).await;
    assert_eq!(doc_state(pool, "waits").await, "ACK", "confirmed after it");
    assert_eq!(current(pool).await, next);
    assert_the_next_shift_works(&g).await;
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

/// The other end of the sale: after the next shift is open the tax service names a check that is not
/// ours — the sale goes to manual reconciliation, and nothing else moves: the closed shift stays
/// closed, the open one open and selling.
#[tokio::test]
async fn the_sale_escalated_after_the_z_moves_no_shift() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    let next = current(pool).await;
    let was = ledger(pool).await;

    let latest = g.tax.last_id.lock().unwrap().clone().unwrap();
    g.tax.show_a_foreign_check();
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "waits").await, RMR);
    let waits = document(pool, "waits").await;
    let number = waits.2.unwrap();
    assert_eq!(
        ledger(pool).await,
        was.replacen(
            &format!("\"SENT\", Some(\"{number}\")"),
            &format!("\"{RMR}\", Some(\"{number}\")"),
            1
        ),
        "only the sale moved"
    );
    assert_eq!(current(pool).await, next);
    assert_the_next_shift_works(&g).await;

    g.tax.show_as_latest(&latest);
    issue_online(&g, CASHIER_A, SELL, "next-sale", CASH_SALE).await;
    assert_clean(pool).await;
}

/// The automatic Z is let through by the same rule and does not say it waits.
#[tokio::test]
async fn the_automatic_z_does_not_wait_either() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    assert_eq!(auto_z(&g).await, AutoZOutcome::Issued);
    let over = vec![named(pool, "waits", "SENT").await];
    assert_the_z_went_over(pool, over, 3 * KOP).await;
    assert_eq!(audit_rows(pool, AUTO_WAITS).await.len(), 0);
    assert_eq!(projection(pool).await.0, CLPD);
    assert_clean(pool).await;
}

/// `SHIFT_CLOSE` shares the gate and the rule.
#[tokio::test]
async fn a_shift_close_does_not_wait_either() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    issue(&g, CASHIER_A, "SHIFT_CLOSE", "close", NO_GOODS).await;
    let (_, state, _) = the_z(pool).await;
    assert_eq!(state, "OFFLINE_LOCAL_ACK");
    assert_eq!(
        audit_rows(pool, OVER).await[0].1["documents"],
        json!([named(pool, "waits", "SENT").await])
    );
    assert_eq!(projection(pool).await.0, CLPD);
}

/// Further on the way to its confirmation (`KVT1`, `KVT2`) a sale is passed over the same way, and
/// every sale passed over is named, by local number. The `KVT2` one stands behind an earlier sale,
/// so the gate cannot finish it itself. (Constructed states.)
#[tokio::test]
async fn sales_resting_at_kvt1_and_kvt2_are_passed_over_and_all_are_named() {
    let g = a_shift_with_an_unconfirmed_sale(CashCarryMode::Reset).await;
    let pool = g.app.db();
    for idem in ["waits-2", "waits-3"] {
        let answer = drive(&g, CASHIER_A, SELL, idem, CASH_SALE).await;
        assert_eq!(answer.status, 202, "fixture: {answer:?}");
    }
    set_document(pool, "waits-2", "state = 'KVT1'").await;
    set_document(pool, "waits-3", "state = 'KVT2'").await;
    go_offline(&g, 10).await;
    shift_is_open_for(pool, 25).await;

    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    let over = vec![
        named(pool, "waits", "SENT").await,
        named(pool, "waits-2", "KVT1").await,
        named(pool, "waits-3", "KVT2").await,
    ];
    assert_the_z_went_over(pool, over, 4 * KOP).await;
}

/// A Z with nothing to wait for leaves no such row, whatever the shift's age.
#[tokio::test]
async fn an_ordinary_z_of_an_old_shift_leaves_no_row() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, SELL, "offline-sale", CASH_SALE).await;
    shift_is_open_for(pool, 25).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_eq!(audit_rows(pool, OVER).await.len(), 0);
}

// ─── the register that stays ONLINE ──────────────────────────────────────────

/// The register stayed `ONLINE` (item 7 of the same decisions): the tax service takes documents and
/// does not confirm them; the shift `hours` old.
async fn online_shift(mode: CashCarryMode, hours: i64) -> Gateway {
    let g = a_shift_with_an_unconfirmed_sale(mode).await;
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    shift_is_open_for(g.app.db(), hours).await;
    g
}

/// The Z is SENT and the shift closed over the unconfirmed sale: the caller is answered
/// `202 IN_PROGRESS` (the Z itself is not confirmed either), the shift `CLOSED` with the sale in the
/// Z's totals and its one Warning row.
async fn assert_the_shift_closed_online(g: &Gateway, sales_kop: i64) {
    let pool = g.app.db();
    let over = vec![named(pool, "waits", "SENT").await];
    assert_the_z_went_over_in("SENT", pool, over, sales_kop).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(row_state(pool, current(pool).await).await, "CLOSED");
    assert_clean(pool).await;
}

/// Online, the shift 25 h old, the sale numbered and not confirmed: the Z is sent, counts both
/// sales, names the unconfirmed one, and the shift closes; the next one opens and sells while
/// neither is confirmed. The tax service confirms again: the sale and the Z are settled by the
/// ordinary online pass, and no shift moves.
#[tokio::test]
async fn over_24h_online_the_z_does_not_wait_and_the_sale_is_confirmed_later() {
    let g = online_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();

    let answer = drive(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (202, "IN_PROGRESS"),
        "{answer:?}"
    );
    assert_the_shift_closed_online(&g, 2 * KOP).await;

    for (command, idem, payload) in [
        ("SHIFT_OPEN", "next-open", NO_GOODS),
        (SELL, "next-sale", CASH_SALE),
    ] {
        let answer = drive(&g, CASHIER_A, command, idem, payload).await;
        assert_eq!(answer.status, 202, "{command}: {answer:?}");
        assert_eq!(doc_state(pool, idem).await, "SENT");
    }
    assert_the_next_shift_works(&g).await;
    let next = current(pool).await;
    assert_clean(pool).await;

    g.tax.last_chk_down(false);
    tick_online(&g).await;
    for idem in ["waits", "z", "next-open", "next-sale"] {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
        assert_eq!(request_status(pool, idem).await, "DONE", "{idem}");
    }
    assert_eq!(current(pool).await, next);
    assert_the_next_shift_works(&g).await;
    assert_eq!(audit_rows(pool, OVER).await.len(), 1);
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

/// The other end of the sale: the Z confirmed, the next shift open, the tax service names a check
/// that is not ours — the sale goes to manual reconciliation and no shift moves, as after an offline
/// Z.
#[tokio::test]
async fn the_sale_escalated_after_an_online_z_moves_no_shift() {
    let g = online_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(doc_state(pool, "waits").await, "SENT", "fixture");
    let next = current(pool).await;

    let latest = g.tax.last_id.lock().unwrap().clone().unwrap();
    g.tax.show_a_foreign_check();
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "waits").await, RMR);
    assert_eq!(doc_state(pool, "z").await, "ACK");
    assert_eq!(current(pool).await, next);
    assert_the_next_shift_works(&g).await;

    g.tax.show_as_latest(&latest);
    issue_online(&g, CASHIER_A, SELL, "next-sale", CASH_SALE).await;
    assert_clean(pool).await;
}

/// The automatic Z online, by the same rule: it does not say it waits.
#[tokio::test]
async fn the_automatic_z_does_not_wait_online_either() {
    let g = online_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    auto_z(&g).await;
    assert_the_shift_closed_online(&g, 2 * KOP).await;
    assert_eq!(audit_rows(pool, AUTO_WAITS).await.len(), 0);
}

/// `SHIFT_CLOSE` online shares the gate and the rule.
#[tokio::test]
async fn a_shift_close_does_not_wait_online_either() {
    let g = online_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    let answer = drive(&g, CASHIER_A, "SHIFT_CLOSE", "close", NO_GOODS).await;
    assert_eq!(answer.status, 202, "{answer:?}");
    assert_eq!(the_z(pool).await.1, "SENT");
    assert_eq!(
        audit_rows(pool, OVER).await[0].1["documents"],
        json!([named(pool, "waits", "SENT").await])
    );
    assert_eq!(projection(pool).await.0, "CLOSED");
}

/// Online the neighbours of the rule wait as offline: a shift of 23 h; a sale on its way out; a sale
/// in manual reconciliation nobody ruled on; a sale without the tax service's number. (Constructed
/// states.)
#[tokio::test]
async fn online_the_neighbours_of_the_rule_still_wait() {
    let g = online_shift(CashCarryMode::Reset, 23).await;
    assert_the_z_waits(&g).await;

    let pool = g.app.db();
    shift_is_open_for(pool, 25).await;
    for set in [
        "state = 'SENDING'".to_string(),
        "state = 'ERROR_RETRYABLE'".to_string(),
        format!("state = '{RMR}'"),
        "state = 'SENT', server_fiscal_no = ''".to_string(),
    ] {
        set_document(pool, "waits", &set).await;
        assert_the_z_waits(&g).await;
    }
}

// ─── the Z that waits ────────────────────────────────────────────────────────

/// 23 h: the shift may still wait.
#[tokio::test]
async fn under_24h_the_z_waits() {
    let g = offline_shift(CashCarryMode::Reset, 23).await;
    assert_the_z_waits(&g).await;
}

/// 25 h, and the register does not trade: it is on its way between OFFLINE and ONLINE, or stopped.
/// (Named when ONLINE waited too; the operator's item 7 of 2026-12-25 took it out — see "the register
/// that stays ONLINE".)
#[tokio::test]
async fn in_any_mode_but_offline_the_z_waits() {
    let g = online_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    for mode in ["GOING_OFFLINE", "GOING_ONLINE", "STOP_MODE"] {
        set_mode(pool, mode).await;
        assert_the_z_waits(&g).await;
    }
}

/// A sale on its way out: nobody knows whether the tax service has it. (Constructed with a number,
/// which a real one does not have: the state alone holds the Z.)
#[tokio::test]
async fn a_sale_in_sending_holds_the_z() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    set_document(g.app.db(), "waits", "state = 'SENDING'").await;
    assert_the_z_waits(&g).await;
}

/// A sale to be sent again. (Constructed with a number, as above.)
#[tokio::test]
async fn a_sale_to_be_retried_holds_the_z() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    set_document(g.app.db(), "waits", "state = 'ERROR_RETRYABLE'").await;
    assert_the_z_waits(&g).await;
}

/// A sale in manual reconciliation nobody ruled on: a person settles it first.
#[tokio::test]
async fn a_sale_in_manual_reconciliation_holds_the_z() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    set_document(g.app.db(), "waits", &format!("state = '{RMR}'")).await;
    assert_the_z_waits(&g).await;
}

/// A sale issued OFFLINE and on its way — here beside the online one the rule would pass over:
/// every document must be of that kind.
#[tokio::test]
async fn an_offline_sale_in_flight_holds_the_z() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    set_document(
        g.app.db(),
        "offline-sale",
        "state = 'SENT', server_fiscal_no = 'OFF-1'",
    )
    .await;
    assert_the_z_waits(&g).await;
    // …and alone.
    set_document(g.app.db(), "waits", "state = 'ACK'").await;
    assert_the_z_waits(&g).await;
}

/// `SENT` without the tax service's number: not a proof that it has the sale.
#[tokio::test]
async fn a_sent_sale_without_a_number_holds_the_z() {
    let g = offline_shift(CashCarryMode::Reset, 25).await;
    let pool = g.app.db();
    for number in ["NULL", "''"] {
        set_document(pool, "waits", &format!("server_fiscal_no = {number}")).await;
        assert_the_z_waits(&g).await;
    }
}

// ─── cash carried between shifts ─────────────────────────────────────────────

/// `(re-derived, stored)` opening of the open shift, and what the ledger scan says of the drawer.
async fn drawer(pool: &SqlitePool) -> ((i64, i64), Vec<Violation>) {
    let anchor = reconcile_opening_anchor(pool, FN)
        .await
        .unwrap()
        .expect("an open shift");
    let said = scan(pool).await.unwrap();
    eprintln!("TRACE drawer (re-derived, stored)={anchor:?} scan={said:?}");
    (anchor, said)
}

/// A register that carries its cash; its Z over the unconfirmed sale delivered, the next shift open;
/// THEN the sale is escalated.
async fn escalated_after_the_drawer_was_stored() -> Gateway {
    let g = offline_shift(CashCarryMode::Carry, 25).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    let latest = g.tax.last_id.lock().unwrap().clone().unwrap();
    g.tax.show_a_foreign_check();
    tick_online(&g).await;
    g.tax.show_as_latest(&latest);
    assert_eq!(doc_state(g.app.db(), "waits").await, RMR, "fixture");
    g
}

/// Counted when the drawer was stored, not counted today: the next shift holds the sale's cash, the
/// journal gives it without, the scan accepts exactly that.
#[tokio::test]
async fn the_drawer_keeps_the_cash_of_a_sale_escalated_after_it_was_stored() {
    let g = escalated_after_the_drawer_was_stored().await;
    let pool = g.app.db();
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), 3 * KOP));
    assert_eq!(drawer(pool).await, ((2 * KOP, 3 * KOP), vec![]));
}

/// …and confirmed by the recheck after that: the two agree again.
#[tokio::test]
async fn the_drawer_and_the_journal_agree_again_once_the_sale_is_confirmed() {
    let g = escalated_after_the_drawer_was_stored().await;
    let pool = g.app.db();
    let own = document(pool, "waits").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "waits").await;
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    assert_eq!(drawer(pool).await, ((3 * KOP, 3 * KOP), vec![]));
}

/// A Z over TWO unconfirmed sales; after the drawer was stored one is escalated and the other is
/// confirmed. The other was counted then and is counted now: it adds nothing to the difference, and
/// the scan accepts exactly the escalated one's cash. (A receipt that adds nothing is weighed only
/// beside one that does: with no difference the scan has nothing to ask.)
#[tokio::test]
async fn of_two_sales_passed_over_only_the_escalated_one_makes_the_difference() {
    let g = a_shift_with_an_unconfirmed_sale(CashCarryMode::Carry).await;
    let pool = g.app.db();
    let answer = drive(&g, CASHIER_A, SELL, "waits-2", CASH_SALE).await;
    assert_eq!(answer.status, 202, "fixture: {answer:?}");
    go_offline(&g, 10).await;
    shift_is_open_for(pool, 25).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    let over = vec![
        named(pool, "waits", "SENT").await,
        named(pool, "waits-2", "SENT").await,
    ];
    assert_the_z_went_over(pool, over, 3 * KOP).await;
    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), 3 * KOP));

    // One pass asks about both, the older first: that answer names a check that is not ours, the
    // next one is the register's own latest check.
    g.tax
        .answer_last_chk_in(0, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "waits").await, RMR);
    assert_eq!(doc_state(pool, "waits-2").await, "ACK");
    assert_eq!(drawer(pool).await, ((2 * KOP, 3 * KOP), vec![]));

    // The escalated one confirmed too: the drawer and the journal agree.
    let own = document(pool, "waits").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "waits").await;
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    assert_eq!(drawer(pool).await, ((3 * KOP, 3 * KOP), vec![]));
}

/// The cash of one [`CASH_SALE`], given back.
const CASH_RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;

/// The unconfirmed document is a RETURN: it takes cash out, so once it is escalated the journal
/// gives MORE than the drawer stored with it — the opposite sign of a sale's. The scan accepts
/// exactly that; confirmed by the recheck, the two agree again.
#[tokio::test]
async fn the_drawer_stays_without_the_cash_of_a_return_escalated_after_it_was_stored() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, CashCarryMode::Carry, None)
        .await
        .expect("the cash mode");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sale-1", CASH_SALE).await;
    issue_online(&g, CASHIER_A, SELL, "sale-2", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let answer = drive(&g, CASHIER_A, "RETURN", "gives-back", CASH_RETURN).await;
    assert_eq!(answer.status, 202, "fixture: {answer:?}");
    go_offline(&g, 10).await;
    shift_is_open_for(pool, 25).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    let over = vec![named(pool, "gives-back", "SENT").await];
    assert_the_z_went_over(pool, over, 2 * KOP).await;
    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), KOP));
    assert_eq!(drawer(pool).await, ((KOP, KOP), vec![]));

    g.tax
        .answer_last_chk_in(0, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "gives-back").await, RMR);
    assert_eq!(drawer(pool).await, ((2 * KOP, KOP), vec![]));

    let own = document(pool, "gives-back").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "gives-back").await;
    assert_eq!(doc_state(pool, "gives-back").await, "ACK");
    assert_eq!(drawer(pool).await, ((KOP, KOP), vec![]));
}

/// The same good as [`CASH_SALE`] (15.00): 5.00 by card, a 20.00 banknote for the rest, 10.00 of
/// change — the drawer keeps 10.00.
const CARD_AND_CHANGE_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":2000},{"type":"CASHLESS_1","amount_kopecks":500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;

/// The unconfirmed sale is paid partly by card and in cash with change: once it is escalated, the
/// drawer and the journal differ by the cash KEPT — neither the card's part nor the change — and
/// the scan accepts exactly that; confirmed by the recheck, the two agree again.
#[tokio::test]
async fn the_difference_of_a_sale_with_a_card_part_and_change_is_the_cash_kept() {
    const KEPT: i64 = 1000;
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, CashCarryMode::Carry, None)
        .await
        .expect("the cash mode");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sure", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let answer = drive(&g, CASHIER_A, SELL, "mixed", CARD_AND_CHANGE_SALE).await;
    assert_eq!(answer.status, 202, "fixture: {answer:?}");
    go_offline(&g, 10).await;
    shift_is_open_for(pool, 25).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    let over = vec![named(pool, "mixed", "SENT").await];
    assert_the_z_went_over(pool, over, KOP + KEPT).await;
    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), KOP + KEPT));

    g.tax
        .answer_last_chk_in(0, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "mixed").await, RMR);
    assert_eq!(drawer(pool).await, ((KOP, KOP + KEPT), vec![]));

    let own = document(pool, "mixed").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "mixed").await;
    assert_eq!(doc_state(pool, "mixed").await, "ACK");
    assert_eq!(drawer(pool).await, ((KOP + KEPT, KOP + KEPT), vec![]));
}

/// Escalated BEFORE the drawer was stored (the service started during the outage and asked), then
/// confirmed: the next shift opened without the sale's cash and stays so, the journal gives it with
/// it, the scan accepts exactly that — the other sign.
#[tokio::test]
async fn the_drawer_lacks_the_cash_of_a_sale_escalated_before_it_was_stored() {
    let g = offline_shift(CashCarryMode::Carry, 25).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    // The start asks about the sale and hears of a check that is not ours, once.
    g.tax.last_chk_down(false);
    g.tax
        .answer_last_chk_in(0, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "waits").await, RMR, "fixture");
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture");

    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), 2 * KOP));
    assert_eq!(drawer(pool).await, ((2 * KOP, 2 * KOP), vec![]));

    let own = document(pool, "waits").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "waits").await;
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    assert_eq!(drawer(pool).await, ((3 * KOP, 2 * KOP), vec![]));
}

/// The shift's drawer stored as `stored`; the scan's verdict must be the drift from `re_derived`.
async fn assert_a_real_drift(pool: &SqlitePool, stored: i64, re_derived: i64) {
    store_the_drawer(pool, stored).await;
    assert_eq!(
        drawer(pool).await.1,
        vec![Violation::CashAnchorDrift {
            fiscal_number: FN.into(),
            stored,
            re_derived,
        }]
    );
}

async fn store_the_drawer(pool: &SqlitePool, stored: i64) {
    sqlx::query("UPDATE shifts SET cash_balance_kop = ? WHERE shift_id = ?")
        .bind(stored)
        .bind(current(pool).await.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
}

/// The same after an ONLINE Z: it closes its shift and stores the drawer at once, with no offline
/// session. The sale escalated later: the scan accepts exactly its cash; any other difference, and
/// the sale's own without the row that says when the drawer was stored, is still a drift. Confirmed
/// by the recheck, the two agree again.
#[tokio::test]
async fn the_drawer_keeps_the_cash_of_a_sale_escalated_after_an_online_z() {
    let g = online_shift(CashCarryMode::Carry, 25).await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), 2 * KOP));
    assert_eq!(drawer(pool).await, ((2 * KOP, 2 * KOP), vec![]));

    g.tax
        .answer_last_chk_in(0, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "waits").await, RMR);
    assert_eq!(drawer(pool).await, ((KOP, 2 * KOP), vec![]));

    for stored in [2 * KOP + 700, 0, KOP + 700] {
        assert_a_real_drift(pool, stored, KOP).await;
    }
    store_the_drawer(pool, 2 * KOP).await;
    assert_eq!(drawer(pool).await.1, vec![], "the sale's own is accepted");

    let own = document(pool, "waits").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "waits").await;
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    assert_eq!(drawer(pool).await, ((2 * KOP, 2 * KOP), vec![]));

    // Both agree, the sale's cash gone from the drawer: a drift.
    assert_a_real_drift(pool, KOP, 2 * KOP).await;
}

/// The ONLINE Z's answer is lost and the Z held; the start asks about the sale and hears of a check
/// that is not ours; only then the Z is found accepted and the drawer stored, WITHOUT the sale. The
/// sale confirmed later: the scan accepts exactly its cash, with the other sign.
#[tokio::test]
async fn the_drawer_of_a_held_online_z_is_dated_by_its_acceptance() {
    let g = online_shift(CashCarryMode::Carry, 25).await;
    g.tax.lose_answer_in(0);
    let answer = drive(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_ne!(answer.status, 200, "fixture: {answer:?}");
    assert_eq!(doc_state(g.app.db(), "z").await, "SENDING", "fixture");
    g.tax.last_chk_down(false);
    g.tax
        .answer_last_chk_in(1, LastChkReply::Foreign("DPS-SOMEBODY-ELSE"));
    let asked = g.tax.last_chks();
    let g = g.restart().await;
    let pool = g.app.db();
    eprintln!(
        "TRACE the start asked {} times, mode {}, block {:?}",
        g.tax.last_chks() - asked,
        node_mode(pool).await,
        sqlx::query_as::<_, (String, String)>(
            "SELECT event_type, COALESCE(event_payload_json, '') FROM audit_log \
             ORDER BY audit_id DESC LIMIT 12"
        )
        .fetch_all(pool)
        .await
    );
    assert_eq!(doc_state(pool, "waits").await, RMR, "fixture");
    assert_eq!(doc_state(pool, "z").await, "SENDING", "fixture");

    let_the_window_pass(pool).await;
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    g.app
        .resolve_held_for_fn(FN, &view)
        .await
        .expect("a pass of the held resolver");
    assert_eq!(node_mode(pool).await, "ONLINE");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    assert_eq!(previous_shift(pool).await, ("CLOSED".into(), KOP));
    assert_eq!(drawer(pool).await, ((KOP, KOP), vec![]));

    let own = document(pool, "waits").await.2.unwrap();
    g.tax.show_as_latest(&own);
    recheck(&g, "waits").await;
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    assert_eq!(drawer(pool).await, ((2 * KOP, KOP), vec![]));
    assert_a_real_drift(pool, 3 * KOP, 2 * KOP).await;
}

/// The scan's tolerance is that sale's cash and nothing more: a foreign difference on the same shift
/// — beside the sale's, or in its place — is drift, and so is the sale's own without the Z's row.
#[tokio::test]
async fn a_difference_that_is_not_the_sales_is_still_reported() {
    let g = escalated_after_the_drawer_was_stored().await;
    let pool = g.app.db();
    let open = current(pool).await;
    for stored in [3 * KOP + 700, KOP, 2 * KOP + 700] {
        sqlx::query("UPDATE shifts SET cash_balance_kop = ? WHERE shift_id = ?")
            .bind(stored)
            .bind(open.as_bytes().to_vec())
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            drawer(pool).await.1,
            vec![Violation::CashAnchorDrift {
                fiscal_number: FN.into(),
                stored,
                re_derived: 2 * KOP,
            }]
        );
    }
    sqlx::query("UPDATE shifts SET cash_balance_kop = ? WHERE shift_id = ?")
        .bind(3 * KOP)
        .bind(open.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(drawer(pool).await.1, vec![], "the sale's own is accepted");
    sqlx::query("DELETE FROM audit_log WHERE event_type = ?")
        .bind(OVER)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        drawer(pool).await.1,
        vec![Violation::CashAnchorDrift {
            fiscal_number: FN.into(),
            stored: 3 * KOP,
            re_derived: 2 * KOP,
        }],
        "without the Z's row"
    );
}
