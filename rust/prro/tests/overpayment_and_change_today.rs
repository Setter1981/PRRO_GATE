//! Overpayment, change and mixed payments — the behaviour of TODAY, pinned through the real
//! ingress router (`runtime::ingress::server::router`) over the console stand: the one
//! production write path, real migrated databases, a stub tax service that accepts everything
//! (nothing contacts a real server).
//!
//! Every case is one receipt for ONE good of 100.00 (group 1), and states: accepted or refused;
//! the payment rows `<M>` and the total `<E SM>` of the signed XML; what the cash-on-hand ledger
//! (`services::cash_ledger`) moves by; the printed receipt's payment block and its total lines;
//! the shift's Z (`<M SMI/SMO>` per payment form, `<TXS SMI/SMO>` turnover, the closing cash);
//! and that `db::invariant_scan` stays clean.
//!
//! Tests named `today_…` pin a behaviour believed WRONG — a payment larger than what is owed is
//! signed, counted in the drawer and reported on the Z at face value, so the Z's payment forms
//! no longer add up to its turnover, and there is no change (`RM`, «РЕШТА») anywhere; a return
//! whose payments differ from its total is accepted. They are TO BE FLIPPED BY THE FIX
//! (`fix/overpayment-and-change`). The tests without the prefix pin behaviour believed right
//! (an exact mixed payment, two non-cash forms) and must stay as they are.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::server::{router, IngressState};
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

/// `POST /v1/ingress/webcheck<query>` with `cmd`: the status and the parsed answer.
async fn post_raw(r: &Router, query: &str, cmd: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/ingress/webcheck{query}"))
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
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

/// [`post_raw`]; the command must be accepted.
async fn post_ok(r: &Router, query: &str, cmd: &Value) -> Value {
    let (status, v) = post_raw(r, query, cmd).await;
    assert_eq!(status, StatusCode::OK, "expected accepted: {cmd} -> {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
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

/// A receipt (`SELL` or `RETURN`) for one good of 100.00 in group 1, declared total 100.00,
/// paid by `payments`.
fn receipt(command_type: &str, idem: &str, payments: Value) -> Value {
    let (direction, totals) = match command_type {
        "SELL" => ("SALE", json!({"sale_kopecks": 10000, "return_kopecks": 0})),
        "RETURN" => (
            "RETURN",
            json!({"sale_kopecks": 0, "return_kopecks": 10000}),
        ),
        other => panic!("not a receipt: {other}"),
    };
    command(
        command_type,
        idem,
        json!({
            "direction": direction,
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 10000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
            "payments": payments,
            "totals": totals,
        }),
    )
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
    let violations = prro::db::invariant_scan::scan(s.db())
        .await
        .expect("the scan runs");
    assert!(
        violations.is_empty(),
        "invariant_scan is clean: {violations:#?}"
    );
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

// ── 1. receipt 100.00, one non-cash payment 120.00 ──────────────────────────

/// Believed WRONG, to be flipped by the fix: a non-cash payment can never give change, so a
/// non-cash sum above what is owed should be refused before the inbox. Today it is accepted,
/// signed as `SM=12000` under a total of `10000`, printed as 120.00 paid, and the Z reports
/// «Картка» 120.00 against a turnover of 100.00.
#[tokio::test]
async fn today_noncash_120_for_a_100_receipt_is_accepted_and_counted_at_120() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &receipt("SELL", "sale", json!([card(12000)]))).await;

    assert_eq!(got.answer["sale_total_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Картка"), ("SM", "12000"), ("T", "1")])]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 0);
    assert_eq!(
        got.printed_payments,
        ["БЕЗГОТІВКОВА 120.00 грн", "Картка"]
    );
    assert_eq!(
        got.printed_totals,
        ["СУМА 100.00 грн", "ДО СПЛАТИ 100.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Картка"),
            ("SMI", "12000"),
            ("SMO", "0"),
            ("T", "1")
        ])]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI") - z.turnover_in, 2000, "forms exceed turnover");
    assert_eq!(z.closing_cash, 0);
}

// ── 2. receipt 100.00, cash 40.00 + non-cash 70.00 ──────────────────────────

/// Believed WRONG, to be flipped by the fix: what non-cash covers (70.00) leaves 30.00 owed in
/// cash; 40.00 handed over means 30.00 kept and 10.00 change. Today both legs are signed at
/// face value (110.00 under a total of 100.00), the drawer gains 40.00, no `RM`, no «РЕШТА».
#[tokio::test]
async fn today_cash_40_plus_noncash_70_for_a_100_receipt_is_accepted_without_change() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", json!([cash(4000), card(7000)])),
    )
    .await;

    assert_eq!(got.answer["sale_total_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![
            el(&[("NM", "Готівка"), ("SM", "4000"), ("T", "0")]),
            el(&[("NM", "Картка"), ("SM", "7000"), ("T", "1")]),
        ]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 4000);
    assert_eq!(
        got.printed_payments,
        ["ГОТІВКА 40.00 грн", "БЕЗГОТІВКОВА 70.00 грн", "Картка"]
    );
    assert_eq!(
        got.printed_totals,
        ["СУМА 100.00 грн", "ДО СПЛАТИ 100.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![
            el(&[
                ("NM", "Готівка"),
                ("SMI", "4000"),
                ("SMO", "0"),
                ("T", "0")
            ]),
            el(&[
                ("NM", "Картка"),
                ("SMI", "7000"),
                ("SMO", "0"),
                ("T", "1")
            ]),
        ]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI") - z.turnover_in, 1000, "forms exceed turnover");
    assert_eq!(z.closing_cash, 4000);
}

// ── 3. receipt 100.00, cash 200.00 ──────────────────────────────────────────

/// Believed WRONG, to be flipped by the fix: the everyday "customer gives a bigger note".
/// 200.00 handed over is 100.00 kept and 100.00 change. Today the cash row is signed as
/// `SM=20000` with no `RM`, the drawer gains 200.00 (100.00 more than is in it after the change
/// is given), the Z reports «Готівка» 200.00 against a turnover of 100.00, no «РЕШТА» printed.
#[tokio::test]
async fn today_cash_200_for_a_100_receipt_is_accepted_and_the_drawer_gains_200() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &receipt("SELL", "sale", json!([cash(20000)]))).await;

    assert_eq!(got.answer["sale_total_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "20000"), ("T", "0")])]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, 20000);
    assert_eq!(got.printed_payments, ["ГОТІВКА 200.00 грн"]);
    assert_eq!(
        got.printed_totals,
        ["СУМА 100.00 грн", "ДО СПЛАТИ 100.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "20000"),
            ("SMO", "0"),
            ("T", "0")
        ])]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(
        z.forms("SMI") - z.turnover_in,
        10000,
        "forms exceed turnover"
    );
    assert_eq!(z.closing_cash, 20000);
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
            el(&[
                ("NM", "Готівка"),
                ("SMI", "4000"),
                ("SMO", "0"),
                ("T", "0")
            ]),
            el(&[
                ("NM", "Картка"),
                ("SMI", "6000"),
                ("SMO", "0"),
                ("T", "1")
            ]),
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
            el(&[
                ("NM", "Картка"),
                ("SMI", "6000"),
                ("SMO", "0"),
                ("T", "1")
            ]),
            el(&[
                ("NM", "Кредит"),
                ("SMI", "4000"),
                ("SMO", "0"),
                ("T", "1")
            ]),
        ]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (10000, 0));
    assert_eq!(z.forms("SMI"), z.turnover_in, "forms = turnover");
    assert_eq!(z.closing_cash, 0);
}

// ── 6. RETURN 100.00 paid back with more / less than 100.00 ─────────────────

/// Believed WRONG, to be flipped by the fix: a refund gives no change — 120.00 paid back on a
/// return of 100.00 should be refused. Today it is accepted (the underpayment guard is SELL-only
/// and nothing checks the other side), the drawer loses 120.00, the Z reports «Готівка» SMO
/// 120.00 against a returns turnover of 100.00.
#[tokio::test]
async fn today_return_of_100_paid_back_120_cash_is_accepted_and_the_drawer_loses_120() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;
    let got = issue(&s, &r, &receipt("RETURN", "ret", json!([cash(12000)]))).await;

    assert_eq!(got.answer["return_total_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "12000"), ("T", "0")])]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, -12000);
    assert_eq!(got.printed_payments, ["ГОТІВКА 120.00 грн"]);
    assert_eq!(got.printed_totals, ["СУМА 100.00 грн"]);

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "0"),
            ("SMO", "12000"),
            ("T", "0")
        ])]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (0, 10000));
    assert_eq!(z.forms("SMO") - z.turnover_out, 2000, "forms exceed turnover");
    assert_eq!(z.closing_cash, 50000 - 12000);
}

/// Believed WRONG, to be flipped by the fix: 80.00 paid back on a return of 100.00 should be
/// refused (the SELL side refuses an underpayment as `UNDERPAYMENT_REFUSED`). Today it is
/// accepted, the drawer loses 80.00, the Z reports «Готівка» SMO 80.00 against a returns
/// turnover of 100.00.
#[tokio::test]
async fn today_return_of_100_paid_back_80_cash_is_accepted_and_the_drawer_loses_80() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;
    let got = issue(&s, &r, &receipt("RETURN", "ret", json!([cash(8000)]))).await;

    assert_eq!(got.answer["return_total_kopecks"], 10000);
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "8000"), ("T", "0")])]
    );
    assert_eq!(got.total, "10000");
    assert_eq!(got.drawer_delta, -8000);
    assert_eq!(got.printed_payments, ["ГОТІВКА 80.00 грн"]);
    assert_eq!(got.printed_totals, ["СУМА 100.00 грн"]);

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![el(&[
            ("NM", "Готівка"),
            ("SMI", "0"),
            ("SMO", "8000"),
            ("T", "0")
        ])]
    );
    assert_eq!((z.turnover_in, z.turnover_out), (0, 10000));
    assert_eq!(z.turnover_out - z.forms("SMO"), 2000, "forms short of turnover");
    assert_eq!(z.closing_cash, 50000 - 8000);
}
