//! A sale, a return and service cash in / out are signed only by the cashier who opened the
//! shift (operator decision 2026-12-13).
//!
//! The tax service's TEST server: a sale by another cashier (E9) and a senior cashier's
//! `SERVICE_IN` (E39) in a shift another cashier opened were refused `-2 "there can be only one
//! signatory within a shift"`; only the close may be another signer's (E9b). Offline such a
//! document would be committed locally and refused at the drain (manual reconciliation of the
//! session), so the gateway refuses it itself, pre-acquire and the same online and offline:
//! nothing minted or signed, no local number or offline code consumed, nothing sent or
//! queued, no session BEGIN issued on its account. 1C gets `422 SIGNER_CASHIER_MISMATCH`; the
//! console says it in its own words.
//!
//! Over the console stand (`tests/console_stand`): the ONE production write path, a register
//! with the primary (an ordinary cashier, who opens the shift unless said otherwise), a plain
//! cashier and a senior cashier, a stub tax service that accepts everything.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text, Resp};
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use sqlx::SqlitePool;

const MISMATCH: &str = "SIGNER_CASHIER_MISMATCH";

/// What 1C sends: a `command_type` command named for `cashier`.
fn command(
    command_type: &str,
    cashier: &str,
    key: &str,
    payload: serde_json::Value,
) -> CanonicalCommand {
    serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": key,
        "cashier_id": cashier,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .expect("the 1C wire command")
}

fn no_payload() -> serde_json::Value {
    serde_json::json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}})
}

fn deposit(cashier: &str, key: &str, kop: u64) -> CanonicalCommand {
    let payload = serde_json::json!({"direction": "SALE", "goods": [], "payments": [],
        "totals": {"sale_kopecks": kop, "return_kopecks": 0}});
    command("SERVICE_IN", cashier, key, payload)
}

fn withdrawal(cashier: &str, key: &str, kop: u64) -> CanonicalCommand {
    let payload = serde_json::json!({"direction": "SALE", "goods": [], "payments": [],
        "totals": {"sale_kopecks": 0, "return_kopecks": kop}});
    command("SERVICE_OUT", cashier, key, payload)
}

fn sale(cashier: &str, key: &str) -> CanonicalCommand {
    let payload = serde_json::json!({
        "direction": "SALE",
        "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 2550,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
        "payments": [{"type": "CASH", "amount_kopecks": 2550}],
        "totals": {"sale_kopecks": 2550, "return_kopecks": 0}
    });
    command("SELL", cashier, key, payload)
}

/// A cash return of the same bread, without a reference to the sale.
fn return_of(cashier: &str, key: &str) -> CanonicalCommand {
    let payload = serde_json::json!({
        "direction": "RETURN",
        "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 2550,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
        "payments": [{"type": "CASH", "amount_kopecks": 2550}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 2550}
    });
    command("RETURN", cashier, key, payload)
}

/// The 1C answer: the HTTP status and the error code (`OK` on success), and the document
/// state of a success.
async fn from_1c(s: &Stand, cmd: &CanonicalCommand) -> (u16, String, Option<String>) {
    let resp = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    match resp.body {
        IngressBody::Error(e) => (resp.http_status, e.error_code, None),
        IngressBody::Success(r) => (resp.http_status, "OK".into(), Some(r.document_state)),
        IngressBody::XReport(_) => (resp.http_status, "OK".into(), None),
    }
}

async fn ok(s: &Stand, cmd: &CanonicalCommand) -> String {
    let (status, code, state) = from_1c(s, cmd).await;
    assert_eq!((status, code.as_str()), (200, "OK"), "{cmd:?}");
    state.expect("a document state")
}

async fn scalar(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Everything a refused request must leave untouched.
#[derive(Debug, PartialEq, Eq)]
struct Ledger {
    next_lnd: i64,
    documents: i64,
    files: i64,
    free_codes: i64,
    sent: usize,
}

async fn ledger(s: &Stand) -> Ledger {
    let pool = s.db();
    Ledger {
        next_lnd: scalar(
            pool,
            "SELECT next_lnd FROM node_state WHERE fiscal_number = ?",
        )
        .await,
        documents: scalar(
            pool,
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
        )
        .await,
        files: scalar(
            pool,
            "SELECT COUNT(*) FROM document_files f JOIN fiscal_documents d \
             ON d.document_id = f.document_id WHERE d.fiscal_number = ?",
        )
        .await,
        free_codes: scalar(
            pool,
            "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
        )
        .await,
        sent: s.dps.sent(),
    }
}

/// The inbox status of the request sent under `key`, and how many documents it has.
async fn request(s: &Stand, key: &str) -> (String, i64) {
    let (request_id, status): (Vec<u8>, String) = sqlx::query_as(
        "SELECT request_id, status FROM ingress_inbox \
         WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(FN)
    .bind(key)
    .fetch_one(s.db())
    .await
    .unwrap();
    let documents: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE request_id = ?")
            .bind(&request_id)
            .fetch_one(s.db())
            .await
            .unwrap();
    (status, documents)
}

/// The pre-acquire refusals' audit rows (one per refused request, on its inbox row).
async fn mismatch_audits(s: &Stand) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'SIGNER_CASHIER_MISMATCH' \
         AND entity_type = 'ingress_inbox'",
    )
    .fetch_one(s.db())
    .await
    .unwrap()
}

async fn begins(s: &Stand) -> i64 {
    docs_of(s.db(), "OFFLINE_SESSION_BEGIN").await
}

/// A refusal of service cash by `cashier`: 422 with the signer mismatch's code, the inbox row
/// REJECTED, no document for it, the ledger as it was.
async fn refused(s: &Stand, cmd: &CanonicalCommand) {
    let before = ledger(s).await;
    let (status, code, _) = from_1c(s, cmd).await;
    assert_eq!((status, code.as_str()), (422, MISMATCH), "{cmd:?}");
    assert_eq!(
        request(s, &cmd.idempotency_key).await,
        ("REJECTED".to_string(), 0),
        "refused before anything is minted"
    );
    assert_eq!(ledger(s).await, before, "nothing signed, sent or consumed");
}

/// Online: a senior's and a plain cashier's deposit and withdrawal in the opener's shift are
/// refused; the opener (an ordinary cashier) does both; a refused request sent again is
/// answered from its refusal; the senior still closes the shift with a Z.
#[tokio::test]
async fn online_only_the_opener_moves_service_cash_and_a_senior_still_closes() {
    let s = stand().await;
    ok(&s, &command("SHIFT_OPEN", OPENER, "open", no_payload())).await;
    assert_eq!(ok(&s, &deposit(OPENER, "in-opener", 100_000)).await, "ACK");
    assert_eq!(
        ok(&s, &withdrawal(OPENER, "out-opener", 10_000)).await,
        "ACK"
    );
    let audits = mismatch_audits(&s).await;

    refused(&s, &deposit(SENIOR, "in-senior", 50_000)).await;
    refused(&s, &withdrawal(SENIOR, "out-senior", 20_000)).await;
    refused(&s, &deposit(PLAIN, "in-plain", 50_000)).await;
    refused(&s, &withdrawal(PLAIN, "out-plain", 20_000)).await;
    assert_eq!(mismatch_audits(&s).await, audits + 4, "one audit row each");

    // The same request again: answered from its refusal, nothing new.
    let before = ledger(&s).await;
    let (status, code, _) = from_1c(&s, &deposit(SENIOR, "in-senior", 50_000)).await;
    assert_eq!((status, code.as_str()), (422, "INBOX_REJECTED"));
    assert_eq!(ledger(&s).await, before);
    assert_eq!(request(&s, "in-senior").await, ("REJECTED".to_string(), 0));

    // The close may be another signer's: the senior closes the opener's shift.
    assert_eq!(
        ok(&s, &command("Z_REPORT", SENIOR, "z-senior", no_payload())).await,
        "ACK"
    );
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    let z_signer: String = sqlx::query_scalar(
        "SELECT signed_by_cashier_id FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(z_signer, SENIOR);
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// Offline the same: refused before the session BEGIN and before any offline code is taken —
/// nothing queued for the drain. The opener's own deposit then goes offline as usual.
#[tokio::test]
async fn offline_the_same_refusal_and_nothing_queued() {
    let s = stand().await;
    ok(&s, &command("SHIFT_OPEN", OPENER, "open", no_payload())).await;
    ok(&s, &deposit(OPENER, "in-online", 100_000)).await;
    prro::admin::go_offline(s.db(), FN, "service cash test: network down")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..10).map(|j| format!("SVCCODE{j:03}")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("codes");

    refused(&s, &deposit(SENIOR, "in-senior-off", 50_000)).await;
    refused(&s, &withdrawal(SENIOR, "out-senior-off", 20_000)).await;
    refused(&s, &deposit(PLAIN, "in-plain-off", 50_000)).await;
    assert_eq!(
        begins(&s).await,
        0,
        "no session BEGIN on a refused document's account"
    );

    let (status, code, _) = from_1c(&s, &withdrawal(SENIOR, "out-senior-off", 20_000)).await;
    assert_eq!((status, code.as_str()), (422, "INBOX_REJECTED"));

    let sent = s.dps.sent();
    assert_eq!(
        ok(&s, &deposit(OPENER, "in-opener-off", 30_000)).await,
        "OFFLINE_LOCAL_ACK"
    );
    assert_eq!(
        begins(&s).await,
        1,
        "the opener's document opens the session"
    );
    assert_eq!(s.dps.sent(), sent, "nothing sent while offline");
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// A senior cashier who opened the shift moves its service cash; the register's primary (an
/// ordinary cashier, not the opener this time) may not.
#[tokio::test]
async fn a_senior_opener_moves_the_cash_of_their_own_shift() {
    let s = stand().await;
    ok(
        &s,
        &command("SHIFT_OPEN", SENIOR, "open-senior", no_payload()),
    )
    .await;

    assert_eq!(ok(&s, &deposit(SENIOR, "in-senior", 100_000)).await, "ACK");
    assert_eq!(
        ok(&s, &withdrawal(SENIOR, "out-senior", 10_000)).await,
        "ACK"
    );
    refused(&s, &deposit(OPENER, "in-primary", 50_000)).await;
    refused(&s, &withdrawal(OPENER, "out-primary", 20_000)).await;
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// A sale and a return by another cashier — senior or ordinary — are refused the same way,
/// before anything is minted (until 2026-12-13 a sale was refused only at the send stage, after
/// its document was minted and signed, and offline not at all); the opener sells and returns
/// as before; a refused request sent again is answered from its refusal.
#[tokio::test]
async fn online_a_sale_or_return_by_another_cashier_is_refused_before_anything_is_minted() {
    let s = stand().await;
    ok(&s, &command("SHIFT_OPEN", OPENER, "open", no_payload())).await;
    assert_eq!(ok(&s, &sale(OPENER, "sale-opener")).await, "ACK");
    let audits = mismatch_audits(&s).await;

    for cashier in [SENIOR, PLAIN] {
        refused(&s, &sale(cashier, &format!("sale-{cashier}"))).await;
        refused(&s, &return_of(cashier, &format!("return-{cashier}"))).await;
    }
    assert_eq!(mismatch_audits(&s).await, audits + 4, "one audit row each");

    let before = ledger(&s).await;
    let (status, code, _) = from_1c(&s, &sale(SENIOR, &format!("sale-{SENIOR}"))).await;
    assert_eq!((status, code.as_str()), (422, "INBOX_REJECTED"));
    assert_eq!(ledger(&s).await, before);

    assert_eq!(ok(&s, &return_of(OPENER, "return-opener")).await, "ACK");
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// Offline the same: no BEGIN, no offline code, nothing queued for the drain; the opener's
/// own sale and return then go offline as usual.
#[tokio::test]
async fn offline_a_sale_or_return_by_another_cashier_is_refused_and_nothing_queued() {
    let s = stand().await;
    ok(&s, &command("SHIFT_OPEN", OPENER, "open", no_payload())).await;
    ok(&s, &sale(OPENER, "sale-online")).await;
    prro::admin::go_offline(s.db(), FN, "sale test: network down")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..10).map(|j| format!("SALECODE{j:03}")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("codes");

    for cashier in [SENIOR, PLAIN] {
        refused(&s, &sale(cashier, &format!("sale-off-{cashier}"))).await;
        refused(&s, &return_of(cashier, &format!("return-off-{cashier}"))).await;
    }
    assert_eq!(
        begins(&s).await,
        0,
        "no BEGIN on a refused document's account"
    );
    let (status, code, _) = from_1c(&s, &return_of(PLAIN, &format!("return-off-{PLAIN}"))).await;
    assert_eq!((status, code.as_str()), (422, "INBOX_REJECTED"));

    let sent = s.dps.sent();
    assert_eq!(
        ok(&s, &sale(OPENER, "sale-off-opener")).await,
        "OFFLINE_LOCAL_ACK"
    );
    assert_eq!(
        ok(&s, &return_of(OPENER, "return-off-opener")).await,
        "OFFLINE_LOCAL_ACK"
    );
    assert_eq!(begins(&s).await, 1);
    assert_eq!(s.dps.sent(), sent, "nothing sent while offline");
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

// ── the console ─────────────────────────────────────────────────────────────

async fn console(s: &Stand, cookie: &str) -> Resp {
    let r = send(&s.router, get(&format!("/kasa/{FN}/konsol"), Some(cookie))).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    r
}

async fn submit(
    s: &Stand,
    cookie: &str,
    csrf: &str,
    page: &Resp,
    op: &str,
    cashier: &str,
    extra: &[(&str, &str)],
) -> Resp {
    let key = form_field(&page.body, &konsol(op), "idem");
    let mut form: Vec<(&str, &str)> = vec![
        ("csrf", csrf),
        ("idem", &key),
        ("cashier", cashier),
        ("cashier_pin", "2101"),
    ];
    form.extend_from_slice(extra);
    send(&s.router, post(&konsol(op), Some(cookie), &form)).await
}

const UAH_500: &[(&str, &str)] = &[("amount", "500")];
const UAH_100: &[(&str, &str)] = &[("amount", "100")];
const BREAD: &[(&str, &str)] = &[
    ("name_0", "Хліб"),
    ("code_0", "101"),
    ("price_0", "25,50"),
    ("group_0", "1"),
    ("pay", "1"),
];

/// The console tells a refused deposit, withdrawal and sale in their own words, and its help
/// no longer says a senior cashier may move service cash in another's shift.
#[tokio::test]
async fn the_console_says_who_signs_service_cash() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = console(&s, &cookie).await;
    let help = visible_text(&page.body);
    assert!(
        help.contains(
            "Продає, повертає, проводить службове внесення чи видачу касир, який відкрив зміну. \
             Закрити зміну (Z) може він або старший касир."
        ),
        "{help}"
    );
    assert!(!help.contains("внесення чи видачу може він або старший касир"));

    let r = submit(&s, &cookie, &csrf, &page, "vidkryty-zminu", OPENER, &[]).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let r = submit(&s, &cookie, &csrf, &r, "vnesennia", OPENER, UAH_500).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let before = ledger(&s).await;

    let r = submit(&s, &cookie, &csrf, &r, "vnesennia", SENIOR, UAH_100).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains(
        "Внесення не проведено: у зміні підписує лише касир, що її відкрив \
         (код SIGNER_CASHIER_MISMATCH)."
    ));
    let r = submit(&s, &cookie, &csrf, &r, "vydacha", SENIOR, UAH_100).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains(
        "Видачу не проведено: у зміні підписує лише касир, що її відкрив \
         (код SIGNER_CASHIER_MISMATCH)."
    ));
    let r = submit(&s, &cookie, &csrf, &r, "prodazh", PLAIN, BREAD).await;
    assert_eq!(r.status.as_u16(), 422, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains(
        "Продаж не проведено: у зміні підписує лише касир, що її відкрив \
         (код SIGNER_CASHIER_MISMATCH)."
    ));
    assert_eq!(
        ledger(&s).await,
        before,
        "the console's refusals write nothing"
    );
}
