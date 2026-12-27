//! A document in manual reconciliation that nobody ruled on (UNDECIDED: no `chain_superseded_at`) is
//! owed an answer by a person. Until there is one nobody is told it failed — the first answer and
//! every replay are `202 AWAITS_OPERATOR_RULING`, or, for a receipt issued offline, the accepted
//! answer it already got — its request stays open, and the shift's Z waits for it when the tax service
//! gave it a number. A document RULED OUT ("not accepted", the mark set) is failed, plainly.
//!
//! Driven through the real ingress core, write path, convergence tick, drain, reaper, action runner
//! and page over a stub tax service that keeps what it took; made-up names. An undecided document is
//! made by the `SENT` probe told of a check that is not ours, or put there by hand where said.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use admin_ui_common::{get, send, visible_text};
use common::attached_check::attached_check;
use drain_stop_common::*;
use prro::db::models::enums::{DocState, Protocol, Severity};
use prro::db::models::ids::{DocumentId, DriverId};
use prro::db::repositories::ingress_inbox::InboxRow;
use prro::db::repositories::{audit_log, fiscal_documents, register_views};
use prro::db::tx::with_immediate;
use prro::operator_actions::{report, ActionReport, ActionRequest};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, OfflineIssue, WritePathEntry};
use prro::runtime::ingress::server::{router, IngressState};
use prro::runtime::supervisor::drain_tick_for_testing;
use prro::services::reconciliation::{inbox_reaper, RuntimeView};
use prro::update::decision::{read_ledger, Snapshot};
use serde_json::Value;
use sqlx::SqlitePool;

const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
const WAITS: &str = "AWAITS_OPERATOR_RULING";
const WAITS_TEXT: &str = "Документ очікує рішення адміністратора. Повторно не пробивайте.";
const Z_REFUSED: &str = "Z_QUIESCENCE_PENDING";
const MISMATCH: &str = "BOOT_SENT_LAST_CHK_MISMATCH_RM";
const RECHECK_IT: &str = "Натисніть «Перевірити в ДПС ще раз» на сторінці «Обслуговування».";
const ASK_THE_ADMINISTRATOR: &str = "Зверніться до адміністратора.";

// ─── drivers ─────────────────────────────────────────────────────────────────

/// One request through `write_path`: the HTTP status and the whole answer.
async fn ask_through(
    g: &Gateway,
    write_path: &dyn WritePathEntry,
    command: &str,
    idem: &str,
) -> (u16, Value) {
    let payload = if command == SELL { CASH_SALE } else { NO_GOODS };
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{CASHIER_A}","department":null,"return_check_number":null,"payload":{payload}}}"#
    );
    let command: CanonicalCommand = serde_json::from_str(&body).expect("a command");
    let answer = handle_command(
        &command,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        write_path,
    )
    .await;
    let body = match answer.body {
        IngressBody::Success(r) => serde_json::to_value(&r).unwrap(),
        IngressBody::Error(e) => serde_json::to_value(&e).unwrap(),
        IngressBody::XReport(_) => unreachable!("no X-report is driven here"),
    };
    eprintln!("TRACE {idem} -> {} {body}", answer.http_status);
    (answer.http_status, body)
}

/// One request (the first, or a replay) through the register's own write path. Before it the
/// read-only question about its key (`GET /v1/request/:fn`, the real router) is put: of a request on
/// record it says what the repeat is then answered, and it leaves the requests, the documents and the
/// audit log as they are.
async fn ask(g: &Gateway, command: &str, idem: &str) -> (u16, Value) {
    let was = as_it_stands(g).await;
    let told = told_about(g, idem).await;
    assert_eq!(
        as_it_stands(g).await,
        was,
        "asking about {idem} wrote something"
    );
    let answer = ask_through(g, &*g.wp, command, idem).await;
    if told.1["error_code"] != "REQUEST_NOT_FOUND" {
        assert_eq!(told, answer, "told about {idem}, and its repeat");
    }
    answer
}

/// The ledger, the last audit row, every request's row.
async fn as_it_stands(g: &Gateway) -> (String, i64, Vec<(String, String, Option<String>)>) {
    let pool = g.app.db();
    let requests = sqlx::query_as(
        "SELECT idempotency_key, status, processed_at FROM ingress_inbox ORDER BY rowid",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (ledger(pool).await, audit_mark(pool).await, requests)
}

/// `GET /v1/request/<FN>?key=<idem>`: the HTTP status and the whole answer.
async fn told_about(g: &Gateway, idem: &str) -> (u16, Value) {
    let listener = router(IngressState {
        main_pool: g.app.db().clone(),
        secure_pool: g.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new("drv-test").unwrap(),
        protocol: Protocol::Rest,
        write_path: g.wp.clone(),
        key_valid_to: None,
        registry: None,
    });
    let answer = send(
        &listener,
        get(&format!("/v1/request/{FN}?key={idem}"), None),
    )
    .await;
    let body = serde_json::from_str(&answer.body).expect("JSON");
    (answer.status.as_u16(), body)
}

/// The answer over an undecided document of request `idem`: `202`, the code, the cashier's text, the
/// document and its number — and nothing in it says "refused".
async fn assert_waits(g: &Gateway, idem: &str, (status, body): &(u16, Value)) {
    let pool = g.app.db();
    assert_eq!(
        (*status, body["error_code"].as_str()),
        (202, Some(WAITS)),
        "{body}"
    );
    assert_eq!(body["error_message"], WAITS_TEXT, "{body}");
    assert_eq!(
        body["document_id"].as_str(),
        Some(hex_of(id_of(pool, idem).await).as_str()),
        "{body}"
    );
    let number = server_number(pool, idem).await.filter(|n| !n.is_empty());
    assert_eq!(
        body["server_fiscal_no"].as_str(),
        number.as_deref(),
        "{body}"
    );
}

fn assert_failed((status, body): &(u16, Value)) {
    assert_eq!(
        (*status, body["error_code"].as_str()),
        (422, Some("FISCAL_REJECTED")),
        "{body}"
    );
}

/// The Z of the shift is refused `Z_QUIESCENCE_PENDING`, its text naming the document of `idem` and
/// `action`; nothing changes in the ledger.
async fn assert_z_waits(g: &Gateway, z_idem: &str, idem: &str, action: &str) {
    let pool = g.app.db();
    let was = ledger(pool).await;
    let (status, body) = ask(g, Z, z_idem).await;
    assert_eq!(
        (status, body["error_code"].as_str()),
        (503, Some(Z_REFUSED)),
        "{body}"
    );
    let number = server_number(pool, idem).await.expect("its number");
    let text = body["error_message"].as_str().unwrap();
    assert!(text.contains(&format!("документ № {number} (")), "{text}");
    assert!(text.contains(action), "{text}");
    assert_eq!(
        body["document_id"].as_str(),
        Some(hex_of(id_of(pool, idem).await).as_str()),
        "{body}"
    );
    assert_eq!(body["server_fiscal_no"], number.as_str(), "{body}");
    assert_eq!(ledger(pool).await, was, "nothing changed");
}

/// The signed Z of request `idem` carries the cash sales `sales_kop` (`<M … SMI>`) and nothing else
/// was sold.
async fn assert_z_carries(pool: &SqlitePool, idem: &str, sales_kop: i64) {
    let signed = stored_signed(pool, idem).await;
    let xml = prro_crypto::cms::signed_data::extract_econtent(&signed).expect("an attached CMS");
    // Windows-1251; what is read here is ASCII.
    let xml = String::from_utf8_lossy(&xml);
    let payments: Vec<&str> = xml
        .split("<M ")
        .skip(1)
        .map(|row| row.split('>').next().unwrap())
        .collect();
    assert_eq!(payments.len(), 1, "one payment form: {xml}");
    assert!(
        payments[0].contains(&format!("SMI=\"{sales_kop}\"")),
        "the Z's cash sales are not {sales_kop}: {xml}"
    );
}

/// The `document_id` of the document of request `idem`.
async fn id_of(pool: &SqlitePool, idem: &str) -> DocumentId {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT fd.document_id FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    DocumentId::from_bytes(id.try_into().unwrap())
}

fn hex_of(id: DocumentId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// The request row of `idem`: `(status, processed_at)`.
async fn request_row(pool: &SqlitePool, idem: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, processed_at FROM ingress_inbox WHERE idempotency_key = ?")
        .bind(idem)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn set_request_status(pool: &SqlitePool, idem: &str, status: &str) {
    let set = sqlx::query("UPDATE ingress_inbox SET status = ? WHERE idempotency_key = ?")
        .bind(status)
        .bind(idem)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(set.rows_affected(), 1);
}

/// Constructed: one column of the document of request `idem` (`value` an SQL expression).
async fn set_document(pool: &SqlitePool, idem: &str, column: &str, value: &str) {
    let set = sqlx::query(&format!(
        "UPDATE fiscal_documents SET {column} = {value} WHERE document_id = ?"
    ))
    .bind(id_of(pool, idem).await.as_bytes().to_vec())
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(set.rows_affected(), 1);
}

/// Constructed: the mark a "not accepted" ruling leaves (no action rules on a probe's document yet).
async fn rule_out(pool: &SqlitePool, idem: &str) {
    set_document(pool, idem, "chain_superseded_at", "datetime('now')").await;
}

/// Constructed: the document of `idem` was sent to manual reconciliation by `event`.
async fn escalated_by(pool: &SqlitePool, idem: &str, event: &str, payload: &str) {
    audit_log::append(
        pool,
        "fiscal_document",
        &hex_of(id_of(pool, idem).await),
        event,
        Severity::Error,
        None,
        Some(payload),
    )
    .await
    .unwrap();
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

/// An ONLINE shift with a confirmed sale `older` and the sale `waits`: the tax service answered its
/// send with a number, its confirmation did not come, and then `lastChk` named a check that is not
/// ours — manual reconciliation by the `SENT` probe, the register working. Returns the first answer.
async fn an_undecided_sale() -> (Gateway, (u16, Value)) {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "older", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let first = ask(&g, SELL, "waits").await;
    g.tax.last_chk_down(false);
    assert_eq!(doc_state(pool, "waits").await, "SENT", "fixture");
    g.tax.show_content_as_latest(
        "DPS-SOMEBODY-ELSE",
        &attached_check(b"another program's check"),
    );
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "waits").await, RMR, "fixture");
    assert_eq!(audit_rows(pool, MISMATCH).await.len(), 1, "fixture");
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture");
    (g, first)
}

/// The operator's «Перевірити в ДПС ще раз» on the document of request `idem`.
async fn recheck(g: &Gateway, idem: &str) -> ActionReport {
    let request = ActionRequest::RecheckDocument {
        fiscal_number: FN.into(),
        document_id: hex_of(id_of(g.app.db(), idem).await),
    };
    let command = request.command();
    let action = request.parse().expect("well formed");
    let said = report(command, &runner(g).execute(&action, None).await);
    eprintln!("TRACE {command}: {said:?}");
    said
}

async fn sweep(pool: &SqlitePool) -> inbox_reaper::ReaperSummary {
    inbox_reaper::sweep(pool, None).await.expect("a sweep")
}

/// The reaper's pass leaves the request of `idem` as it is and writes nothing.
async fn assert_the_reaper_leaves(pool: &SqlitePool, idem: &str) {
    let (was, mark) = (request_row(pool, idem).await, audit_mark(pool).await);
    let swept = sweep(pool).await;
    assert_eq!(
        (swept.in_flight_skipped, swept.failed_terminalised),
        (1, 0),
        "{swept:?}"
    );
    assert_eq!(request_row(pool, idem).await, was, "the request row");
    assert_eq!(audit_since(pool, mark).await, vec![], "no reaper row");
}

/// The text of the register's maintenance page.
async fn maintenance_page(g: &Gateway) -> String {
    let router = admin_router(g, runner(g));
    let (cookie, _) = operator_actions_common::sign_in(&router).await;
    let page = send(
        &router,
        get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    visible_text(&page.body)
}

// ─── an online sale ──────────────────────────────────────────────────────────

/// Waiting: every replay says so — before the reaper's passes and after them — and the request stays
/// open; the tax service confirms after all: the SAME request is answered accepted, the same
/// document, the same number.
#[tokio::test]
async fn an_undecided_sale_is_told_as_waiting_until_it_is_confirmed() {
    let (g, first) = an_undecided_sale().await;
    let pool = g.app.db();
    assert_eq!(
        (first.0, first.1["error_code"].as_str()),
        (202, Some("IN_PROGRESS")),
        "{}",
        first.1
    );
    let own = server_number(pool, "waits").await.expect("its number");

    let waiting = ask(&g, SELL, "waits").await;
    assert_waits(&g, "waits", &waiting).await;
    for _ in 0..3 {
        assert_the_reaper_leaves(pool, "waits").await;
    }
    assert_eq!(request_row(pool, "waits").await.0, "PROCESSING");
    let again = ask(&g, SELL, "waits").await;
    assert_eq!(again, waiting, "the same answer");
    assert_z_waits(&g, "z-1", "waits", RECHECK_IT).await;

    g.tax.show_as_latest(&own);
    let said = recheck(&g, "waits").await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    let (status, accepted) = ask(&g, SELL, "waits").await;
    assert_eq!((status, accepted["ok"].as_bool()), (200, Some(true)));
    assert_eq!(accepted["document_id"], waiting.1["document_id"]);
    assert_eq!(accepted["fiscal_id"], own.as_str());
    assert_eq!(request_row(pool, "waits").await.0, "DONE");

    // Both sales are in the shift's Z.
    issue_online(&g, CASHIER_A, Z, "z-2", NO_GOODS).await;
    assert_z_carries(pool, "z-2", 3000).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// …and ruled "not accepted": refused plainly, before the reaper closes the request and after it; the
/// Z no longer waits for it and does not count it.
#[tokio::test]
async fn an_undecided_sale_ruled_not_accepted_is_told_as_failed_and_its_request_closed() {
    let (g, _) = an_undecided_sale().await;
    let pool = g.app.db();
    assert_waits(&g, "waits", &ask(&g, SELL, "waits").await).await;

    rule_out(pool, "waits").await;
    assert_failed(&ask(&g, SELL, "waits").await);
    let swept = sweep(pool).await;
    assert_eq!(swept.failed_terminalised, 1, "{swept:?}");
    assert_eq!(request_row(pool, "waits").await.0, "REJECTED");
    assert_failed(&ask(&g, SELL, "waits").await);

    g.tax
        .show_as_latest(&server_number(pool, "older").await.unwrap());
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_z_carries(pool, "z", 1500).await;
}

/// A request the reaper of an EARLIER version closed over an undecided document: the ledger answers,
/// not the closed row.
#[tokio::test]
async fn a_request_closed_by_an_earlier_version_is_told_as_waiting_too() {
    let (g, _) = an_undecided_sale().await;
    set_request_status(g.app.db(), "waits", "REJECTED").await;
    assert_waits(&g, "waits", &ask(&g, SELL, "waits").await).await;
}

// ─── the first answer ────────────────────────────────────────────────────────

/// Constructed: between its signature and its send the document of the next sale is found in manual
/// reconciliation (`marked` — ruled out). No production road does this under the register's lease;
/// the send's own guard (`StateConflict`) then resolves the FIRST answer from the ledger.
async fn the_next_sale_is_found_in_manual_reconciliation(pool: &SqlitePool, marked: bool) {
    let mark = if marked { "datetime('now')" } else { "NULL" };
    sqlx::query(&format!(
        "CREATE TRIGGER found_in_manual_reconciliation AFTER UPDATE OF state ON fiscal_documents \
         WHEN NEW.state = 'SIGNED' AND NEW.doc_type = 'SELL' BEGIN \
         UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION', \
                server_fiscal_no = 'CONSTRUCTED-1', chain_superseded_at = {mark} \
          WHERE document_id = NEW.document_id; END"
    ))
    .execute(pool)
    .await
    .unwrap();
}

/// The first answer over an undecided document is the replay's: waiting, the request open.
#[tokio::test]
async fn the_first_answer_over_an_undecided_document_leaves_the_request_open() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    the_next_sale_is_found_in_manual_reconciliation(pool, false).await;
    let sends = g.tax.sends();
    let first = ask(&g, SELL, "waits").await;
    assert_eq!(doc_state(pool, "waits").await, RMR, "fixture");
    assert_eq!(g.tax.sends(), sends, "nothing was sent");
    assert_waits(&g, "waits", &first).await;
    assert_eq!(request_row(pool, "waits").await.0, "PROCESSING");
    assert_eq!(ask(&g, SELL, "waits").await, first, "the replay's answer");
}

/// The first answer over a ruled-out document is a refusal, and closes the request.
#[tokio::test]
async fn the_first_answer_over_a_ruled_out_document_is_a_refusal() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    the_next_sale_is_found_in_manual_reconciliation(pool, true).await;
    let (status, body) = ask(&g, SELL, "ruled").await;
    assert_eq!(doc_state(pool, "ruled").await, RMR, "fixture");
    assert_eq!(status, 422, "{body}");
    assert_eq!(request_row(pool, "ruled").await.0, "REJECTED");
    assert_failed(&ask(&g, SELL, "ruled").await);
}

/// A write path that answers one outcome.
struct Answers(FiscalOutcome);
#[async_trait::async_trait]
impl WritePathEntry for Answers {
    async fn fiscalize(&self, _: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        Ok(self.0.clone())
    }
}

/// The first answer over an undecided receipt that was issued OFFLINE is the accepted one: its
/// offline number and business time.
#[tokio::test]
async fn the_first_answer_over_an_undecided_offline_receipt_is_accepted() {
    let g = gateway(Seam::Closed).await;
    let document_id = DocumentId::from_bytes([0xAB; 16]);
    let write_path = Answers(FiscalOutcome {
        document_id,
        fiscal_id: Some("NUMBER-OF-THE-TAX-SERVICE".into()),
        fiscal_ts: None,
        document_state: DocState::RequiresManualReconciliation,
        report_xml: None,
        offline: Some(OfflineIssue {
            fiscal_no: Some("OFFLINE-1".into()),
            issued_at: Some("2026-12-24 10:00:00".into()),
        }),
    });
    let (status, body) = ask_through(&g, &write_path, SELL, "offline").await;
    assert_eq!((status, body["ok"].as_bool()), (200, Some(true)), "{body}");
    assert_eq!(body["document_state"], "OFFLINE_LOCAL_ACK", "{body}");
    assert_eq!(body["issued_offline"], true, "{body}");
    assert_eq!(body["fiscal_id"], "OFFLINE-1", "{body}");
    assert_eq!(body["fiscal_ts"], "2026-12-24 10:00:00", "{body}");
}

// ─── a receipt issued offline ────────────────────────────────────────────────

/// An online sale, the link lost, the sale `waits` issued offline; the link back, the drain sends it
/// and cannot ask for its confirmation: the drain is interrupted, the register sells offline again.
/// Returns the first answer.
async fn an_offline_sale_sent_by_the_drain() -> (Gateway, (u16, Value)) {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "older", CASH_SALE).await;
    go_offline(&g, 10).await;
    let first = ask(&g, SELL, "waits").await;
    assert_eq!(
        (first.0, first.1["document_state"].as_str()),
        (200, Some("OFFLINE_LOCAL_ACK")),
        "fixture: {}",
        first.1
    );
    link_back(&g).await;
    // It answers about the session's BEGIN, and not about the sale.
    g.tax.last_chk_down_after(Some(1));
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    assert_eq!(doc_state(pool, "waits").await, "SENT", "fixture");
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
    (g, first)
}

/// The drain sends a receipt whose request is still open — nothing closes it when the receipt is
/// issued offline, only its confirmation or the reaper — and the repeat is the first answer: the
/// customer holds the receipt.
#[tokio::test]
async fn an_offline_receipt_the_drain_is_sending_is_answered_as_issued() {
    let (g, first) = an_offline_sale_sent_by_the_drain().await;
    assert_eq!(request_row(g.app.db(), "waits").await.0, "PROCESSING");
    assert_eq!(ask(&g, SELL, "waits").await, first);
}

/// [`an_offline_sale_sent_by_the_drain`], and then — CONSTRUCTED, by the probe's own edge and audit
/// row — a start's `SENT` probe is told of a check that is not ours. Returns the first answer.
async fn an_undecided_offline_sale() -> (Gateway, (u16, Value)) {
    let (g, first) = an_offline_sale_sent_by_the_drain().await;
    let pool = g.app.db();
    // (The request of the BEGIN, confirmed by now, is closed with it.)
    sweep(pool).await;
    let id = id_of(pool, "waits").await;
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            fiscal_documents::transition_state(
                tx,
                id,
                DocState::Sent,
                DocState::RequiresManualReconciliation,
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await
    .unwrap();
    escalated_by(
        pool,
        "waits",
        MISMATCH,
        r#"{"actual_id_from_dps":"DPS-SOMEBODY-ELSE"}"#,
    )
    .await;
    assert_eq!(doc_state(pool, "waits").await, RMR, "fixture");
    (g, first)
}

/// The customer holds the receipt: every replay is the first answer, whatever became of the request
/// row — open, closed DONE when the receipt was issued, closed REJECTED by an earlier version — and
/// the reaper leaves an open one. Ruled "not accepted", it is refused over each of them.
#[tokio::test]
async fn an_offline_receipt_is_answered_as_issued_until_it_is_ruled_out() {
    let (g, first) = an_undecided_offline_sale().await;
    let pool = g.app.db();
    assert_eq!(first.1["issued_offline"], true, "fixture");
    assert_eq!(
        first.1["fiscal_id"].as_str(),
        Some(offline_number(pool, "waits").await.as_str())
    );
    set_request_status(pool, "waits", "PROCESSING").await;
    assert_the_reaper_leaves(pool, "waits").await;
    for status in ["NEW", "PROCESSING", "DONE", "REJECTED"] {
        set_request_status(pool, "waits", status).await;
        assert_eq!(ask(&g, SELL, "waits").await, first, "over {status}");
        assert_eq!(request_row(pool, "waits").await.0, status);
    }
    rule_out(pool, "waits").await;
    for status in ["PROCESSING", "DONE", "REJECTED"] {
        set_request_status(pool, "waits", status).await;
        assert_failed(&ask(&g, SELL, "waits").await);
    }
}

/// The tax service gave it a number, so it may hold it: the Z of the shift waits for the person, and
/// is not issued offline over it. Asked again and delivered, the Z carries it.
#[tokio::test]
async fn the_z_waits_for_an_offline_receipt_with_a_number_and_then_carries_it() {
    let (g, _) = an_undecided_offline_sale().await;
    let pool = g.app.db();
    assert_z_waits(&g, "z-1", "waits", RECHECK_IT).await;

    let said = recheck(&g, "waits").await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert_eq!(doc_state(pool, "waits").await, "SENT");
    g.tax.last_chk_down_after(None);
    link_back(&g).await;
    for _ in 0..3 {
        if node_mode(pool).await == "ONLINE" {
            break;
        }
        drain_tick(&g).await.expect("a drain tick");
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(doc_state(pool, "waits").await, "ACK");
    issue_online(&g, CASHIER_A, Z, "z-2", NO_GOODS).await;
    assert_z_carries(pool, "z-2", 3000).await;
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The console's "issue these again" list: a receipt the tax service answered with a number and nobody
/// ruled on is not on it (it may be there already); without a number, or ruled out, it is.
#[tokio::test]
async fn the_issue_again_list_has_no_undecided_receipt_with_a_number() {
    let (g, _) = an_undecided_offline_sale().await;
    let pool = g.app.db();
    let own = id_of(pool, "waits").await.as_bytes().to_vec();
    let number = server_number(pool, "waits").await.expect("its number");
    let listed = || async {
        register_views::held_offline_documents(pool, FN)
            .await
            .unwrap()
            .iter()
            .any(|d| d.document_id == own)
    };
    assert!(!listed().await, "undecided, with a number");
    set_document(pool, "waits", "server_fiscal_no", "NULL").await;
    assert!(listed().await, "undecided, without a number");
    set_document(pool, "waits", "server_fiscal_no", &format!("'{number}'")).await;
    rule_out(pool, "waits").await;
    assert!(listed().await, "ruled out");
}

// ─── without a number; what a person is told; the update ─────────────────────

/// An undecided receipt WITHOUT a tax-service number: the same answer (no number in it), the same open
/// request — and, as before, the Z does not wait. Its open request does not hold back an update of the
/// gateway either.
#[tokio::test]
async fn an_undecided_sale_without_a_number_waits_but_holds_neither_the_z_nor_an_update() {
    let (g, _) = an_undecided_sale().await;
    let pool = g.app.db();
    set_document(pool, "waits", "server_fiscal_no", "NULL").await;
    let answer = ask(&g, SELL, "waits").await;
    assert_waits(&g, "waits", &answer).await;
    assert!(answer.1.get("server_fiscal_no").is_none(), "{}", answer.1);
    assert_the_reaper_leaves(pool, "waits").await;

    g.tax
        .show_as_latest(&server_number(pool, "older").await.unwrap());
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_eq!(request_row(pool, "waits").await.0, "PROCESSING");
    let ledger = read_ledger(pool).await.unwrap();
    assert_eq!(ledger.unclosed_shifts, vec![], "the shift closed");
    assert_eq!(Snapshot::of(0, 0, ledger).busy(), vec![]);
}

/// Two undecided sales of one shift, one with a number and one without: the refusal of the Z names
/// the one it waits for, and says nothing of the other.
#[tokio::test]
async fn the_z_refusal_names_only_the_documents_that_hold_it() {
    let (g, _) = an_undecided_sale().await;
    let pool = g.app.db();
    let (status, alone) = ask(&g, Z, "z-1").await;
    assert_eq!(
        (status, alone["error_code"].as_str()),
        (503, Some(Z_REFUSED)),
        "{alone}"
    );

    // The second one, made as the fixture makes the first; its number is then taken away.
    g.tax.last_chk_down(true);
    ask(&g, SELL, "second").await;
    g.tax.last_chk_down(false);
    g.tax.show_content_as_latest(
        "DPS-SOMEBODY-ELSE",
        &attached_check(b"another program's check"),
    );
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "second").await, RMR, "fixture");
    set_document(pool, "second", "server_fiscal_no", "NULL").await;

    let (status, beside) = ask(&g, Z, "z-2").await;
    assert_eq!(
        (status, beside["error_code"].as_str()),
        (503, Some(Z_REFUSED)),
        "{beside}"
    );
    assert_eq!(beside["error_message"], alone["error_message"]);
    let number = server_number(pool, "waits").await.expect("its number");
    assert_eq!(beside["server_fiscal_no"], number.as_str(), "{beside}");
}

/// A document the recheck cannot settle (not the probe's: a re-drive that was not allowed): the Z's
/// refusal and the maintenance page name it and send the person to the administrator.
#[tokio::test]
async fn a_document_the_recheck_does_not_settle_is_the_administrators() {
    let (g, _) = an_undecided_sale().await;
    let pool = g.app.db();
    escalated_by(pool, "waits", "BOOT_ER_ESCALATED_TO_MANUAL", "{}").await;
    assert_z_waits(&g, "z", "waits", ASK_THE_ADMINISTRATOR).await;
    let number = server_number(pool, "waits").await.unwrap();
    let page = maintenance_page(&g).await;
    assert!(page.contains(&format!("Документ № {number} (")), "{page}");
    assert!(page.contains(ASK_THE_ADMINISTRATOR), "{page}");
    assert!(!page.contains("Перевірити в ДПС ще раз"), "{page}");
}

// ─── an internal error once the document may have left ───────────────────────

const LEFT_OPEN: &str = "INLINE_ERROR_REQUEST_LEFT_OPEN";
/// The database refuses the record of the tax service's answer.
const THE_RECORD_FAILS: &str = "BEFORE UPDATE ON transport_trace";
/// The answer is recorded; the database refuses to apply it to the document.
const THE_APPLY_FAILS: &str =
    "BEFORE UPDATE OF state ON fiscal_documents WHEN OLD.state = 'SENDING'";
/// The database refuses the send's first transaction: nothing goes to the tax service.
const THE_INTENT_FAILS: &str = "BEFORE INSERT ON transport_trace";

async fn the_database_fails(pool: &SqlitePool, when: &str) {
    sqlx::query(&format!(
        "CREATE TRIGGER the_database_fails {when} \
         BEGIN SELECT RAISE(ABORT, 'test: the database fails'); END"
    ))
    .execute(pool)
    .await
    .unwrap();
}

async fn the_database_works(pool: &SqlitePool) {
    sqlx::query("DROP TRIGGER the_database_fails")
        .execute(pool)
        .await
        .unwrap();
}

/// An ONLINE shift with a confirmed sale `older`, and the sale `faulty`, over which the database
/// failed `when` the send had been made: the answer is not a refusal, the request is open, the
/// error recorded once; a replay says the same.
async fn a_sale_the_database_failed_after_the_wire(when: &str, taken: bool) -> Gateway {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "older", CASH_SALE).await;
    the_database_fails(pool, when).await;
    if !taken {
        g.tax.drop_send_in(0);
    }
    let sends = g.tax.sends();
    let first = ask(&g, SELL, "faulty").await;
    assert_eq!(g.tax.sends(), sends + 1, "fixture: it was sent");
    assert_eq!(doc_state(pool, "faulty").await, "SENDING", "fixture");
    assert_eq!(
        (first.0, first.1["error_code"].as_str()),
        (202, Some("IN_PROGRESS")),
        "{when}: {}",
        first.1
    );
    assert_eq!(request_row(pool, "faulty").await.0, "PROCESSING", "{when}");
    let recorded = audit_rows(pool, LEFT_OPEN).await;
    assert_eq!(recorded.len(), 1, "{when}: {recorded:?}");
    assert_eq!(recorded[0].1["code"], "SEND_INTERNAL");
    assert_eq!(recorded[0].1["document_state"], "SENDING");
    let again = ask(&g, SELL, "faulty").await;
    assert_eq!(
        (again.0, again.1["error_code"].as_str()),
        (202, Some("IN_PROGRESS"))
    );
    assert_eq!(g.tax.sends(), sends + 1, "a replay sends nothing");
    assert_the_reaper_leaves(pool, "faulty").await;
    the_database_works(pool).await;
    g
}

/// The service starts again, the held resolver and the convergence run: the SAME request is answered
/// accepted, its one document in the shift's Z.
async fn assert_the_request_follows_its_document(g: Gateway) {
    let g = g.restart().await;
    let pool = g.app.db();
    let id = hex_of(id_of(pool, "faulty").await);
    inbox_reaper::sweep_at_start(pool).await.expect("a sweep");
    let_the_window_pass(pool).await;
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let held = g.app.resolve_held_for_fn(FN, &view).await;
    eprintln!("TRACE resolver: {held:?}");
    for _ in 0..3 {
        tick_online(&g).await;
    }
    assert_eq!(doc_state(pool, "faulty").await, "ACK");
    let (status, accepted) = ask(&g, SELL, "faulty").await;
    assert_eq!(
        (status, accepted["ok"].as_bool()),
        (200, Some(true)),
        "{accepted}"
    );
    assert_eq!(accepted["document_id"], id.as_str(), "the same receipt");
    let number = server_number(pool, "faulty").await.expect("its number");
    assert_eq!(accepted["fiscal_id"], number.as_str());
    assert_eq!(request_row(pool, "faulty").await.0, "DONE");
    issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_z_carries(pool, "z", 3000).await;
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// bd `PRRO_GATE-3sjt` item 2: the tax service TOOK the sale and the database failed on its answer —
/// at the record of it, or at its application to the document. Our own error is no verdict: the
/// request stays open and follows the document.
#[tokio::test]
async fn an_error_after_the_wire_over_a_taken_sale_leaves_its_request_to_the_document() {
    for when in [THE_RECORD_FAILS, THE_APPLY_FAILS] {
        let g = a_sale_the_database_failed_after_the_wire(when, true).await;
        let sends = g.tax.sends();
        let tax = g.tax.clone();
        assert_the_request_follows_its_document(g).await;
        assert_eq!(tax.sends(), sends + 1, "only the Z was sent after it");
    }
}

/// …and the tax service had NOT taken it (the request was lost on its way): the stored bytes are sent
/// again once, the same receipt.
#[tokio::test]
async fn an_error_after_the_wire_over_a_lost_sale_leaves_its_request_to_the_document() {
    let g = a_sale_the_database_failed_after_the_wire(THE_RECORD_FAILS, false).await;
    let sends = g.tax.sends();
    let tax = g.tax.clone();
    assert_the_request_follows_its_document(g).await;
    assert_eq!(tax.sends(), sends + 2, "the sale again, and the Z");
}

/// The other side of the boundary: the database fails before the send's intent is written — nothing
/// was sent. A refusal, as before: the document aborted and the request closed with it, the register
/// sells on.
#[tokio::test]
async fn an_error_before_the_send_closes_the_request_and_aborts_the_document() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    the_database_fails(pool, THE_INTENT_FAILS).await;
    let sends = g.tax.sends();
    let (status, body) = ask(&g, SELL, "faulty").await;
    assert_eq!(
        (status, body["error_code"].as_str()),
        (500, Some("SEND_INTERNAL")),
        "{body}"
    );
    assert_eq!(g.tax.sends(), sends, "nothing was sent");
    assert_eq!(doc_state(pool, "faulty").await, "ABORTED");
    assert_eq!(request_row(pool, "faulty").await.0, "REJECTED");
    assert_eq!(audit_rows(pool, LEFT_OPEN).await, vec![]);
    let (status, body) = ask(&g, SELL, "faulty").await;
    assert_eq!(
        (status, body["error_code"].as_str()),
        (422, Some("INBOX_REJECTED")),
        "{body}"
    );
    the_database_works(pool).await;
    issue_online(&g, CASHIER_A, SELL, "next", CASH_SALE).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// A request closed as refused by an earlier version (or by the reaper before a person ruled
/// "accepted") over a document the ledger holds: the document answers — accepted with its receipt, or
/// in flight, or cancelled behind a ruled-out one. Only a document that ended without being issued, or
/// no document, leaves the answer to the row.
#[tokio::test]
async fn a_closed_request_over_a_live_document_is_answered_by_the_document() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let first = ask(&g, SELL, "taken").await;
    assert_eq!(first.0, 200, "fixture: {}", first.1);
    for status in ["REJECTED", "ERROR"] {
        set_request_status(pool, "taken", status).await;
        assert_eq!(ask(&g, SELL, "taken").await, first, "over {status}");
    }
    set_request_status(pool, "taken", "REJECTED").await;
    for (state, answer) in [
        ("SENDING", (202, Some("IN_PROGRESS"))),
        ("SENT", (202, Some("IN_PROGRESS"))),
        ("KVT2", (202, Some("IN_PROGRESS"))),
        ("REJECTED", (422, Some("INBOX_REJECTED"))),
        ("ABORTED", (422, Some("INBOX_REJECTED"))),
        ("CANCELLED", (422, Some("FISCAL_REJECTED"))),
    ] {
        set_document(pool, "taken", "state", &format!("'{state}'")).await;
        let (status, body) = ask(&g, SELL, "taken").await;
        assert_eq!((status, body["error_code"].as_str()), answer, "{state}");
    }
}

// ─── one table for every answer ──────────────────────────────────────────────

/// Constructed: the production write path, its sale issued and then found as the case says — so that
/// the FIRST answer is read from the ledger, as after a race over the request.
struct FoundAs {
    write_path: std::sync::Arc<dyn WritePathEntry>,
    pool: SqlitePool,
    idem: String,
    state: DocState,
    offline: bool,
    ruled_out: bool,
}

impl FoundAs {
    async fn put(&self) {
        let (pool, idem) = (&self.pool, self.idem.as_str());
        set_document(pool, idem, "state", &format!("'{}'", self.state.as_str())).await;
        if self.offline {
            set_document(pool, idem, "offline_fiscal_no", "700001").await;
        }
        if self.ruled_out {
            rule_out(pool, idem).await;
        }
        set_request_status(pool, idem, "PROCESSING").await;
    }
}

#[async_trait::async_trait]
impl WritePathEntry for FoundAs {
    async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        let issued = self.write_path.fiscalize(row).await.expect("the sale");
        assert_eq!(issued.document_state, DocState::Ack, "fixture");
        self.put().await;
        self.write_path.fiscalize(row).await
    }
}

/// What the cash program is told about a document in EVERY state, by every road: the first answer,
/// the repeat of the request and the question about its key (`ask` compares the two), over a request
/// still open, closed as done and closed as refused.
#[tokio::test]
async fn every_state_of_a_document_is_told_alike_by_every_answer() {
    type Told = (u16, Option<&'static str>);
    const ISSUED: Told = (200, None);
    const ON_ITS_WAY: Told = (202, Some("IN_PROGRESS"));
    const PERSON: Told = (202, Some(WAITS));
    const FAILED: Told = (422, Some("FISCAL_REJECTED"));
    const ABORTED: Told = (422, Some("DOC_ABORTED"));
    const BY_THE_ROW: Told = (422, Some("INBOX_REJECTED"));
    const DRIFT: Told = (500, Some("INBOX_LEDGER_DRIFT"));
    use DocState::*;
    const OFFLINE: bool = true;
    const RULED_OUT: bool = true;
    let in_flight = [Prepared, Signed, Encrypted, Sending, Sent, Kvt1, Kvt2];
    let drained = [Sending, Sent, Kvt1, Kvt2, ErrorRetryable];
    let undecided = RequiresManualReconciliation;
    // (states, issued offline, ruled out) — told over an open request, a DONE one, a refused one.
    let table: [(&[DocState], bool, bool, [Told; 3]); 13] = [
        (&in_flight, !OFFLINE, false, [ON_ITS_WAY, DRIFT, ON_ITS_WAY]),
        (
            &[ErrorRetryable],
            !OFFLINE,
            false,
            [ON_ITS_WAY, DRIFT, ON_ITS_WAY],
        ),
        // Signed offline, not issued yet.
        (
            &[Prepared, Signed, Encrypted],
            OFFLINE,
            false,
            [ON_ITS_WAY, DRIFT, ON_ITS_WAY],
        ),
        // Issued offline, on its way through the drain: the customer holds the receipt.
        (&drained, OFFLINE, false, [ISSUED; 3]),
        (&[Ack], !OFFLINE, false, [ISSUED; 3]),
        (&[OfflineLocalAck, Ack], OFFLINE, false, [ISSUED; 3]),
        (&[undecided], !OFFLINE, false, [PERSON; 3]),
        (&[undecided], OFFLINE, false, [ISSUED; 3]),
        (&[undecided, Cancelled], !OFFLINE, RULED_OUT, [FAILED; 3]),
        (&[undecided, Cancelled], OFFLINE, RULED_OUT, [FAILED; 3]),
        (&[Cancelled], OFFLINE, false, [FAILED; 3]),
        (&[Rejected], !OFFLINE, false, [FAILED, FAILED, BY_THE_ROW]),
        (&[Aborted], !OFFLINE, false, [ABORTED, ABORTED, BY_THE_ROW]),
    ];
    for state in DocState::ALL {
        assert!(table.iter().any(|row| row.0.contains(state)), "{state:?}");
    }
    let cases = table.iter().flat_map(|(states, offline, ruled_out, told)| {
        (states.iter()).map(move |state| (*state, *offline, *ruled_out, *told))
    });

    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let mut wrong = Vec::new();
    for (state, offline, ruled_out, [open, done, refused]) in cases {
        let idem = format!("{}-{offline}-{ruled_out}", state.as_str());
        let idem = idem.as_str();
        let found = FoundAs {
            write_path: g.wp.clone(),
            pool: pool.clone(),
            idem: idem.to_string(),
            state,
            offline,
            ruled_out,
        };
        let first = ask_through(&g, &found, SELL, idem).await;
        let mut check = |road: &str, answer: &(u16, Value), want: Told| {
            let got = (answer.0, answer.1["error_code"].as_str());
            if got != want {
                wrong.push(format!("{idem}, {road}: {got:?}, not {want:?}"));
            }
        };
        check("the first answer", &first, open);
        for (status, want) in [
            ("NEW", open),
            ("PROCESSING", open),
            ("DONE", done),
            ("REJECTED", refused),
            ("ERROR", refused),
        ] {
            set_request_status(pool, idem, status).await;
            let again = ask(&g, SELL, idem).await;
            check(status, &again, want);
            // The same words too, not only the code — but for a refusal's, which says who refused.
            if want == open && open.0 < 400 {
                assert_eq!(again, first, "{idem} over {status}");
            }
        }
        // The register sells on: the next case.
        set_document(pool, idem, "state", "'ACK'").await;
        set_document(pool, idem, "chain_superseded_at", "NULL").await;
        set_document(pool, idem, "offline_fiscal_no", "NULL").await;
        set_request_status(pool, idem, "DONE").await;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ─── the reaper beside a live worker ─────────────────────────────────────────

/// The document moves between the reaper's read (issued offline: its request would be closed DONE) and
/// its write (the drain has taken it to be sent): the request is left alone, no row is written.
///
/// No hook: the move's transaction holds the write lock while the reaper reads what is committed, and
/// the reaper's own transaction waits for it.
#[tokio::test]
async fn the_reaper_writes_nothing_over_a_document_that_moved_under_it() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, SELL, "moves", CASH_SALE).await;
    // Every other open request (the session's BEGIN) is closed first.
    sweep(pool).await;
    set_request_status(pool, "moves", "PROCESSING").await;
    let id = id_of(pool, "moves").await;
    let (was, mark) = (request_row(pool, "moves").await, audit_mark(pool).await);
    let (holds, held) = tokio::sync::oneshot::channel();
    let moving = with_immediate(pool, move |tx| {
        Box::pin(async move {
            fiscal_documents::transition_state(
                tx,
                id,
                DocState::OfflineLocalAck,
                DocState::Sending,
            )
            .await?;
            holds.send(()).expect("the reaper waits");
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            Ok::<_, anyhow::Error>(())
        })
    });
    let reaping = async {
        held.await.expect("the lock is held");
        inbox_reaper::sweep(pool, None).await
    };
    let (moved, swept) = tokio::join!(moving, reaping);
    moved.expect("the move");
    let swept = swept.expect("a sweep");
    assert_eq!(doc_state(pool, "moves").await, "SENDING", "fixture");
    assert_eq!(
        (swept.raced, swept.accepted_converged_done),
        (1, 0),
        "{swept:?}"
    );
    assert_eq!(request_row(pool, "moves").await, was);
    assert_eq!(audit_since(pool, mark).await, vec![], "no reaper row");
}

// ─── a receipt cancelled behind a ruled-out one ──────────────────────────────

/// Three offline sales; the drain delivers the first, the second is refused and ruled "not accepted,
/// cancel the rest". The third, cancelled behind it, is told as failed exactly as the second is — by
/// the repeat of its request and by the question about its key (`ask` compares the two).
#[tokio::test]
async fn a_receipt_cancelled_behind_a_ruled_out_one_is_told_as_failed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    // The reaper's pass, as the service runs it: the requests of issued receipts are closed.
    sweep(pool).await;
    assert_eq!(
        request_row(pool, "offline-sell-3").await.0,
        "DONE",
        "fixture"
    );
    let_the_window_pass(pool).await;
    let ruling = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(pool).await,
        resolution: "not-accepted-offline".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    };
    let command = ruling.command();
    let action = ruling.parse().expect("well formed");
    let said = report(command, &runner(&g).execute(&action, None).await);
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert_eq!(doc_state(pool, "offline-sell-2").await, RMR, "fixture");
    assert_eq!(
        doc_state(pool, "offline-sell-3").await,
        "CANCELLED",
        "fixture"
    );
    assert_eq!(
        request_row(pool, "offline-sell-3").await.0,
        "DONE",
        "fixture"
    );

    assert_failed(&ask(&g, SELL, "offline-sell-2").await);
    assert_failed(&ask(&g, SELL, "offline-sell-3").await);
}

// ─── a refused Z / shift open undone at the start, beside an undecided document ──

/// Yesterday's Z is undecided: the `SENT` probe was told of a check that is not ours.
async fn yesterdays_z_is_undecided(g: &Gateway) {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "open-1", NO_GOODS).await;
    g.tax.last_chk_down(true);
    ask(g, Z, "z-1").await;
    g.tax.last_chk_down(false);
    assert_eq!(doc_state(pool, "z-1").await, "SENT", "fixture");
    g.tax.show_content_as_latest(
        "DPS-SOMEBODY-ELSE",
        &attached_check(b"another program's check"),
    );
    tick_online(g).await;
    assert_eq!(doc_state(pool, "z-1").await, RMR, "fixture");
    assert_eq!(audit_rows(pool, MISMATCH).await.len(), 1, "fixture");
}

/// The tax service refuses the request and the process dies: of all that follows the refusal's own
/// commit nothing is written — neither the undo nor the escalation that stands in for a failed one.
async fn refused_and_died(g: &Gateway, command: &str, key: &str) {
    let pool = g.app.db();
    sqlx::query(
        "CREATE TRIGGER test_died BEFORE INSERT ON audit_log WHEN NEW.event_type IN \
         ('INLINE_Z_REFUSED_SHIFT_REOPENED', 'INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED', \
          'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL') \
         BEGIN SELECT RAISE(ABORT, 'test: the process died'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    g.tax.reject_send_in(0);
    drive(g, CASHIER_A, command, key, NO_GOODS).await;
    sqlx::query("DROP TRIGGER test_died")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(doc_state(pool, key).await, "REJECTED", "fixture");
}

/// Yesterday's Z is undecided; today's shift open is refused by the tax service, and the process
/// dies between that refusal and its undo. The start leaves the register as the write path would
/// have left it: no shift, and the next open is issued. Yesterday's Z goes on waiting.
#[tokio::test]
async fn a_refused_shift_open_is_undone_at_the_start_beside_an_older_undecided_document() {
    let g = gateway(Seam::Closed).await;
    yesterdays_z_is_undecided(&g).await;
    refused_and_died(&g, "SHIFT_OPEN", "open-2").await;
    let pool = g.app.db();
    let never_opened = current(pool).await;
    assert_eq!(row_state(pool, never_opened).await, "OPENING", "fixture");
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture");
    // The check that is not ours was one answer: at the start the tax service names the last
    // document it took, yesterday's Z (otherwise the tip guard blocks the register).
    let yesterdays = server_number(pool, "z-1").await.unwrap();
    g.tax.show_as_latest(&yesterdays);

    let g = g.restart().await;

    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        (row_state(pool, never_opened).await, projection(pool).await),
        ("ERROR".to_string(), ("CLOSED".to_string(), None)),
        "the tax service never opened the shift"
    );
    assert_eq!(
        audit_rows(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED")
            .await
            .len(),
        1
    );
    assert_eq!(doc_state(pool, "z-1").await, RMR, "still a person's");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-3", NO_GOODS).await;
}

/// Yesterday's Z is undecided (the `SENT` probe was told of a check that is not ours); today's Z is
/// refused by the tax service, and the process dies between that refusal and the reopening of the
/// shift. The start leaves the shift as the write path would have left it: open.
#[tokio::test]
async fn a_refused_z_is_undone_at_the_start_beside_an_older_undecided_document() {
    let g = gateway(Seam::Closed).await;
    yesterdays_z_is_undecided(&g).await;

    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-2", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sale-2", CASH_SALE).await;
    let pool = g.app.db();
    let today = current(pool).await;
    refused_and_died(&g, Z, "z-2").await;
    assert_eq!(
        projection(pool).await,
        ("CLOSING".to_string(), Some(today)),
        "fixture"
    );
    assert_eq!(row_state(pool, today).await, "CLOSING", "fixture");
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture");

    let g = g.restart().await;

    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        (row_state(pool, today).await, projection(pool).await),
        ("OPENED".to_string(), ("OPENED".to_string(), Some(today))),
        "the tax service still holds the shift open"
    );
}

// ─── the page over a document the recheck may settle ─────────────────────────

/// The Z waits for a document the recheck may settle: the maintenance page names it with its button,
/// and does not send the person to the administrator over it.
#[tokio::test]
async fn a_document_the_recheck_may_settle_is_not_sent_to_the_administrator() {
    let (g, _) = an_undecided_sale().await;
    let number = server_number(g.app.db(), "waits").await.unwrap();
    let page = maintenance_page(&g).await;
    assert!(page.contains(&format!("Документ № {number} (")), "{page}");
    assert!(page.contains("Перевірити в ДПС ще раз"), "{page}");
    assert!(
        !page.contains(ASK_THE_ADMINISTRATOR),
        "the page sends the person to the administrator: {page}"
    );
}
