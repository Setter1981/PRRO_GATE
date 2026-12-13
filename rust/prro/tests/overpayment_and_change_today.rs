//! Overpayment, change and mixed payments, end to end through the real ingress router
//! (`runtime::ingress::server::router`) over the console stand: the one production write path,
//! real migrated databases, a stub tax service that accepts everything (nothing contacts a
//! real server).
//!
//! The rule (as the reference program's, `StringXML.cs:862-879`): a SALE paid above what is
//! owed gives the excess as change, in cash only, from its largest cash leg — that leg is signed
//! with what was handed over (`<M SM>`) and the change (`<M RM>`), the drawer, the X and the Z
//! count it net, the paper and every reprint show «РЕШТА», the answer states `change_kopecks`.
//! Change that cannot come out of cash is refused (`CHANGE_EXCEEDS_CASH`); a RETURN pays back
//! exactly its total (`RETURN_PAYMENTS_MISMATCH`). Both refusals are pre-inbox: no inbox row,
//! no document.
//!
//! Most cases are one receipt for ONE good of 100.00 (group 1). Every scenario ends with
//! `db::invariant_scan` clean. The two `exact_*` tests pin behaviour that was right before the
//! change rule existed and is unchanged by it.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::Utc;
use chrono_tz::Europe::Kiev;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::{DriverId, ShiftId};
use prro::db::repositories::payment_methods::{self, NewPaymentMethod};
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use serde_json::{json, Value};
use tower::ServiceExt;

// ── the stand's ingress listener ────────────────────────────────────────────

/// The register's REST listener router, wired as the supervisor wires it.
fn ingress(s: &Stand) -> Router {
    router(IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: s.write_path.clone(),
        key_valid_to: None,
        registry: None,
    })
}

async fn call(r: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).expect("a JSON answer"),
    )
}

/// `POST /v1/ingress/webcheck<query>` with `cmd`: the status and the parsed answer.
async fn post_raw(r: &Router, query: &str, cmd: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/ingress/webcheck{query}"))
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    call(r, req).await
}

/// [`post_raw`]; the command must be accepted.
async fn post_ok(r: &Router, query: &str, cmd: &Value) -> Value {
    let (status, v) = post_raw(r, query, cmd).await;
    assert_eq!(status, StatusCode::OK, "expected accepted: {cmd} -> {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

/// `GET <uri>` (the reprint route).
async fn get(r: &Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    call(r, req).await
}

// ── commands ────────────────────────────────────────────────────────────────

fn command(command_type: &str, idem: &str, payload: Value) -> Value {
    json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    })
}

fn totals_only(sale: u64, ret: u64) -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": sale, "return_kopecks": ret}})
}

fn open() -> Value {
    command("SHIFT_OPEN", "open", totals_only(0, 0))
}

/// Cash put into the drawer before a return (a return pays cash out of the drawer).
fn service_in(kop: u64) -> Value {
    command("SERVICE_IN", "svc", totals_only(kop, 0))
}

fn service_out(idem: &str, kop: u64) -> Value {
    command("SERVICE_OUT", idem, totals_only(0, kop))
}

/// A receipt (`SELL` or `RETURN`) for one good of `price` kopecks in group 1, the line's
/// `discount` (or `null`), declared total `total`, paid by `payments`.
fn receipt_of(
    command_type: &str,
    idem: &str,
    price: u64,
    discount: Value,
    total: u64,
    payments: Value,
) -> Value {
    let (direction, totals) = match command_type {
        "SELL" => ("SALE", json!({"sale_kopecks": total, "return_kopecks": 0})),
        "RETURN" => (
            "RETURN",
            json!({"sale_kopecks": 0, "return_kopecks": total}),
        ),
        other => panic!("not a receipt: {other}"),
    };
    command(
        command_type,
        idem,
        json!({
            "direction": direction,
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": price,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
                       "discount": discount}],
            "payments": payments,
            "totals": totals,
        }),
    )
}

/// A receipt for one good of 100.00, declared total 100.00, paid by `payments`.
fn receipt(command_type: &str, idem: &str, payments: Value) -> Value {
    receipt_of(command_type, idem, 10000, Value::Null, 10000, payments)
}

/// Form 1 «Готівка» (cash).
fn cash(kop: u64) -> Value {
    json!({"type": "CASH", "amount_kopecks": kop})
}

/// Form 2 «Картка» (non-cash).
fn card(kop: u64) -> Value {
    json!({"type": "CASHLESS_1", "amount_kopecks": kop})
}

/// Form 3 «Кредит» (non-cash, another form).
fn credit(kop: u64) -> Value {
    json!({"type": "CASHLESS_2", "amount_kopecks": kop})
}

/// Any form of the register by its number.
fn form(index: u32, kop: u64) -> Value {
    json!({"type": "FORM", "form_index": index, "amount_kopecks": kop})
}

// ── what was signed, counted and printed — read independently of the builders ─

/// The attributes of every `<tag …>` element of `xml`, in document order.
fn elements(xml: &str, tag: &str) -> Vec<BTreeMap<String, String>> {
    let open = format!("<{tag} ");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        let after = &rest[at + open.len()..];
        let end = after.find('>').expect("the element's end");
        let mut attrs = BTreeMap::new();
        let mut text = after[..end].trim();
        while !text.is_empty() {
            let eq = text.find("=\"").expect("attr=\"value\"");
            let key = text[..eq].trim().to_string();
            let value = &text[eq + 2..];
            let close = value.find('"').expect("the value's closing quote");
            attrs.insert(key, value[..close].to_string());
            text = value[close + 1..].trim_start();
        }
        out.push(attrs);
        rest = &after[end..];
    }
    out
}

/// An expected element: its attributes as `(name, value)` pairs.
fn el(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The document's signed XML (`document_files`, `PAYLOAD_XML`), as text.
async fn stored_xml(s: &Stand, document_id: &str) -> String {
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT content FROM document_files WHERE lower(hex(document_id)) = ? \
         AND kind = 'PAYLOAD_XML'",
    )
    .bind(document_id)
    .fetch_one(s.db())
    .await
    .expect("the document's XML");
    prro::xml::cp1251::decode(&bytes).expect("cp1251 text")
}

/// The drawer: the open shift's cash on hand (the X report's `cash_on_hand_kop`).
async fn drawer(s: &Stand) -> i64 {
    prro::services::cash_ledger::cash_on_hand_for_fn(s.db(), FN)
        .await
        .expect("cash on hand")
}

/// The print block's lines, each with its runs of spaces collapsed to one.
fn print_lines(answer: &Value) -> Vec<String> {
    answer["print"]["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("a print block: {answer}"))
        .iter()
        .map(|l| {
            l.as_str()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn is_separator(line: &str) -> bool {
    !line.is_empty() && line.chars().all(|c| c == '-')
}

/// The printed payment block: the lines between the two separators above `СУМА`.
fn printed_payments(answer: &Value) -> Vec<String> {
    let lines = print_lines(answer);
    let total = lines
        .iter()
        .position(|l| l.starts_with("СУМА "))
        .expect("a СУМА line");
    assert!(is_separator(&lines[total - 1]), "{lines:#?}");
    let start = lines[..total - 1]
        .iter()
        .rposition(|l| is_separator(l))
        .expect("a separator above the payments")
        + 1;
    lines[start..total - 1].to_vec()
}

/// The printed money lines from `СУМА` to the number line, tax rows left out: `СУМА`,
/// `ЗАОКРУГЛЕННЯ`, `ДО СПЛАТИ`, `РЕШТА` — whichever the receipt carries.
fn printed_totals(answer: &Value) -> Vec<String> {
    let lines = print_lines(answer);
    let from = lines
        .iter()
        .position(|l| l.starts_with("СУМА "))
        .expect("a СУМА line");
    let to = lines
        .iter()
        .position(|l| l.starts_with("ЧЕК №"))
        .expect("the number line");
    lines[from..to]
        .iter()
        .filter(|l| {
            ["СУМА ", "ЗАОКРУГЛЕННЯ ", "ДО СПЛАТИ ", "РЕШТА "]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .cloned()
        .collect()
}

/// One issued receipt as the ledger, the drawer and the paper see it.
struct Issued {
    answer: Value,
    /// The `<M>` rows of the signed XML, without `N` (the row's ordinal).
    rows: Vec<BTreeMap<String, String>>,
    /// `<E SM>` — the receipt's total as signed.
    total: String,
    /// What the receipt moved the drawer by.
    drawer_delta: i64,
    printed_payments: Vec<String>,
    printed_totals: Vec<String>,
}

impl Issued {
    fn document_id(&self) -> &str {
        self.answer["document_id"].as_str().unwrap()
    }
}

async fn issue(s: &Stand, r: &Router, cmd: &Value) -> Issued {
    let before = drawer(s).await;
    let answer = post_ok(r, "?print=1&width=40", cmd).await;
    assert!(answer["print"].is_object(), "printable: {answer}");
    let xml = stored_xml(s, answer["document_id"].as_str().unwrap()).await;
    let rows = elements(&xml, "M")
        .into_iter()
        .map(|mut m| {
            m.remove("N");
            m
        })
        .collect();
    let e = elements(&xml, "E");
    assert_eq!(e.len(), 1, "{xml}");
    Issued {
        total: e[0]["SM"].clone(),
        drawer_delta: drawer(s).await - before,
        printed_payments: printed_payments(&answer),
        printed_totals: printed_totals(&answer),
        rows,
        answer,
    }
}

async fn assert_clean(s: &Stand) {
    let violations = prro::db::invariant_scan::scan(s.db())
        .await
        .expect("the scan runs");
    assert!(
        violations.is_empty(),
        "invariant_scan is clean: {violations:#?}"
    );
}

async fn count_all(s: &Stand, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(s.db())
        .await
        .unwrap()
}

/// `cmd` is refused with `code` (HTTP 422) before the inbox: no inbox row for its
/// idempotency key, no document, the ledger still scans clean.
async fn refused(s: &Stand, r: &Router, cmd: &Value, code: &str) {
    let docs = count_all(s, "fiscal_documents").await;
    let inbox = count_all(s, "ingress_inbox").await;
    let (status, v) = post_raw(r, "", cmd).await;
    assert_eq!(
        (status, v["error_code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(code)),
        "{v}"
    );
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(count_all(s, "ingress_inbox").await, inbox, "no inbox row");
    assert_eq!(count_all(s, "fiscal_documents").await, docs, "no document");
    assert_clean(s).await;
}

/// The shift's Z as signed, and the closed shift's cash.
struct ZSeen {
    /// The Z's `<M>` rows: per payment form, `SMI` sales / `SMO` returns.
    rows: Vec<BTreeMap<String, String>>,
    /// Σ `<TXS SMI>` — the sales turnover (from the goods).
    turnover_in: i64,
    /// Σ `<TXS SMO>` — the returns turnover (from the goods).
    turnover_out: i64,
    /// The closed shift's cash (`shifts.cash_balance_kop`).
    closing_cash: i64,
}

impl ZSeen {
    /// Σ of one column (`SMI` / `SMO`) over the payment-form rows.
    fn forms(&self, column: &str) -> i64 {
        self.rows
            .iter()
            .map(|m| m[column].parse::<i64>().expect("a number"))
            .sum()
    }
}

/// Close the shift with a Z; then the ledger must still scan clean.
async fn close_shift(s: &Stand, r: &Router) -> ZSeen {
    let z = post_ok(r, "?print=1", &command("Z_REPORT", "z", totals_only(0, 0))).await;
    let xml = z["report_xml"].as_str().expect("report_xml").to_string();
    let txs = elements(&xml, "TXS");
    let sum = |column: &str| -> i64 {
        txs.iter()
            .map(|t| t[column].parse::<i64>().expect("a number"))
            .sum()
    };
    let closing_cash: i64 = sqlx::query_scalar(
        "SELECT cash_balance_kop FROM shifts WHERE fiscal_number = ? AND state = 'CLOSED'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .expect("the closed shift");
    assert_clean(s).await;
    ZSeen {
        rows: elements(&xml, "M"),
        turnover_in: sum("SMI"),
        turnover_out: sum("SMO"),
        closing_cash,
    }
}

/// A fresh register with its shift open.
async fn opened() -> (Stand, Router) {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post_ok(&r, "", &open()).await;
    (s, r)
}

/// The open shift's id.
async fn open_shift_id(s: &Stand) -> ShiftId {
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT current_shift_id FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(s.db())
            .await
            .expect("an open shift");
    ShiftId::from_bytes(bytes.try_into().expect("16 bytes"))
}

/// The tax service is unreachable: offline codes in stock, the register goes offline.
async fn go_offline_with_codes(s: &Stand) {
    let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// The link is back: the probe (→ GOING_ONLINE), then drain ticks until ONLINE (at most 3).
async fn link_returns_and_drain(s: &Stand) {
    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    return_online_probe::run_tick_for_fn(s.db(), b.dps.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    for tick in 0..3 {
        s.app
            .drain_offline_backlog_scheduled(FN, &view)
            .await
            .unwrap_or_else(|e| panic!("drain tick {tick}: {e:?}"));
        if count(
            s.db(),
            "SELECT COUNT(*) FROM node_state WHERE mode = 'ONLINE' AND fiscal_number = ?",
        )
        .await
            == 1
        {
            return;
        }
    }
    panic!("the drain did not bring the register back ONLINE");
}

// ── an exact receipt is what it was ─────────────────────────────────────────

/// The converted payload of an exact receipt (no change) as `main` produced it before change
/// existed — the bytes and the hash the idempotency check and the signer see.
const EXACT_PAYLOAD: &str = r#"{"items":[{"code":"101","name":"Товар","price_kop":10000,"quantity_thousandths":1000,"sum_kop":10000,"tax_group_1":1}],"payments":[{"name":"Готівка","sum_kop":4000,"type_code":"0"},{"name":"Картка","sum_kop":6000,"type_code":"1"}]}"#;

/// An exact receipt converts to the very bytes it converted to before change existed: no `rm`
/// key, the same payload hash (an exact replay across the upgrade is not a conflict).
#[tokio::test]
async fn an_exact_receipt_converts_to_the_bytes_it_converted_to_before_change_existed() {
    let (s, r) = opened().await;
    post_ok(
        &r,
        "",
        &receipt("SELL", "sale", json!([cash(4000), card(6000)])),
    )
    .await;
    let (payload, hash): (String, Vec<u8>) = sqlx::query_as(
        "SELECT payload_json, payload_sha256_canonical FROM ingress_inbox \
         WHERE idempotency_key = 'sale'",
    )
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(payload, EXACT_PAYLOAD);
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let expected: String = {
        use sha2::Digest;
        sha2::Sha256::digest(EXACT_PAYLOAD.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    assert_eq!(hex, expected);
    let stored: String =
        sqlx::query_scalar("SELECT payload_json FROM fiscal_documents WHERE doc_type = 'SELL'")
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(stored, EXACT_PAYLOAD);
    assert_clean(&s).await;
}

// ── 1. receipt 100.00, one non-cash payment 120.00 ──────────────────────────

/// A non-cash payment gives no change: a card alone above the total is refused before the
/// inbox (the reference program's err 64).
#[tokio::test]
async fn noncash_120_for_a_100_receipt_is_refused_as_change_exceeds_cash() {
    let (s, r) = opened().await;
    refused(
        &s,
        &r,
        &receipt("SELL", "sale", json!([card(12000)])),
        "CHANGE_EXCEEDS_CASH",
    )
    .await;
    // Two non-cash forms above the total: no cash leg either.
    refused(
        &s,
        &r,
        &receipt("SELL", "sale-2", json!([card(6000), credit(6000)])),
        "CHANGE_EXCEEDS_CASH",
    )
    .await;
}

// ── 2. receipt 100.00, cash 40.00 + non-cash 70.00 ──────────────────────────

/// Non-cash covers 70.00, so 30.00 is owed in cash: 40.00 handed over is 30.00 kept and
/// 10.00 change. The cash row carries `SM=4000 RM=1000`, the drawer gains 30.00, the paper
/// shows «РЕШТА 10.00», the Z's forms add up to its turnover.
#[tokio::test]
async fn cash_40_plus_noncash_70_for_a_100_receipt_gives_10_change_from_the_cash() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", json!([cash(4000), card(7000)])),
    )
    .await;

    assert_eq!(got.answer["sale_total_kopecks"], 10000);
    assert_eq!(got.answer["change_kopecks"], 1000);
    assert_eq!(
        got.rows,
        vec![
            el(&[
                ("NM", "Готівка"),
                ("RM", "1000"),
                ("SM", "4000"),
                ("T", "0")
            ]),
            el(&[("NM", "Картка"), ("SM", "7000"), ("T", "1")]),
        ]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 3000);
    assert_eq!(
        got.printed_payments,
        ["ГОТІВКА 40.00 грн", "БЕЗГОТІВКОВА 70.00 грн", "Картка"]
    );
    assert_eq!(
        got.printed_totals,
        ["СУМА 100.00 грн", "ДО СПЛАТИ 100.00 грн", "РЕШТА 10.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![
            el(&[("NM", "Готівка"), ("SMI", "3000"), ("SMO", "0"), ("T", "0")]),
            el(&[("NM", "Картка"), ("SMI", "7000"), ("SMO", "0"), ("T", "1")]),
        ]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
    assert_eq!(z.closing_cash, 3000);
}

// ── 3. receipt 100.00, cash 200.00 ──────────────────────────────────────────

/// The everyday "customer gives a bigger note": 200.00 handed over is 100.00 kept and 100.00
/// change — the full chain.
#[tokio::test]
async fn cash_200_for_a_100_receipt_gives_100_change_full_chain() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &receipt("SELL", "sale", json!([cash(20000)]))).await;

    assert_eq!(got.answer["sale_total_kopecks"], 10000);
    assert_eq!(got.answer["change_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("RM", "10000"),
            ("SM", "20000"),
            ("T", "0")
        ])]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 10000);
    assert_eq!(got.printed_payments, ["ГОТІВКА 200.00 грн"]);
    assert_eq!(
        got.printed_totals,
        [
            "СУМА 100.00 грн",
            "ДО СПЛАТИ 100.00 грн",
            "РЕШТА 100.00 грн"
        ]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "10000"),
            ("SMO", "0"),
            ("T", "0")
        ])]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
    assert_eq!(z.closing_cash, 10000);
}

// ── 4. receipt 100.00, cash 40.00 + non-cash 60.00 (exact) ──────────────────

/// Believed RIGHT — must survive the fix unchanged: the full chain of an exact mixed payment.
/// Two payment rows in the signed XML, the drawer +40.00, two payment lines on paper, the Z
/// with both forms adding up to its turnover of 100.00.
#[tokio::test]
async fn exact_cash_40_plus_noncash_60_for_a_100_receipt_full_chain() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", json!([cash(4000), card(6000)])),
    )
    .await;

    assert_eq!(got.answer["sale_total_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![
            el(&[("NM", "Готівка"), ("SM", "4000"), ("T", "0")]),
            el(&[("NM", "Картка"), ("SM", "6000"), ("T", "1")]),
        ]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 4000);
    assert_eq!(
        got.printed_payments,
        ["ГОТІВКА 40.00 грн", "БЕЗГОТІВКОВА 60.00 грн", "Картка"]
    );
    assert_eq!(
        got.printed_totals,
        ["СУМА 100.00 грн", "ДО СПЛАТИ 100.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![
            el(&[("NM", "Готівка"), ("SMI", "4000"), ("SMO", "0"), ("T", "0")]),
            el(&[("NM", "Картка"), ("SMI", "6000"), ("SMO", "0"), ("T", "1")]),
        ]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
    assert_eq!(z.closing_cash, 4000);
}

// ── 5. receipt 100.00, non-cash 60.00 + another non-cash form 40.00 ─────────

/// Believed RIGHT — must survive the fix unchanged: two non-cash forms, exact. Two `T="1"`
/// rows, nothing in the drawer, each form on paper under its own name, two Z rows.
#[tokio::test]
async fn exact_two_noncash_forms_60_plus_40_for_a_100_receipt_full_chain() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", json!([card(6000), credit(4000)])),
    )
    .await;

    assert_eq!(
        got.rows,
        vec![
            el(&[("NM", "Картка"), ("SM", "6000"), ("T", "1")]),
            el(&[("NM", "Кредит"), ("SM", "4000"), ("T", "1")]),
        ]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 0);
    assert_eq!(
        got.printed_payments,
        [
            "БЕЗГОТІВКОВА 60.00 грн",
            "Картка",
            "БЕЗГОТІВКОВА 40.00 грн",
            "Кредит"
        ]
    );
    assert_eq!(
        got.printed_totals,
        ["СУМА 100.00 грн", "ДО СПЛАТИ 100.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![
            el(&[("NM", "Картка"), ("SMI", "6000"), ("SMO", "0"), ("T", "1")]),
            el(&[("NM", "Кредит"), ("SMI", "4000"), ("SMO", "0"), ("T", "1")]),
        ]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
    assert_eq!(z.closing_cash, 0);
}

// ── 6. RETURN 100.00 paid back with more / less than 100.00 ─────────────────

/// A refund gives no change: 120.00 paid back on a return of 100.00 is refused before the
/// inbox, and the drawer is untouched.
#[tokio::test]
async fn a_return_of_100_paid_back_120_is_refused() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;
    refused(
        &s,
        &r,
        &receipt("RETURN", "ret", json!([cash(12000)])),
        "RETURN_PAYMENTS_MISMATCH",
    )
    .await;
    // A non-cash form above the total too.
    refused(
        &s,
        &r,
        &receipt("RETURN", "ret-2", json!([cash(4000), card(7000)])),
        "RETURN_PAYMENTS_MISMATCH",
    )
    .await;
    assert_eq!(drawer(&s).await, 50000);
}

/// 80.00 paid back on a return of 100.00 is refused; exactly 100.00 is accepted.
#[tokio::test]
async fn a_return_of_100_paid_back_80_is_refused_and_exactly_100_is_accepted() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;
    refused(
        &s,
        &r,
        &receipt("RETURN", "ret", json!([cash(8000)])),
        "RETURN_PAYMENTS_MISMATCH",
    )
    .await;

    let got = issue(&s, &r, &receipt("RETURN", "ret-ok", json!([cash(10000)]))).await;
    assert_eq!(got.answer["return_total_kopecks"], 10000);
    assert!(got.answer.get("change_kopecks").is_none(), "{}", got.answer);
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "10000"), ("T", "0")])]
    );
    assert_eq!(got.drawer_delta, -10000);
    assert_eq!(got.printed_totals, ["СУМА 100.00 грн"]);

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "0"),
            ("SMO", "10000"),
            ("T", "0")
        ])]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (0, 10000));
    assert_eq!(z.closing_cash, 50000 - 10000);
}

// ── the rule's arms and edges ───────────────────────────────────────────────

/// The change equal to the cash leg is given (the cash nets to zero); one kopeck more is
/// refused.
#[tokio::test]
async fn change_equal_to_the_cash_leg_is_given_and_one_kopeck_more_is_refused() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "equal", json!([cash(4000), card(10000)])),
    )
    .await;
    assert_eq!(
        got.rows,
        vec![
            el(&[
                ("NM", "Готівка"),
                ("RM", "4000"),
                ("SM", "4000"),
                ("T", "0")
            ]),
            el(&[("NM", "Картка"), ("SM", "10000"), ("T", "1")]),
        ]
    );
    assert_eq!(got.drawer_delta, 0);

    refused(
        &s,
        &r,
        &receipt("SELL", "over", json!([cash(4000), card(10001)])),
        "CHANGE_EXCEEDS_CASH",
    )
    .await;
}

/// A cash leg that was all change settles nothing: the drawer does not move and the Z has
/// no row for its form.
#[tokio::test]
async fn a_cash_leg_that_was_all_change_makes_no_z_row() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", json!([card(10000), cash(500)])),
    )
    .await;
    assert_eq!(got.drawer_delta, 0);
    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Картка"),
            ("SMI", "10000"),
            ("SMO", "0"),
            ("T", "1")
        ])]
    );
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
    assert_eq!(z.closing_cash, 0);
}

/// Two cash-class legs: the change comes from the larger one; on a tie, from the earlier.
#[tokio::test]
async fn change_comes_from_the_largest_cash_leg_and_the_earliest_on_a_tie() {
    let (s, r) = opened().await;
    payment_methods::insert(
        s.app.db_secure(),
        &NewPaymentMethod {
            fn_id: FN.into(),
            pay_index: 5,
            name: "Готівка 2".into(),
            iscash: true,
        },
    )
    .await
    .expect("a second cash form");

    let larger = issue(
        &s,
        &r,
        &receipt("SELL", "larger", json!([cash(3000), form(5, 9000)])),
    )
    .await;
    assert_eq!(
        larger.rows,
        vec![
            el(&[("NM", "Готівка"), ("SM", "3000"), ("T", "0")]),
            el(&[
                ("NM", "Готівка 2"),
                ("RM", "2000"),
                ("SM", "9000"),
                ("T", "0")
            ]),
        ]
    );
    let tie = issue(
        &s,
        &r,
        &receipt("SELL", "tie", json!([cash(6000), form(5, 6000)])),
    )
    .await;
    assert_eq!(
        tie.rows,
        vec![
            el(&[
                ("NM", "Готівка"),
                ("RM", "2000"),
                ("SM", "6000"),
                ("T", "0")
            ]),
            el(&[("NM", "Готівка 2"), ("SM", "6000"), ("T", "0")]),
        ]
    );
    assert_eq!(larger.drawer_delta + tie.drawer_delta, 20000);

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![
            el(&[("NM", "Готівка"), ("SMI", "7000"), ("SMO", "0"), ("T", "0")]),
            el(&[
                ("NM", "Готівка 2"),
                ("SMI", "13000"),
                ("SMO", "0"),
                ("T", "0")
            ]),
        ]
    );
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
}

/// The drawer counts the cash kept, and so do the cash guards: after a sale of 100.00 paid
/// with 200.00 the drawer holds 100.00 — under the write lease (the in-lease re-check's
/// aggregate) and at ingress — so a service-out of 150.00 is refused and one of 100.00 is not.
#[tokio::test]
async fn the_drawer_and_the_cash_guards_count_cash_net_of_change() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &receipt("SELL", "sale", json!([cash(20000)]))).await;

    let shift = open_shift_id(&s).await;
    let in_lease = prro::db::tx::with_immediate(s.db(), move |tx| {
        Box::pin(async move {
            let (sell, _ret, _svc_in, _svc_out, _epz) =
                prro::services::cash_ledger::aggregate_shift_cash_tx(tx, FN, shift).await?;
            Ok(sell)
        })
    })
    .await
    .unwrap();
    assert_eq!(in_lease, 10000, "in-lease: cash sales net of change");
    assert_eq!(got.drawer_delta, 10000);

    refused(&s, &r, &service_out("out-150", 15000), "CASH_INSUFFICIENT").await;
    post_ok(&r, "", &service_out("out-100", 10000)).await;
    assert_eq!(drawer(&s).await, 0);
    assert_clean(&s).await;
}

/// The X and the Z count the cash form net of the change, so the Z's forms add up to its
/// turnover; the period report (built from the stored Z) says the same.
#[tokio::test]
async fn the_x_the_z_and_the_period_report_count_cash_net_of_change() {
    let (s, r) = opened().await;
    issue(&s, &r, &receipt("SELL", "sale", json!([cash(20000)]))).await;

    let x = post_ok(&r, "", &command("X_REPORT", "x", totals_only(0, 0))).await;
    assert_eq!(
        x["turnover"]["payments"],
        json!([{"name": "Готівка", "sum_in_kop": 10000, "sum_out_kop": 0, "type_code": "0"}])
    );
    assert_eq!(x["cash_on_hand_kop"], 10000);

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "10000"),
            ("SMO", "0"),
            ("T", "0")
        ])]
    );
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");

    let today = Utc::now()
        .with_timezone(&Kiev)
        .format("%Y-%m-%d")
        .to_string();
    let (st, period) = get(
        &r,
        &format!("/v1/print/{FN}?period_from={today}&period_to={today}&width=40"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{period}");
    let lines = print_lines(&period);
    for line in ["ГОТІВКА 100.00", "Готівка 100.00", "ОБІГ 100.00"] {
        assert!(lines.iter().any(|l| l == line), "{line}: {lines:#?}");
    }
    assert!(!lines.iter().any(|l| l.contains("200.00")), "{lines:#?}");
}

/// «РЕШТА» on the receipt in the answer and on a reprint, under the line of what was handed
/// over.
#[tokio::test]
async fn the_receipt_and_its_reprint_show_the_change() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &receipt("SELL", "sale", json!([cash(20000)]))).await;
    assert_eq!(
        got.printed_totals,
        [
            "СУМА 100.00 грн",
            "ДО СПЛАТИ 100.00 грн",
            "РЕШТА 100.00 грн"
        ]
    );
    assert_eq!(got.printed_payments, ["ГОТІВКА 200.00 грн"]);

    let (st, again) = get(
        &r,
        &format!("/v1/print/{FN}?doc={}&width=40", got.document_id()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(
        again["print"], got.answer["print"],
        "the reprint is the same"
    );
    let (_, last) = get(&r, &format!("/v1/print/{FN}?last=1&width=40")).await;
    assert_eq!(printed_totals(&last), got.printed_totals);
    assert_clean(&s).await;
}

/// The answer states the change; a replay states it alike; an exact sale's answer has no
/// such field.
#[tokio::test]
async fn the_answer_states_the_change_and_a_replay_the_same() {
    let (s, r) = opened().await;
    let cmd = receipt("SELL", "sale", json!([cash(20000)]));
    let got = issue(&s, &r, &cmd).await;
    assert_eq!(got.answer["change_kopecks"], 10000);
    let replay = post_ok(&r, "?print=1&width=40", &cmd).await;
    assert_eq!(replay, got.answer, "an idempotent replay answers the same");
    assert_eq!(
        count_all(&s, "fiscal_documents").await,
        2,
        "open + one sale"
    );

    let exact = post_ok(&r, "", &receipt("SELL", "exact", json!([cash(10000)]))).await;
    assert!(exact.get("change_kopecks").is_none(), "{exact}");
    assert_clean(&s).await;
}

/// The cash limit is on the cash settled: 50 000.00 handed over for 49 999.99 is accepted
/// (0.01 change); 50 010.00 handed over for 50 000.00 is refused (50 000.00 settled).
#[tokio::test]
async fn the_cash_cap_is_on_the_cash_settled_not_on_the_banknote() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt_of(
            "SELL",
            "at-cap",
            4_999_999,
            Value::Null,
            4_999_999,
            json!([cash(5_000_000)]),
        ),
    )
    .await;
    assert_eq!(
        got.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("RM", "1"),
            ("SM", "5000000"),
            ("T", "0")
        ])]
    );
    refused(
        &s,
        &r,
        &receipt_of(
            "SELL",
            "over-cap",
            5_000_000,
            Value::Null,
            5_000_000,
            json!([cash(5_001_000)]),
        ),
        "CASH_CAP_EXCEEDED",
    )
    .await;
}

/// What is owed is the goods after their discounts: 100.00 less 10.00 paid with 100.00 cash
/// gives 10.00 change.
#[tokio::test]
async fn a_discounted_sale_gives_change_against_what_is_owed_after_the_discount() {
    let (s, r) = opened().await;
    let discount = json!({"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 1000});
    let got = issue(
        &s,
        &r,
        &receipt_of("SELL", "sale", 10000, discount, 9000, json!([cash(10000)])),
    )
    .await;
    assert_eq!(got.answer["change_kopecks"], 1000);
    assert_eq!(
        got.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("RM", "1000"),
            ("SM", "10000"),
            ("T", "0")
        ])]
    );
    assert_eq!(got.total, "9000");
    assert_eq!(got.drawer_delta, 9000);
    assert_eq!(
        got.printed_totals,
        ["СУМА 90.00 грн", "ДО СПЛАТИ 90.00 грн", "РЕШТА 10.00 грн"]
    );
    let z = close_shift(&s, &r).await;
    assert_eq!(z.forms("SMI"), 9000);
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
}

/// Offline, the change is carried the same way, and the drain sends the signed document
/// unchanged.
#[tokio::test]
async fn an_offline_sale_with_change_carries_it_and_drains_unchanged() {
    let (s, r) = opened().await;
    go_offline_with_codes(&s).await;
    let got = issue(&s, &r, &receipt("SELL", "sale", json!([cash(20000)]))).await;
    assert_eq!(got.answer["issued_offline"], true, "{}", got.answer);
    assert_eq!(got.answer["change_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("RM", "10000"),
            ("SM", "20000"),
            ("T", "0")
        ])]
    );
    assert_eq!(got.drawer_delta, 10000);
    assert_eq!(
        got.printed_totals,
        [
            "СУМА 100.00 грн",
            "ДО СПЛАТИ 100.00 грн",
            "РЕШТА 100.00 грн"
        ]
    );
    let signed = stored_xml(&s, got.document_id()).await;

    link_returns_and_drain(&s).await;
    assert_eq!(
        stored_xml(&s, got.document_id()).await,
        signed,
        "drained unchanged"
    );
    let state: String =
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE lower(hex(document_id)) = ?")
            .bind(got.document_id())
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(state, "ACK");

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "10000"),
            ("SMO", "0"),
            ("T", "0")
        ])]
    );
    assert_eq!(z.closing_cash, 10000);
}
