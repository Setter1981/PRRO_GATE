//! Cash rounding of a receipt's total, and the receipt total the caller declares — the behaviour
//! of TODAY, pinned through the real ingress router (`runtime::ingress::server::router`) over the
//! console stand: the one production write path, real migrated databases, a stub tax service
//! that accepts everything (nothing contacts a real server). All values are synthetic.
//!
//! (A) Cash rounding. The tax service's format has `SMB` (total before rounding) and `SMP` /
//! `SMM` (rounded up / down, kopecks) on the cash `<M>`, and `SMIP/SMIM/SMOP/SMOM` on the Z's cash
//! `<M>`. Today the gateway has no rounding at all: no ingress field, no setting, the converter
//! never fills the builder's `smp`, nothing emits `SMB` / `SMM`. A cash sale is signed at the
//! kopeck, and one paid less than its kopeck total is refused `UNDERPAYMENT_REFUSED` even when
//! that is the total rounded to 10 kopecks.
//!
//! (B) Declared total. `<E SM>` (the receipt's total as signed), the answer's
//! `sale_total_kopecks` / `return_total_kopecks` and the printed `СУМА` are the caller's
//! `totals.sale_kopecks` / `totals.return_kopecks` verbatim; nothing compares them with the goods
//! lines. The Z's turnover (`<TXS>`) is computed from the goods, so the two disagree.
//!
//! Tests named `today_…` pin a behaviour believed WRONG and are TO BE FLIPPED by the fix
//! (`fix/cash-rounding-and-total-check`, built on `fix/overpayment-and-change`). The tests
//! without the prefix pin behaviour believed right and must stay as they are (the rounding ones:
//! as long as the register's rounding setting is off, its default).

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

/// A receipt (`SELL` or `RETURN`) for one good priced `price` (quantity 1, group 1), declaring
/// `declared` as its total, paid by `payments`.
fn receipt(command_type: &str, idem: &str, price: u64, declared: u64, payments: Value) -> Value {
    let (direction, totals) = match command_type {
        "SELL" => ("SALE", json!({"sale_kopecks": declared, "return_kopecks": 0})),
        "RETURN" => (
            "RETURN",
            json!({"sale_kopecks": 0, "return_kopecks": declared}),
        ),
        other => panic!("not a receipt: {other}"),
    };
    command(
        command_type,
        idem,
        json!({
            "direction": direction,
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": price,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
            "payments": payments,
            "totals": totals,
        }),
    )
}

/// A sale whose goods come to exactly what it declares.
fn sale(idem: &str, price: u64, payments: Value) -> Value {
    receipt("SELL", idem, price, price, payments)
}

/// Form 1 «Готівка» (cash).
fn cash(kop: u64) -> Value {
    json!({"type": "CASH", "amount_kopecks": kop})
}

/// Form 2 «Картка» (non-cash).
fn card(kop: u64) -> Value {
    json!({"type": "CASHLESS_1", "amount_kopecks": kop})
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
        let mut text = after[..end].trim().trim_end_matches('/').trim();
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

/// How many inbox rows carry `idem` (a refusal before the inbox leaves none).
async fn inbox_rows(s: &Stand, idem: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox WHERE idempotency_key = ?")
        .bind(idem)
        .fetch_one(s.db())
        .await
        .expect("inbox count")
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
    /// The `<P>` rows of the signed XML: `(SM, Q, PRC)`.
    lines: Vec<(String, String, String)>,
    /// The `<D>` rows (line discounts): `SM`.
    discounts: Vec<String>,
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
    let lines = elements(&xml, "P")
        .into_iter()
        .map(|p| (p["SM"].clone(), p["Q"].clone(), p["PRC"].clone()))
        .collect();
    let discounts = elements(&xml, "D")
        .into_iter()
        .map(|d| d["SM"].clone())
        .collect();
    let e = elements(&xml, "E");
    assert_eq!(e.len(), 1, "{xml}");
    Issued {
        total: e[0]["SM"].clone(),
        drawer_delta: drawer(s).await - before,
        printed_payments: printed_payments(&answer),
        printed_totals: printed_totals(&answer),
        lines,
        discounts,
        rows,
        answer,
    }
}

/// A refusal before the inbox: the status, the code, no inbox row, the drawer untouched.
async fn refused(s: &Stand, r: &Router, idem: &str, cmd: &Value) -> String {
    let before = drawer(s).await;
    let (status, v) = post_raw(r, "?print=1", cmd).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(inbox_rows(s, idem).await, 0, "no inbox row: {v}");
    assert_eq!(drawer(s).await, before, "the drawer is untouched");
    v["error_code"].as_str().expect("an error code").to_string()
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

fn z_row(name: &str, t: &str, smi: &str, smo: &str) -> BTreeMap<String, String> {
    el(&[("NM", name), ("SMI", smi), ("SMO", smo), ("T", t)])
}

/// An expected `<P>` row: `(SM, Q, PRC)`.
fn p_row(sm: &str, q: &str, prc: &str) -> (String, String, String) {
    (sm.to_string(), q.to_string(), prc.to_string())
}

// ═══ (A) cash rounding — goods of 99.97 ════════════════════════════════════

/// Believed WRONG, to be flipped by the fix. A cash sale of 99.97 paid with 100.00: with the
/// register's rounding on, the total rounds to 100.00 (`SMB=9997 SMP=3` on the cash `<M>`, nothing
/// back); with it off, 0.03 is change (`RM=3`, the change branch). Today neither: the cash row is
/// signed as `SM=10000` with no `SMB` / `SMP` / `SMM` / `RM`, the drawer gains 100.00, the Z
/// reports «Готівка» 100.00 against a turnover of 99.97 and carries no rounding totals.
#[tokio::test]
async fn today_cash_100_00_for_goods_99_97_is_signed_unrounded_with_no_rounding_attributes() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &sale("sale", 9997, json!([cash(10000)]))).await;

    assert_eq!(got.answer["sale_total_kopecks"], 9997);
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "10000"), ("T", "0")])]
    );
    assert_eq!(got.total, "9997");
    assert_eq!(got.drawer_delta, 10000);
    assert_eq!(got.printed_payments, ["ГОТІВКА 100.00 грн"]);
    assert_eq!(
        got.printed_totals,
        ["СУМА 99.97 грн", "ДО СПЛАТИ 99.97 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(z.rows, vec![z_row("Готівка", "0", "10000", "0")]);
    assert_eq!((z.turnover_in, z.turnover_out), (9997, 0));
    assert_eq!(z.closing_cash, 10000);
}

/// Believed RIGHT under every rule — must survive the fix: 99.97 rounds UP (to 100.00) at both
/// steps the reference program knows (0.10 and 0.50), so 99.95 is short whatever the setting.
#[tokio::test]
async fn cash_99_95_for_goods_99_97_is_refused_as_an_underpayment() {
    let (s, r) = opened().await;
    let code = refused(&s, &r, "sale", &sale("sale", 9997, json!([cash(9995)]))).await;
    assert_eq!(code, "UNDERPAYMENT_REFUSED");
}

/// Believed WRONG once the register rounds to 0.10, to be flipped by the fix: 99.93 rounds DOWN to
/// 99.90, so 99.90 in cash is the full price (`SMB=9993 SMM=3`). Today it is refused before the
/// inbox as an underpayment. (At the 0.50 step 99.93 rounds UP to 100.00 and the refusal stays.)
#[tokio::test]
async fn today_cash_99_90_for_goods_99_93_is_refused_as_an_underpayment() {
    let (s, r) = opened().await;
    let code = refused(&s, &r, "sale", &sale("sale", 9993, json!([cash(9990)]))).await;
    assert_eq!(code, "UNDERPAYMENT_REFUSED");
}

/// Believed RIGHT while the register's rounding is off (the default) — must survive the fix: an
/// exact cash payment of 99.97 is signed at the kopeck, nothing rounded, nothing back.
#[tokio::test]
async fn rounding_off_exact_cash_99_97_is_signed_as_is() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &sale("sale", 9997, json!([cash(9997)]))).await;

    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "9997"), ("T", "0")])]
    );
    assert_eq!(got.total, "9997");
    assert_eq!(got.drawer_delta, 9997);
    assert_eq!(got.printed_payments, ["ГОТІВКА 99.97 грн"]);
    assert_eq!(
        got.printed_totals,
        ["СУМА 99.97 грн", "ДО СПЛАТИ 99.97 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(z.rows, vec![z_row("Готівка", "0", "9997", "0")]);
    assert_eq!(z.turnover_in, 9997);
    assert_eq!(z.closing_cash, 9997);
}

/// Believed RIGHT under every setting — must survive the fix: a card payment is never rounded.
#[tokio::test]
async fn card_99_97_is_never_rounded() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &sale("sale", 9997, json!([card(9997)]))).await;

    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Картка"), ("SM", "9997"), ("T", "1")])]
    );
    assert_eq!(got.total, "9997");
    assert_eq!(got.drawer_delta, 0);
    assert_eq!(got.printed_payments, ["БЕЗГОТІВКОВА 99.97 грн", "Картка"]);
    assert_eq!(
        got.printed_totals,
        ["СУМА 99.97 грн", "ДО СПЛАТИ 99.97 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(z.rows, vec![z_row("Картка", "1", "9997", "0")]);
    assert_eq!(z.turnover_in, 9997);
    assert_eq!(z.closing_cash, 0);
}

/// Believed RIGHT under every setting — must survive the fix: the reference program refuses
/// rounding on a receipt with any non-cash leg (its error 102), so an exact mixed payment is signed
/// at the kopeck: cash 50.00 + card 49.97.
#[tokio::test]
async fn mixed_cash_50_00_plus_card_49_97_is_signed_unrounded() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &sale("sale", 9997, json!([cash(5000), card(4997)]))).await;

    assert_eq!(
        got.rows,
        vec![
            el(&[("NM", "Готівка"), ("SM", "5000"), ("T", "0")]),
            el(&[("NM", "Картка"), ("SM", "4997"), ("T", "1")]),
        ]
    );
    assert_eq!(got.total, "9997");
    assert_eq!(got.drawer_delta, 5000);
    assert_eq!(
        got.printed_payments,
        ["ГОТІВКА 50.00 грн", "БЕЗГОТІВКОВА 49.97 грн", "Картка"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(
        z.rows,
        vec![
            z_row("Готівка", "0", "5000", "0"),
            z_row("Картка", "1", "4997", "0"),
        ]
    );
    assert_eq!(z.turnover_in, 9997);
    assert_eq!(z.closing_cash, 5000);
}

/// Believed RIGHT under every setting — must survive the fix: a mixed receipt short by the
/// rounding (cash 50.00 + card 49.95 for 99.97) is an underpayment, never rounded.
#[tokio::test]
async fn mixed_short_by_two_kopecks_is_refused_as_an_underpayment() {
    let (s, r) = opened().await;
    let code = refused(
        &s,
        &r,
        "sale",
        &sale("sale", 9997, json!([cash(5000), card(4995)])),
    )
    .await;
    assert_eq!(code, "UNDERPAYMENT_REFUSED");
}

// ═══ (B) declared total vs the goods — goods of 100.00 ═════════════════════

/// Believed WRONG, to be flipped by the fix: goods of 100.00 paid 100.00 but declared 150.00.
/// Today the signed total is the declaration (`<E SM=15000>` over one `<P SM=10000>` and one
/// payment of 100.00), the answer and the paper say 150.00, while the Z's turnover — computed from
/// the goods — says 100.00.
#[tokio::test]
async fn today_declared_150_over_goods_100_is_signed_as_the_receipt_total() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", 10000, 15000, json!([cash(10000)])),
    )
    .await;

    assert_eq!(got.answer["sale_total_kopecks"], 15000);
    assert_eq!(
        got.lines,
        vec![p_row("10000", "1000", "10000")]
    );
    assert_eq!(got.total, "15000");
    assert_eq!(
        got.rows,
        vec![el(&[("NM", "Готівка"), ("SM", "10000"), ("T", "0")])]
    );
    assert_eq!(got.drawer_delta, 10000);
    assert_eq!(
        got.printed_totals,
        ["СУМА 150.00 грн", "ДО СПЛАТИ 150.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(z.rows, vec![z_row("Готівка", "0", "10000", "0")]);
    assert_eq!(z.turnover_in, 10000, "the Z counts the goods, not the declaration");
}

/// Believed WRONG, to be flipped by the fix: goods of 100.00 paid 100.00 but declared 50.00 —
/// signed as `<E SM=5000>`, answered and printed as 50.00.
#[tokio::test]
async fn today_declared_50_under_goods_100_is_signed_as_the_receipt_total() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", 10000, 5000, json!([cash(10000)])),
    )
    .await;

    assert_eq!(got.answer["sale_total_kopecks"], 5000);
    assert_eq!(got.total, "5000");
    assert_eq!(
        got.lines,
        vec![p_row("10000", "1000", "10000")]
    );
    assert_eq!(got.drawer_delta, 10000);
    assert_eq!(
        got.printed_totals,
        ["СУМА 50.00 грн", "ДО СПЛАТИ 50.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(z.turnover_in, 10000);
}

/// Believed WRONG, to be flipped by the fix: a sale of goods worth 100.00 declared as 0 is signed
/// with `<E SM=0>`.
#[tokio::test]
async fn today_declared_zero_on_a_sale_of_100_is_signed_with_total_zero() {
    let (s, r) = opened().await;
    let got = issue(
        &s,
        &r,
        &receipt("SELL", "sale", 10000, 0, json!([cash(10000)])),
    )
    .await;

    assert_eq!(got.answer["sale_total_kopecks"], 0);
    assert_eq!(got.total, "0");
    assert_eq!(got.drawer_delta, 10000);
    assert_eq!(
        got.printed_totals,
        ["СУМА 0.00 грн", "ДО СПЛАТИ 0.00 грн"]
    );

    let z = close_shift(&s, &r).await;
    assert_eq!(z.turnover_in, 10000);
}

/// Believed WRONG, to be flipped by the fix: a return of goods worth 100.00, paid back 100.00,
/// declared as 80.00 — signed as `<E SM=8000>`, answered as `return_total_kopecks: 8000`.
#[tokio::test]
async fn today_return_declared_80_for_goods_100_is_signed_as_80() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;
    let got = issue(
        &s,
        &r,
        &receipt("RETURN", "ret", 10000, 8000, json!([cash(10000)])),
    )
    .await;

    assert_eq!(got.answer["return_total_kopecks"], 8000);
    assert_eq!(got.total, "8000");
    assert_eq!(got.drawer_delta, -10000);
    assert_eq!(got.printed_totals, ["СУМА 80.00 грн"]);

    let z = close_shift(&s, &r).await;
    assert_eq!(z.turnover_out, 10000);
}

/// Believed RIGHT — must survive the fix: the total that has to agree is the goods AFTER their
/// own discounts. Goods of 100.00 with a line discount of 10.00, declared and paid 90.00: today's
/// convention signs the line at its full price (`<P SM=10000>`) and the discount as its own
/// `<D SM=1000>`, so `<E SM> = Σ<P SM> − Σ<D SM>` (the reference program instead signs the line
/// after its discount and `<E SM> = Σ<P SM>`; a check must use the gateway's own convention).
#[tokio::test]
async fn declared_total_equal_to_goods_after_a_line_discount_is_signed() {
    let (s, r) = opened().await;
    let cmd = command(
        "SELL",
        "sale",
        json!({
            "direction": "SALE",
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 10000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
                       "discount": {"direction": "DISCOUNT", "name": "Знижка",
                                    "amount_kopecks": 1000}}],
            "payments": [cash(9000)],
            "totals": {"sale_kopecks": 9000, "return_kopecks": 0},
        }),
    );
    let got = issue(&s, &r, &cmd).await;

    assert_eq!(
        got.lines,
        vec![p_row("10000", "1000", "10000")]
    );
    assert_eq!(got.discounts, ["1000"]);
    assert_eq!(got.total, "9000");
    assert_eq!(got.drawer_delta, 9000);

    let z = close_shift(&s, &r).await;
    assert_eq!(z.turnover_in, 9000);
}
