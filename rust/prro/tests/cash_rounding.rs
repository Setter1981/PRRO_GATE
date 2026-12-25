//! Cash rounding as the caller states it (`cash_rounding_kopecks` on a SELL / RETURN), through the
//! real ingress router over the console stand: the one production write path, real migrated
//! databases, a stub tax service that accepts everything (nothing contacts a real server). All
//! values are synthetic.
//!
//! What a receipt WITHOUT the field is — its stored payload and hash, its signed XML, its answer,
//! the shift's X and Z — is pinned by goldens taken from the code before the field existed
//! (`golden_…`): the field must not change a byte of them.
//!
//! What a rounded receipt signs is compared with the cash lines the tax service's test server
//! took (`tests/live_dps_protocol_experiments.rs`): `SMB` — the total before rounding, `SMP` /
//! `SMM` — rounded up / down by, unsigned, `SM` — what was handed over, `RM` — the change.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::Utc;
use chrono_tz::Europe::Kiev;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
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

/// `req` answered by `r`: the status and the answer's text.
async fn call(r: &Router, req: Request<Body>) -> (StatusCode, String) {
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8(bytes.to_vec()).expect("UTF-8"))
}

/// `POST /v1/ingress/webcheck<query>` with `cmd`: the status and the answer's text.
async fn post_text(r: &Router, query: &str, cmd: &Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/ingress/webcheck{query}"))
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    call(r, req).await
}

/// [`post_text`], the answer parsed; the command must be accepted.
async fn post_ok(r: &Router, query: &str, cmd: &Value) -> Value {
    let (status, text) = post_text(r, query, cmd).await;
    assert_eq!(status, StatusCode::OK, "expected accepted: {cmd} -> {text}");
    let v: Value = serde_json::from_str(&text).expect("a JSON answer");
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

/// Cash put into the drawer.
fn service_in(kop: u64) -> Value {
    command("SERVICE_IN", "svc", totals_only(kop, 0))
}

/// A receipt (`SELL` or `RETURN`) for one good priced `price` (quantity 1, group 1), declaring
/// `price`, paid by `payments`.
fn receipt(command_type: &str, idem: &str, price: u64, payments: Value) -> Value {
    let (direction, totals) = match command_type {
        "SELL" => ("SALE", json!({"sale_kopecks": price, "return_kopecks": 0})),
        "RETURN" => (
            "RETURN",
            json!({"sale_kopecks": 0, "return_kopecks": price}),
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

/// Form 1 «Готівка» (cash).
fn cash(kop: u64) -> Value {
    json!({"type": "CASH", "amount_kopecks": kop})
}

/// Form 2 «Картка» (non-cash).
fn card(kop: u64) -> Value {
    json!({"type": "CASHLESS_1", "amount_kopecks": kop})
}

/// Any form of the register by its number.
fn form(index: u32, kop: u64) -> Value {
    json!({"type": "FORM", "form_index": index, "amount_kopecks": kop})
}

/// `cmd` with `cash_rounding_kopecks: kop`.
fn rounded(mut cmd: Value, kop: i64) -> Value {
    cmd["payload"]["cash_rounding_kopecks"] = json!(kop);
    cmd
}

/// A sale of `price` rounded by `rounding`, paid `paid` in cash.
fn cash_sale(idem: &str, price: u64, rounding: i64, paid: u64) -> Value {
    rounded(receipt("SELL", idem, price, json!([cash(paid)])), rounding)
}

/// A return of `price` rounded by `rounding`, `paid` given back in cash.
fn cash_return(idem: &str, price: u64, rounding: i64, paid: u64) -> Value {
    rounded(
        receipt("RETURN", idem, price, json!([cash(paid)])),
        rounding,
    )
}

// ── what was stored and signed ──────────────────────────────────────────────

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

/// The payload of the inbox row under `idem` and its recorded hash (hex).
async fn inbox_payload(s: &Stand, idem: &str) -> (String, String) {
    sqlx::query_as(
        "SELECT payload_json, lower(hex(payload_sha256_canonical)) FROM ingress_inbox \
         WHERE idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(s.db())
    .await
    .expect("the inbox row")
}

/// The payload of the document `document_id` and its recorded hash (hex).
async fn document_payload(s: &Stand, document_id: &str) -> (String, String) {
    sqlx::query_as(
        "SELECT payload_json, lower(hex(payload_sha256_canonical)) FROM fiscal_documents \
         WHERE lower(hex(document_id)) = ?",
    )
    .bind(document_id)
    .fetch_one(s.db())
    .await
    .expect("the document")
}

/// `xml` without what differs from run to run: every date (`YYYYMMDD`) and time
/// (`YYYYMMDDHHMMSS`) becomes `@`, and so does the content of `<MAC>` (the hash of the previous
/// document, which carries a time).
fn without_run_values(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut digits = String::new();
    for c in xml.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if matches!(digits.len(), 8 | 14) && digits.starts_with("20") {
            out.push('@');
        } else {
            out.push_str(&digits);
        }
        digits.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    if let (Some(open), Some(close)) = (out.find("<MAC"), out.find("</MAC>")) {
        let from = open + out[open..].find('>').expect("the MAC tag's end") + 1;
        out.replace_range(from..close, "@");
    }
    out
}

/// The answer's text without what differs from run to run: its ids and its time.
fn answer_without_run_values(text: &str) -> String {
    let v: Value = serde_json::from_str(text).expect("a JSON answer");
    let mut out = text.to_string();
    for field in ["request_id", "document_id", "fiscal_ts"] {
        if let Some(value) = v[field].as_str() {
            out = out.replacen(&format!("\"{value}\""), "\"@\"", 1);
        }
    }
    out
}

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

/// The drawer: the open shift's cash on hand.
async fn drawer(s: &Stand) -> i64 {
    prro::services::cash_ledger::cash_on_hand_for_fn(s.db(), FN)
        .await
        .expect("cash on hand")
}

/// `GET <uri>` of the register's listener, which must answer 200.
async fn get_ok(r: &Router, uri: &str) -> Value {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let (status, text) = call(r, req).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {text}");
    serde_json::from_str(&text).expect("a JSON answer")
}

/// The print block's lines, each with its runs of spaces collapsed to one.
fn print_lines(answer: &Value) -> Vec<String> {
    answer["print"]["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("a print block: {answer}"))
        .iter()
        .map(|l| {
            let words: Vec<&str> = l.as_str().unwrap().split_whitespace().collect();
            words.join(" ")
        })
        .collect()
}

/// The printed lines that begin with one of `labels`, in order.
fn printed(answer: &Value, labels: &[&str]) -> Vec<String> {
    print_lines(answer)
        .into_iter()
        .filter(|l| labels.iter().any(|p| l.starts_with(p)))
        .collect()
}

/// A receipt's money lines.
const RECEIPT_TOTALS: &[&str] = &[
    "ПРОМІЖНА СУМА",
    "СУМА ",
    "ЗАОКРУГЛЕННЯ",
    "ДО СПЛАТИ",
    "РЕШТА",
];
/// A report's rounding lines: the sales' (down, up), then the returns'.
const REPORT_ROUNDING: &[&str] = &["ЗАОК."];

/// One issued receipt as the ledger, the drawer and the paper see it.
struct Issued {
    answer: Value,
    /// The document's stored payment legs.
    stored: Value,
    xml: String,
    /// What the receipt moved the drawer by.
    drawer_delta: i64,
    printed: Vec<String>,
}

impl Issued {
    fn document_id(&self) -> &str {
        self.answer["document_id"].as_str().unwrap()
    }
}

async fn issue(s: &Stand, r: &Router, cmd: &Value) -> Issued {
    let before = drawer(s).await;
    let answer = post_ok(r, "?print=1&width=40", cmd).await;
    let document_id = answer["document_id"].as_str().unwrap();
    let payload: Value = serde_json::from_str(&document_payload(s, document_id).await.0).unwrap();
    Issued {
        stored: payload["payments"].clone(),
        xml: stored_xml(s, document_id).await,
        drawer_delta: drawer(s).await - before,
        printed: printed(&answer, RECEIPT_TOTALS),
        answer,
    }
}

async fn assert_clean(s: &Stand) {
    let violations = prro::db::invariant_scan::scan(s.db())
        .await
        .expect("the scan runs");
    assert!(violations.is_empty(), "invariant_scan: {violations:#?}");
}

async fn count_all(s: &Stand, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(s.db())
        .await
        .unwrap()
}

/// `cmd` is refused with `code` (HTTP 422) before the inbox: no inbox row, no document. The
/// refusal's text.
async fn refused(s: &Stand, r: &Router, cmd: &Value, code: &str) -> String {
    let before = (
        count_all(s, "ingress_inbox").await,
        count_all(s, "fiscal_documents").await,
    );
    let (status, text) = post_text(r, "", cmd).await;
    let v: Value = serde_json::from_str(&text).expect("a JSON answer");
    assert_eq!(
        (status, v["error_code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(code)),
        "{cmd} -> {v}"
    );
    let after = (
        count_all(s, "ingress_inbox").await,
        count_all(s, "fiscal_documents").await,
    );
    assert_eq!(after, before, "nothing recorded");
    v["error_message"].as_str().unwrap().to_string()
}

/// The shift's Z as signed and stored.
struct ZSeen {
    answer: Value,
    /// The Z's stored payload, as text.
    payload: String,
    /// The Z's `<M>` rows.
    rows: Vec<BTreeMap<String, String>>,
    /// The Z's one `<TXS>` row.
    turnover: BTreeMap<String, String>,
    /// The closed shift's cash.
    closing_cash: i64,
}

/// Close the shift with a Z (its key: `idem`); then the ledger must scan clean.
async fn close_shift(s: &Stand, r: &Router, idem: &str) -> ZSeen {
    let cmd = command("Z_REPORT", idem, totals_only(0, 0));
    let answer = post_ok(r, "?print=1&width=40", &cmd).await;
    let id = answer["document_id"].as_str().unwrap().to_string();
    let xml = stored_xml(s, &id).await;
    let closing_cash = sqlx::query_scalar(
        "SELECT cash_balance_kop FROM shifts WHERE shift_id = \
         (SELECT shift_id FROM fiscal_documents WHERE lower(hex(document_id)) = ?) \
         AND state = 'CLOSED'",
    )
    .bind(&id)
    .fetch_one(s.db())
    .await
    .expect("the closed shift");
    assert_clean(s).await;
    let turnover = elements(&xml, "TXS");
    assert_eq!(turnover.len(), 1, "{xml}");
    ZSeen {
        payload: document_payload(s, &id).await.0,
        rows: elements(&xml, "M"),
        turnover: turnover.into_iter().next().unwrap(),
        closing_cash,
        answer,
    }
}

/// A second cash-class form, «Готівка 2» (form 5).
async fn add_second_cash_form(s: &Stand) {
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
}

/// Today, in Kyiv.
fn today() -> String {
    Utc::now()
        .with_timezone(&Kiev)
        .format("%Y-%m-%d")
        .to_string()
}

/// A fresh register with its shift open.
async fn opened() -> (Stand, Router) {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post_ok(&r, "", &command("SHIFT_OPEN", "open", totals_only(0, 0))).await;
    (s, r)
}

// ═══ a rounded receipt ═══════════════════════════════════════════════════════

/// A sale: up and down, paid exactly and with change (which is counted from the rounded total).
/// The cash line signed is the shape the tax service's test server took; `<E SM>`, the tax and
/// the answer's total stay the goods' total; the drawer gains the rounded one; the paper shows
/// the total before rounding, the rounding and the sum to pay.
#[tokio::test]
async fn a_rounded_sale_signs_what_the_tax_service_takes() {
    let (s, r) = opened().await;

    // Up by 0.03, paid exactly — `SM="5060" SMB="5057" SMP="3"`.
    let up = issue(&s, &r, &cash_sale("up", 5057, 3, 5060)).await;
    assert!(
        up.xml
            .contains(r#"<M N="2" NM="Готівка" SM="5060" SMB="5057" SMP="3" T="0"></M>"#),
        "{}",
        up.xml
    );
    assert_eq!(
        up.stored,
        json!([{"name": "Готівка", "smb": 5057, "smp": 3, "sum_kop": 5060, "type_code": "0"}])
    );
    assert_eq!(elements(&up.xml, "E")[0]["SM"], "5057");
    assert_eq!(elements(&up.xml, "TX")[0]["TXSM"], "843", "50.57 / 6");
    assert_eq!(up.answer["sale_total_kopecks"], 5057);
    assert_eq!(up.answer["cash_rounding_kopecks"], 3);
    assert_eq!(up.answer["to_pay_kopecks"], 5060);
    assert!(up.answer.get("change_kopecks").is_none(), "{}", up.answer);
    assert_eq!(up.drawer_delta, 5060);
    assert_eq!(
        up.printed,
        ["СУМА 50.57 грн", "ЗАОКРУГЛЕННЯ 0.03", "ДО СПЛАТИ 50.60 грн"]
    );

    // Down by 0.01, paid exactly — below the goods' total, and no underpayment.
    let down = issue(&s, &r, &cash_sale("down", 5051, -1, 5050)).await;
    assert!(
        down.xml
            .contains(r#"<M N="2" NM="Готівка" SM="5050" SMB="5051" SMM="1" T="0"></M>"#),
        "{}",
        down.xml
    );
    assert_eq!(
        down.stored,
        json!([{"name": "Готівка", "smb": 5051, "smm": 1, "sum_kop": 5050, "type_code": "0"}])
    );
    assert_eq!(elements(&down.xml, "E")[0]["SM"], "5051");
    assert_eq!(down.answer["sale_total_kopecks"], 5051);
    assert_eq!(down.answer["cash_rounding_kopecks"], -1);
    assert_eq!(down.answer["to_pay_kopecks"], 5050);
    assert!(down.answer.get("change_kopecks").is_none());
    assert_eq!(down.drawer_delta, 5050);
    assert_eq!(
        down.printed,
        [
            "СУМА 50.51 грн",
            "ЗАОКРУГЛЕННЯ -0.01",
            "ДО СПЛАТИ 50.50 грн"
        ]
    );

    // Up by 0.13 with change — `RM` is 240.00 less the rounded 238.50, not less 238.37.
    let up_change = issue(&s, &r, &cash_sale("up-change", 23837, 13, 24000)).await;
    assert!(
        up_change.xml.contains(
            r#"<M N="2" NM="Готівка" RM="150" SM="24000" SMB="23837" SMP="13" T="0"></M>"#
        ),
        "{}",
        up_change.xml
    );
    assert_eq!(elements(&up_change.xml, "E")[0]["SM"], "23837");
    assert_eq!(elements(&up_change.xml, "TX")[0]["TXSM"], "3973");
    assert_eq!(up_change.answer["sale_total_kopecks"], 23837);
    assert_eq!(up_change.answer["change_kopecks"], 150);
    assert_eq!(up_change.answer["to_pay_kopecks"], 23850);
    assert_eq!(up_change.drawer_delta, 23850);
    assert_eq!(
        up_change.printed,
        [
            "СУМА 238.37 грн",
            "ЗАОКРУГЛЕННЯ 0.13",
            "ДО СПЛАТИ 238.50 грн",
            "РЕШТА 1.50 грн"
        ]
    );

    // Down by 0.05 with change.
    let down_change = issue(&s, &r, &cash_sale("down-change", 56555, -5, 60000)).await;
    assert_eq!(
        elements(&down_change.xml, "M"),
        [el(&[
            ("N", "2"),
            ("NM", "Готівка"),
            ("RM", "3450"),
            ("SM", "60000"),
            ("SMB", "56555"),
            ("SMM", "5"),
            ("T", "0"),
        ])]
    );
    assert_eq!(down_change.answer["change_kopecks"], 3450);
    assert_eq!(down_change.drawer_delta, 56550);
    assert_clean(&s).await;
}

/// A return: the customer is given back the rounded sum, up or down, and exactly that.
#[tokio::test]
async fn a_rounded_return_pays_back_the_rounded_sum() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(10000)).await;

    let down = issue(&s, &r, &cash_return("down", 1013, -13, 1000)).await;
    assert!(
        down.xml
            .contains(r#"<M N="2" NM="Готівка" SM="1000" SMB="1013" SMM="13" T="0"></M>"#),
        "{}",
        down.xml
    );
    assert!(down.xml.contains(r#"<C T="1">"#), "{}", down.xml);
    assert_eq!(elements(&down.xml, "E")[0]["SM"], "1013");
    assert_eq!(down.answer["return_total_kopecks"], 1013);
    assert_eq!(down.answer["cash_rounding_kopecks"], -13);
    assert_eq!(down.answer["to_pay_kopecks"], 1000);
    assert_eq!(down.drawer_delta, -1000);
    // A return's «СУМА» is what was handed out (ФКЧ-2 row 19); no «ДО СПЛАТИ».
    assert_eq!(
        down.printed,
        [
            "ПРОМІЖНА СУМА 10.13 грн",
            "ЗАОКРУГЛЕННЯ -0.13",
            "СУМА 10.00 грн"
        ]
    );
    assert_eq!(printed(&down.answer, &["ГОТІВКА"]), ["ГОТІВКА 10.00 грн"]);
    // The reprint route prints the same.
    let uri = format!("/v1/print/{FN}?doc={}&width=40", down.document_id());
    assert_eq!(get_ok(&r, &uri).await["print"], down.answer["print"]);

    let up = issue(&s, &r, &cash_return("up", 2046, 4, 2050)).await;
    assert!(
        up.xml
            .contains(r#"<M N="2" NM="Готівка" SM="2050" SMB="2046" SMP="4" T="0"></M>"#),
        "{}",
        up.xml
    );
    assert_eq!(up.drawer_delta, -2050);

    // The goods' own total, or anything but the rounded one, is not what is owed back.
    for (idem, paid) in [("goods", 1013), ("less", 990), ("more", 1010)] {
        refused(
            &s,
            &r,
            &cash_return(idem, 1013, -13, paid),
            "RETURN_PAYMENTS_MISMATCH",
        )
        .await;
    }
    assert_clean(&s).await;
}

/// The change, the underpayment and the change that cannot be given are judged against the
/// rounded total; the refusals say what is owed.
#[tokio::test]
async fn an_underpayment_is_judged_against_the_rounded_total() {
    let (s, r) = opened().await;
    // Up to 100.00: the goods' own 99.97 is short, 99.99 is short, 100.00 is not.
    for (idem, paid) in [("short-3", 9997), ("short-1", 9999)] {
        let text = refused(
            &s,
            &r,
            &cash_sale(idem, 9997, 3, paid),
            "UNDERPAYMENT_REFUSED",
        )
        .await;
        assert!(text.contains("10000"), "what is owed: {text}");
    }
    let exact = issue(&s, &r, &cash_sale("exact", 9997, 3, 10000)).await;
    assert!(exact.answer.get("change_kopecks").is_none());
    // Down to 99.90: 99.90 is enough, 99.89 is not.
    refused(
        &s,
        &r,
        &cash_sale("short-down", 9993, -3, 9989),
        "UNDERPAYMENT_REFUSED",
    )
    .await;
    let exact = issue(&s, &r, &cash_sale("exact-down", 9993, -3, 9990)).await;
    assert!(exact.answer.get("change_kopecks").is_none());
}

/// The rounding stands on the leg the change comes from: the largest cash leg, the earliest on a
/// tie — change or not. Several cash forms are all cash. The leg carries what IT pays of the
/// receipt before rounding (the goods less the other leg), so its row adds up by itself: what was
/// handed over less the change is `smb` rounded.
#[tokio::test]
async fn the_rounding_stands_on_the_largest_cash_leg() {
    let (s, r) = opened().await;
    add_second_cash_form(&s).await;
    let larger = issue(
        &s,
        &r,
        &rounded(
            receipt("SELL", "larger", 10007, json!([cash(4000), form(5, 6010)])),
            3,
        ),
    )
    .await;
    assert_eq!(
        larger.stored,
        json!([
            {"name": "Готівка", "sum_kop": 4000, "type_code": "0"},
            {"name": "Готівка 2", "smb": 6007, "smp": 3, "sum_kop": 6010, "type_code": "0"},
        ])
    );
    assert_eq!(larger.answer["to_pay_kopecks"], 10010);
    assert_eq!(
        elements(&larger.xml, "M"),
        [
            el(&[("N", "2"), ("NM", "Готівка"), ("SM", "4000"), ("T", "0")]),
            el(&[
                ("N", "3"),
                ("NM", "Готівка 2"),
                ("SM", "6010"),
                ("SMB", "6007"),
                ("SMP", "3"),
                ("T", "0")
            ]),
        ]
    );
    let tie = issue(
        &s,
        &r,
        &rounded(
            receipt("SELL", "tie", 10007, json!([cash(6000), form(5, 6000)])),
            -7,
        ),
    )
    .await;
    assert_eq!(
        tie.stored,
        json!([
            {"name": "Готівка", "rm": 2000, "smb": 4007, "smm": 7, "sum_kop": 6000,
             "type_code": "0"},
            {"name": "Готівка 2", "sum_kop": 6000, "type_code": "0"},
        ])
    );
    // The other cash leg is given as it is: what is left for the carrier must be in coins.
    refused(
        &s,
        &r,
        &rounded(
            receipt("SELL", "coins", 10007, json!([cash(4003), form(5, 6007)])),
            3,
        ),
        "CASH_ROUNDING_NOT_TEN_KOPECKS",
    )
    .await;
    let z = close_shift(&s, &r, "z").await;
    assert_eq!(
        z.rows,
        [
            el(&[
                ("NM", "Готівка"),
                ("SMI", "8000"),
                ("SMIM", "7"),
                ("SMO", "0"),
                ("T", "0")
            ]),
            el(&[
                ("NM", "Готівка 2"),
                ("SMI", "12010"),
                ("SMIP", "3"),
                ("SMO", "0"),
                ("T", "0")
            ]),
        ]
    );
}

// ═══ what is refused ═════════════════════════════════════════════════════════

/// Fifty kopecks either way is the most a receipt is rounded by.
#[tokio::test]
async fn fifty_kopecks_is_the_most() {
    let (s, r) = opened().await;
    issue(&s, &r, &cash_sale("up-50", 9950, 50, 10000)).await;
    issue(&s, &r, &cash_sale("down-50", 10050, -50, 10000)).await;
    for (idem, price, rounding) in [("up-51", 9949, 51), ("down-51", 10051, -51)] {
        let text = refused(
            &s,
            &r,
            &cash_sale(idem, price, rounding, 10000),
            "CASH_ROUNDING_TOO_LARGE",
        )
        .await;
        assert_eq!(
            text,
            format!("заокруглення {rounding} коп.: найбільше — 50 коп.")
        );
    }
    for (idem, rounding) in [("min", i64::MIN), ("max", i64::MAX)] {
        refused(
            &s,
            &r,
            &cash_sale(idem, 10000, rounding, 10000),
            "CASH_ROUNDING_TOO_LARGE",
        )
        .await;
    }
}

/// Only cash is rounded: a receipt paid by card alone or by nothing at all is refused; beside a
/// card the rounding is judged by the cash alone, so one that would bring the TOTAL to a multiple
/// of 10 kopecks and not the cash is refused, on a sale and on a return.
#[tokio::test]
async fn a_rounding_without_cash_or_beside_a_card_is_refused() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;
    let text = refused(
        &s,
        &r,
        &rounded(receipt("SELL", "card", 9997, json!([card(10000)])), 3),
        "CASH_ROUNDING_WITHOUT_CASH",
    )
    .await;
    assert_eq!(text, "заокруглення 3 коп. без готівкової оплати");
    refused(
        &s,
        &r,
        &rounded(receipt("SELL", "nothing", 9997, json!([])), 3),
        "CASH_ROUNDING_WITHOUT_CASH",
    )
    .await;
    let text = refused(
        &s,
        &r,
        &rounded(
            receipt("SELL", "mixed", 23837, json!([cash(20013), card(3837)])),
            13,
        ),
        "CASH_ROUNDING_NOT_TEN_KOPECKS",
    )
    .await;
    assert_eq!(
        text,
        "товари 23837 коп., інші оплати 3837 коп., заокруглення 13 коп.: до сплати готівкою \
         20013 коп. — не кратно 10 коп."
    );
    refused(
        &s,
        &r,
        &rounded(
            receipt(
                "RETURN",
                "mixed-ret",
                23837,
                json!([card(3837), cash(20013)]),
            ),
            13,
        ),
        "CASH_ROUNDING_NOT_TEN_KOPECKS",
    )
    .await;
}

/// Something must be left to pay, and in coins that exist: a rounded total of zero or below, and
/// one that is no multiple of 10 kopecks, are refused.
#[tokio::test]
async fn the_rounded_total_is_positive_and_a_multiple_of_ten_kopecks() {
    let (s, r) = opened().await;
    let text = refused(
        &s,
        &r,
        &cash_sale("zero", 20, -20, 10),
        "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
    )
    .await;
    assert_eq!(
        text,
        "товари 20 коп., заокруглення -20 коп.: до сплати 0 коп. — має бути більше нуля"
    );
    refused(
        &s,
        &r,
        &cash_sale("below", 20, -30, 10),
        "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
    )
    .await;
    issue(&s, &r, &cash_sale("ten", 20, -10, 10)).await;

    for (idem, rounding, owed) in [("9", 2, 9999), ("1", 4, 10001), ("5", -2, 9995)] {
        let text = refused(
            &s,
            &r,
            &cash_sale(idem, 9997, rounding, 20000),
            "CASH_ROUNDING_NOT_TEN_KOPECKS",
        )
        .await;
        assert_eq!(
            text,
            format!(
                "товари 9997 коп., заокруглення {rounding} коп.: до сплати {owed} коп. — не \
                 кратно 10 коп."
            )
        );
    }
}

/// The refusals answer in one order: the declared total, then the rounding's own in theirs, then
/// the cash cap and the underpayment.
#[tokio::test]
async fn the_refusals_of_a_rounding_answer_in_their_order() {
    let (s, r) = opened().await;
    let mut declared = cash_sale("declared", 9997, 51, 10000);
    declared["payload"]["totals"]["sale_kopecks"] = json!(10000);
    refused(&s, &r, &declared, "DECLARED_TOTAL_MISMATCH").await;
    for (idem, price, rounding, payments, code) in [
        // Too large before everything else a rounding is judged by.
        ("1", 20, -51, json!([card(10)]), "CASH_ROUNDING_TOO_LARGE"),
        // No cash before the total.
        (
            "2",
            20,
            -21,
            json!([card(10)]),
            "CASH_ROUNDING_WITHOUT_CASH",
        ),
        // Beside a card: nothing left to pay in cash before no multiple of ten.
        (
            "3",
            20,
            -21,
            json!([card(10), cash(10)]),
            "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
        ),
        // Below zero before no multiple of ten.
        (
            "4",
            20,
            -21,
            json!([cash(10)]),
            "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
        ),
        // No multiple of ten before the cash cap and the underpayment.
        (
            "5",
            6_000_001,
            1,
            json!([cash(5_000_000)]),
            "CASH_ROUNDING_NOT_TEN_KOPECKS",
        ),
        (
            "6",
            6_000_001,
            -1,
            json!([cash(5_000_000)]),
            "CASH_CAP_EXCEEDED",
        ),
    ] {
        refused(
            &s,
            &r,
            &rounded(receipt("SELL", idem, price, payments), rounding),
            code,
        )
        .await;
    }
}

/// A command that is no receipt carries no rounding: one that is not zero is refused, not
/// dropped.
#[tokio::test]
async fn a_rounding_on_a_command_that_is_no_receipt_is_refused() {
    let (s, r) = opened().await;
    refused(
        &s,
        &r,
        &rounded(service_in(50000), 3),
        "CASH_ROUNDING_NOT_SUPPORTED",
    )
    .await;
    post_ok(&r, "", &rounded(service_in(50000), 0)).await;
}

/// The limit on a cash settlement and the drawer's floor count the rounded sum.
#[tokio::test]
async fn the_cash_cap_and_the_drawer_floor_count_the_rounded_sum() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(1000)).await;
    // Goods of 10.06 rounded up to 10.10 are more than the 10.00 in the drawer; goods of 10.13
    // rounded down to 10.00 are not.
    refused(
        &s,
        &r,
        &cash_return("floor-up", 1006, 4, 1010),
        "CASH_INSUFFICIENT",
    )
    .await;
    issue(&s, &r, &cash_return("floor-down", 1013, -13, 1000)).await;
    assert_eq!(drawer(&s).await, 0);

    // 49 999.95 is below the cap of 49 999.99, rounded up to 50 000.00 it is not; 50 000.10 is
    // above it, rounded down to 49 999.90 it is not.
    refused(
        &s,
        &r,
        &cash_sale("cap-up", 4_999_995, 5, 5_000_000),
        "CASH_CAP_EXCEEDED",
    )
    .await;
    let down = issue(&s, &r, &cash_sale("cap-down", 5_000_010, -20, 5_000_000)).await;
    assert_eq!(down.answer["change_kopecks"], 10);
    assert_eq!(down.drawer_delta, 4_999_990);
}

// ═══ the same request ════════════════════════════════════════════════════════

/// The same request answers the same, on paper too, and issues nothing; the same key with
/// another rounding — or without one — is a conflict and issues nothing.
#[tokio::test]
async fn a_replay_answers_the_same_and_another_rounding_is_a_conflict() {
    let (s, r) = opened().await;
    let cmd = cash_sale("sale", 9990, 10, 10050);
    let first = post_ok(&r, "?print=1&width=40", &cmd).await;
    assert_eq!(first["change_kopecks"], 50);
    let documents = count_all(&s, "fiscal_documents").await;

    assert_eq!(post_ok(&r, "?print=1&width=40", &cmd).await, first);
    for (what, other) in [
        ("down", cash_sale("sale", 9990, -10, 10050)),
        ("zero", cash_sale("sale", 9990, 0, 10050)),
        (
            "absent",
            receipt("SELL", "sale", 9990, json!([cash(10050)])),
        ),
    ] {
        let (status, text) = post_text(&r, "", &other).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {text}");
        assert!(text.contains("IDEMPOTENCY_CONFLICT"), "{what}: {text}");
    }
    assert_eq!(count_all(&s, "fiscal_documents").await, documents);
    assert_eq!(post_ok(&r, "?print=1&width=40", &cmd).await, first);
}

/// A rounding of 0 is no rounding: the request is the one without the field — the same payload
/// and hash, so either replays the other.
#[tokio::test]
async fn a_rounding_of_zero_is_no_rounding() {
    let (s, r) = opened().await;
    let zero = post_ok(&r, "", &cash_sale("sale", 9997, 0, 10000)).await;
    assert_eq!(zero["change_kopecks"], 3);
    for field in ["cash_rounding_kopecks", "to_pay_kopecks"] {
        assert!(zero.get(field).is_none(), "{zero}");
    }
    let absent = post_ok(&r, "", &receipt("SELL", "sale", 9997, json!([cash(10000)]))).await;
    assert_eq!(absent, zero, "one request");
    let (payload, _) = inbox_payload(&s, "sale").await;
    assert!(!payload.contains("smb"), "{payload}");
}

/// Whether a form is cash is a setting. A receipt issued while it was is not told, when it is
/// asked about again after the setting changed, that it was refused: what the inbox recorded
/// under the key decides (here a conflict — the payload names the form's class).
#[tokio::test]
async fn a_recorded_receipt_is_not_refused_after_its_form_stopped_being_cash() {
    let (s, r) = opened().await;
    add_second_cash_form(&s).await;
    let by_form_5 = |idem| rounded(receipt("SELL", idem, 5057, json!([form(5, 5060)])), 3);
    post_ok(&r, "", &by_form_5("sale")).await;
    payment_methods::update(s.app.db_secure(), FN, 5, "Готівка 2", false)
        .await
        .unwrap();
    let (status, text) = post_text(&r, "", &by_form_5("sale")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    refused(&s, &r, &by_form_5("new"), "CASH_ROUNDING_WITHOUT_CASH").await;
}

// ═══ the shift ═══════════════════════════════════════════════════════════════

/// One receipt of the shift below, in kopecks.
struct Line {
    is_return: bool,
    goods: i64,
    rounding: i64,
    /// Handed over in cash (0 — paid by card).
    cash: i64,
}

/// A shift with sales and returns rounded both ways, with change and without, beside receipts
/// that are not rounded: the drawer, the X, the Z — its cash row and the four rounding totals —
/// and their print, to the kopeck, against this test's own arithmetic.
#[tokio::test]
async fn a_shift_adds_up_to_the_kopeck() {
    const IN_THE_DRAWER: i64 = 10000;
    let line = |is_return, goods, rounding, cash| Line {
        is_return,
        goods,
        rounding,
        cash,
    };
    let lines = [
        line(false, 23837, 13, 24000),
        line(false, 5051, -1, 5050),
        line(false, 5057, -7, 10000),
        line(false, 9990, 10, 10000),
        line(false, 9997, 0, 10000),
        line(false, 4997, 0, 0),
        line(true, 1013, -13, 1000),
        line(true, 2046, 4, 2050),
        line(true, 500, 0, 500),
    ];
    let sum = |of: &dyn Fn(&Line) -> i64| lines.iter().map(of).sum::<i64>();
    let sale = |l: &Line| i64::from(!l.is_return);
    let paid_in_cash = |l: &Line| i64::from(l.cash != 0);
    // What each side comes to, by hand: a cash receipt counts at what was owed after rounding.
    let cash_in = sum(&|l| sale(l) * paid_in_cash(l) * (l.goods + l.rounding));
    let cash_out = sum(&|l| (1 - sale(l)) * (l.goods + l.rounding));
    let card_in = sum(&|l| (1 - paid_in_cash(l)) * l.goods);
    let sales_down = sum(&|l| sale(l) * (-l.rounding).max(0));
    let sales_up = sum(&|l| sale(l) * l.rounding.max(0));
    let returns_down = sum(&|l| (1 - sale(l)) * (-l.rounding).max(0));
    let returns_up = sum(&|l| (1 - sale(l)) * l.rounding.max(0));
    let goods_in = sum(&|l| sale(l) * l.goods);
    let goods_out = sum(&|l| (1 - sale(l)) * l.goods);
    // The arithmetic above is not vacuous.
    assert_eq!((cash_in, cash_out, card_in), (53947, 3550, 4997));
    assert_eq!(
        (sales_down, sales_up, returns_down, returns_up),
        (8, 23, 13, 4)
    );
    assert_eq!((goods_in, goods_out), (58929, 3559));
    assert_eq!(cash_in + card_in, goods_in - sales_down + sales_up);

    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(IN_THE_DRAWER as u64)).await;
    for (i, l) in lines.iter().enumerate() {
        let kop = |k: i64| u64::try_from(k).unwrap();
        let payments = if l.cash == 0 {
            json!([card(kop(l.goods))])
        } else {
            json!([cash(kop(l.cash))])
        };
        let kind = if l.is_return { "RETURN" } else { "SELL" };
        let idem = format!("line-{i}");
        let cmd = rounded(receipt(kind, &idem, kop(l.goods), payments), l.rounding);
        post_ok(&r, "", &cmd).await;
    }

    let in_the_drawer = IN_THE_DRAWER + cash_in - cash_out;
    assert_eq!(drawer(&s).await, in_the_drawer);

    let x = post_ok(
        &r,
        "?print=1&width=40",
        &command("X_REPORT", "x", totals_only(0, 0)),
    )
    .await;
    assert_eq!(x["cash_on_hand_kop"], in_the_drawer);
    assert_eq!(
        x["turnover"]["payments"],
        json!([
            {"name": "Готівка", "sum_in_kop": cash_in, "sum_out_kop": cash_out,
             "type_code": "0", "smim": sales_down, "smip": sales_up, "smom": returns_down,
             "smop": returns_up},
            {"name": "Картка", "sum_in_kop": card_in, "sum_out_kop": 0, "type_code": "1"},
        ])
    );
    let on_paper = [
        "ЗАОК. В МЕНШИЙ БІК 0.08",
        "ЗАОК. В БІЛЬШИЙ БІК 0.23",
        "ЗАОК. В МЕНШИЙ БІК 0.13",
        "ЗАОК. В БІЛЬШИЙ БІК 0.04",
    ];
    assert_eq!(printed(&x, REPORT_ROUNDING), on_paper);

    let z = close_shift(&s, &r, "z").await;
    let n = |k: i64| k.to_string();
    assert_eq!(
        z.rows,
        [
            el(&[
                ("NM", "Готівка"),
                ("SMI", &n(cash_in)),
                ("SMIM", &n(sales_down)),
                ("SMIP", &n(sales_up)),
                ("SMO", &n(cash_out)),
                ("SMOM", &n(returns_down)),
                ("SMOP", &n(returns_up)),
                ("T", "0"),
            ]),
            el(&[
                ("NM", "Картка"),
                ("SMI", &n(card_in)),
                ("SMO", "0"),
                ("T", "1"),
            ]),
        ]
    );
    // The turnover the tax is taken from is the goods', before rounding.
    assert_eq!(z.turnover["SMI"], n(goods_in));
    assert_eq!(z.turnover["SMO"], n(goods_out));
    assert_eq!(z.closing_cash, in_the_drawer);
    assert_eq!(printed(&z.answer, REPORT_ROUNDING), on_paper);
    assert_eq!(z.payload, x["turnover"].to_string(), "one aggregation");
}

/// The period report over a Z stored without rounding totals — as every Z before they existed —
/// and one with them: the first counts as zero; the reprint of each Z shows its own.
#[tokio::test]
async fn the_period_report_adds_a_z_without_rounding_totals_and_one_with_them() {
    let (s, r) = opened().await;
    post_ok(&r, "", &receipt("SELL", "a", 10003, json!([cash(10003)]))).await;
    let old = close_shift(&s, &r, "z-1").await;
    for field in ["smim", "smip", "smom", "smop"] {
        assert!(!old.payload.contains(field), "{}", old.payload);
    }
    post_ok(&r, "", &command("SHIFT_OPEN", "open-2", totals_only(0, 0))).await;
    post_ok(&r, "", &cash_sale("b", 23837, 13, 23850)).await;
    post_ok(&r, "", &cash_return("c", 1011, -11, 1000)).await;
    let new = close_shift(&s, &r, "z-2").await;

    let day = today().parse().unwrap();
    let report = prro::services::period_report::period_report(s.db(), FN, day, day)
        .await
        .expect("the period report");
    assert_eq!(report.z_count, 2);
    assert_eq!(
        serde_json::to_value(&report.payments).unwrap(),
        json!([{"type_code": "0", "name": "Готівка", "sum_in_kop": 10003 + 23850,
                "sum_out_kop": 1000, "smip": 13, "smom": 11}])
    );
    let period = get_ok(
        &r,
        &format!(
            "/v1/print/{FN}?period_from={0}&period_to={0}&width=40",
            today()
        ),
    )
    .await;
    let both = ["ЗАОК. В БІЛЬШИЙ БІК 0.13", "ЗАОК. В МЕНШИЙ БІК 0.11"];
    assert_eq!(printed(&period, REPORT_ROUNDING), both);

    for (z, rounding) in [(&old, &[][..]), (&new, &both[..])] {
        let id = z.answer["document_id"].as_str().unwrap();
        let again = get_ok(&r, &format!("/v1/print/{FN}?doc={id}&width=40")).await;
        assert_eq!(again["print"], z.answer["print"]);
        assert_eq!(printed(&again, REPORT_ROUNDING), rounding);
    }
}

/// A reprint of a rounded receipt is the receipt, whatever was issued or set up since.
#[tokio::test]
async fn a_reprint_shows_the_rounding_the_receipt_was_signed_with() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &cash_sale("sale", 23837, 13, 24000)).await;
    let id = got.document_id();
    for query in [format!("doc={id}"), "last=1".to_string()] {
        let again = get_ok(&r, &format!("/v1/print/{FN}?{query}&width=40")).await;
        assert_eq!(again["print"], got.answer["print"], "{query}");
    }
}

/// The admin pages: the receipt, its shift and the period show the rounding — and none for what
/// was not rounded.
#[tokio::test]
async fn the_ledger_pages_show_the_rounding() {
    let (s, r) = opened().await;
    let plain = issue(&s, &r, &receipt("SELL", "plain", 5000, json!([cash(5000)]))).await;
    let (cookie, _) = sign_in(&s.router).await;
    let shift: String =
        sqlx::query_scalar("SELECT lower(hex(shift_id)) FROM shifts WHERE state = 'OPENED'")
            .fetch_one(s.db())
            .await
            .unwrap();
    let shift = format!("/kasa/{FN}/zmina/{shift}");
    let page = |path: String| {
        let (router, cookie) = (s.router.clone(), cookie.clone());
        async move {
            let request = admin_ui_common::get(&path, Some(cookie.as_str()));
            let resp = admin_ui_common::send(&router, request).await;
            assert_eq!(resp.status, StatusCode::OK, "{path}");
            admin_ui_common::visible_text(&resp.body)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        }
    };
    for path in [
        format!("/kasa/{FN}/chek/{}", plain.document_id()),
        shift.clone(),
    ] {
        let text = page(path).await;
        assert!(!text.contains("аокруглення"), "{text}");
        assert!(!text.contains("До сплати"), "{text}");
    }

    let got = issue(&s, &r, &cash_sale("sale", 5051, -1, 5050)).await;
    let text = page(format!("/kasa/{FN}/chek/{}", got.document_id())).await;
    assert!(
        text.contains("Сума 50,51 грн Заокруглення −0,01 грн До сплати 50,50 грн"),
        "{text}"
    );
    let totals =
        "Заокруглення (Готівка): продажі — у менший бік 0,01 грн, у більший бік 0,00 грн; \
                  повернення — у менший бік 0,00 грн, у більший бік 0,00 грн";
    let text = page(shift).await;
    assert!(text.contains(totals), "{text}");
    close_shift(&s, &r, "z").await;
    let day = today();
    let text = page(format!("/kasa/{FN}/zvit?from={day}&to={day}")).await;
    assert!(text.contains(totals), "{text}");
}

/// A stored rounding below zero, or both ways at once, is ledger corruption: the X (and the Z,
/// the same aggregation) refuse the shift.
#[tokio::test]
async fn a_corrupt_stored_rounding_fails_closed() {
    let (s, r) = opened().await;
    let got = issue(&s, &r, &cash_sale("sale", 5057, 3, 5060)).await;
    let x = command("X_REPORT", "x", totals_only(0, 0));
    post_ok(&r, "", &x).await;
    for (from, to) in [
        ("\"smp\":3", "\"smp\":-3"),
        ("\"smp\":-3", "\"smm\":-3"),
        ("\"smm\":-3", "\"smm\":1,\"smp\":3"),
    ] {
        let changed = sqlx::query(
            "UPDATE fiscal_documents SET payload_json = replace(payload_json, ?, ?) \
             WHERE lower(hex(document_id)) = ? AND instr(payload_json, ?) > 0",
        )
        .bind(from)
        .bind(to)
        .bind(got.document_id())
        .bind(from)
        .execute(s.db())
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(changed, 1, "{from}");
        let (_, text) = post_text(&r, "", &x).await;
        assert!(text.contains("LEDGER_CORRUPTION"), "{to}: {text}");
    }
}

// ═══ offline ═════════════════════════════════════════════════════════════════

/// Put the register offline, with codes to issue under.
async fn go_offline(s: &Stand) {
    let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("offline codes");
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// The link is back: the probe, then drain ticks until ONLINE. The receipt `got` is accepted
/// with the bytes it was signed with offline.
async fn delivered_unchanged(s: &Stand, got: &Issued) {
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
    let online = "SELECT COUNT(*) FROM node_state WHERE mode = 'ONLINE' AND fiscal_number = ?";
    for _ in 0..3 {
        s.app
            .drain_offline_backlog_scheduled(FN, &view)
            .await
            .expect("drain tick");
        if count(s.db(), online).await == 1 {
            break;
        }
    }
    assert_eq!(count(s.db(), online).await, 1, "back online");
    assert_eq!(stored_xml(s, got.document_id()).await, got.xml);
    let state: String =
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE lower(hex(document_id)) = ?")
            .bind(got.document_id())
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(state, "ACK");
}

/// Offline a rounded receipt is signed, answered and printed alike, and the drain sends the
/// signed document unchanged.
#[tokio::test]
async fn an_offline_rounded_sale_drains_unchanged() {
    let (s, r) = opened().await;
    go_offline(&s).await;
    let got = issue(&s, &r, &cash_sale("sale", 23837, 13, 24000)).await;
    assert_eq!(got.answer["issued_offline"], true, "{}", got.answer);
    assert_eq!(got.answer["cash_rounding_kopecks"], 13);
    assert_eq!(got.answer["to_pay_kopecks"], 23850);
    assert_eq!(got.answer["change_kopecks"], 150);
    assert_eq!(
        elements(&got.xml, "M"),
        [el(&[
            ("N", "2"),
            ("NM", "Готівка"),
            ("RM", "150"),
            ("SM", "24000"),
            ("SMB", "23837"),
            ("SMP", "13"),
            ("T", "0"),
        ])]
    );
    assert_eq!(got.drawer_delta, 23850);
    assert_eq!(got.printed[1], "ЗАОКРУГЛЕННЯ 0.13");

    delivered_unchanged(&s, &got).await;
    let z = close_shift(&s, &r, "z").await;
    assert_eq!(
        z.rows,
        [el(&[
            ("NM", "Готівка"),
            ("SMI", "23850"),
            ("SMIP", "13"),
            ("SMO", "0"),
            ("T", "0")
        ])]
    );
}

// ═══ off the National Bank's table ═══════════════════════════════════════════

/// The notes on roundings off the table, as audited: `(entity type, document id, severity,
/// payload)`.
async fn off_table_notes(s: &Stand) -> Vec<(String, String, String, Value)> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, severity, event_payload_json FROM audit_log \
         WHERE event_type = 'CASH_ROUNDING_OFF_TABLE' ORDER BY audit_id",
    )
    .fetch_all(s.db())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(t, id, severity, p)| (t, id, severity, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// A rounding neither rule gives is issued as asked and noted once, on the document; one by the
/// table, one to 10 kopecks (1-4 down, 5-9 up), one of a total the table takes to nothing, and an
/// unrounded total that is no multiple of 10 kopecks, are not noted.
#[tokio::test]
async fn a_rounding_off_the_table_is_issued_and_noted_once() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(10000)).await;
    // Not noted: by the table (up, down, to the half), to 10 kopecks (up, down), 0.20 (the table
    // gives 0.00), unrounded.
    for (idem, price, rounding, paid) in [
        ("table-up", 9975, 25, 10000),
        ("table-down", 10024, -24, 10000),
        ("table-half-up", 23837, 13, 24000),
        ("table-half-down", 5074, -24, 5050),
        ("ten-up", 5057, 3, 5060),
        ("ten-up-from-5", 5035, 5, 5040),
        ("ten-down", 5033, -3, 5030),
        ("to-nothing", 20, 30, 50),
        ("unrounded", 9997, 0, 9997),
    ] {
        issue(&s, &r, &cash_sale(idem, price, rounding, paid)).await;
    }
    // Noted, one at a time: to 10 kopecks the wrong way; nothing by either rule, up here; a
    // return.
    let mut expected = Vec::new();
    for (cmd, goods, rounding, table, ten) in [
        (cash_sale("off-1", 5035, -5, 5030), 5035, -5, 15, 5),
        (cash_sale("off-2", 5000, 10, 5010), 5000, 10, 0, 0),
        (cash_return("off-3", 1013, 7, 1020), 1013, 7, -13, -3),
    ] {
        let got = issue(&s, &r, &cmd).await;
        expected.push((
            "fiscal_document".to_string(),
            got.document_id().to_string(),
            "INFO".to_string(),
            json!({"goods_kop": goods, "rounding": rounding, "table_rounding": table,
                   "ten_rounding": ten}),
        ));
        // The note is written after the answer, detached from it.
        for _ in 0..200 {
            if off_table_notes(&s).await.len() >= expected.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(off_table_notes(&s).await, expected);
    }
    // A replay notes nothing more.
    post_ok(&r, "", &cash_sale("off-1", 5035, -5, 5030)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(off_table_notes(&s).await, expected);
}

// ═══ partly in cash ══════════════════════════════════════════════════════════

/// A receipt of `price` rounded by `rounding`, paid by card `by_card` and in cash `in_cash`, in
/// that order.
fn split(kind: &str, idem: &str, price: u64, rounding: i64, by_card: u64, in_cash: u64) -> Value {
    rounded(
        receipt(kind, idem, price, json!([card(by_card), cash(in_cash)])),
        rounding,
    )
}

/// The one cash row (`<M T="0">`) of a receipt's XML adds up by itself: what was handed over less
/// the change is the part of the receipt it pays, rounded.
fn assert_the_cash_row_adds_up(xml: &str) {
    let rows = elements(xml, "M");
    let cash_rows: Vec<_> = rows.iter().filter(|m| m["T"] == "0").collect();
    assert_eq!(cash_rows.len(), 1, "{xml}");
    let kop = |name: &str| cash_rows[0].get(name).map_or(0, |v| v.parse().unwrap());
    let handed_over: i64 = kop("SM");
    assert_eq!(
        handed_over - kop("RM"),
        kop("SMB") + kop("SMP") - kop("SMM"),
        "{xml}"
    );
}

/// A sale of 100.37, 50.00 of it by card: the 50.37 left is what the cash row states and what is
/// rounded; the card's row is a card's row; the total to pay is the goods' total rounded.
#[tokio::test]
async fn a_sale_paid_partly_by_card_rounds_its_cash() {
    let (s, r) = opened().await;
    let card_row = el(&[("N", "2"), ("NM", "Картка"), ("SM", "5000"), ("T", "1")]);

    // Up by 0.03, the cash given exactly.
    let up = issue(&s, &r, &split("SELL", "up", 10037, 3, 5000, 5040)).await;
    assert_eq!(
        up.stored,
        json!([
            {"name": "Картка", "sum_kop": 5000, "type_code": "1"},
            {"name": "Готівка", "smb": 5037, "smp": 3, "sum_kop": 5040, "type_code": "0"},
        ])
    );
    assert_eq!(
        elements(&up.xml, "M"),
        [
            card_row.clone(),
            el(&[
                ("N", "3"),
                ("NM", "Готівка"),
                ("SM", "5040"),
                ("SMB", "5037"),
                ("SMP", "3"),
                ("T", "0"),
            ]),
        ]
    );
    assert_the_cash_row_adds_up(&up.xml);
    assert_eq!(elements(&up.xml, "E")[0]["SM"], "10037");
    assert_eq!(elements(&up.xml, "TX")[0]["TXSM"], "1673", "100.37 / 6");
    assert_eq!(up.answer["sale_total_kopecks"], 10037);
    assert_eq!(up.answer["cash_rounding_kopecks"], 3);
    assert_eq!(up.answer["to_pay_kopecks"], 10040);
    assert!(up.answer.get("change_kopecks").is_none(), "{}", up.answer);
    assert_eq!(up.drawer_delta, 5040);
    assert_eq!(
        up.printed,
        [
            "СУМА 100.37 грн",
            "ЗАОКРУГЛЕННЯ 0.03",
            "ДО СПЛАТИ 100.40 грн"
        ]
    );
    assert_eq!(
        printed(&up.answer, &["ГОТІВКА", "БЕЗГОТІВКОВА"]),
        ["ГОТІВКА 50.40 грн", "БЕЗГОТІВКОВА 50.00 грн"]
    );

    // The same with 60.00 handed over: the change is 9.60, from the cash.
    let change = issue(&s, &r, &split("SELL", "change", 10037, 3, 5000, 6000)).await;
    assert_eq!(
        elements(&change.xml, "M"),
        [
            card_row.clone(),
            el(&[
                ("N", "3"),
                ("NM", "Готівка"),
                ("RM", "960"),
                ("SM", "6000"),
                ("SMB", "5037"),
                ("SMP", "3"),
                ("T", "0"),
            ]),
        ]
    );
    assert_the_cash_row_adds_up(&change.xml);
    assert_eq!(change.answer["change_kopecks"], 960);
    assert_eq!(change.answer["to_pay_kopecks"], 10040);
    assert_eq!(change.drawer_delta, 5040);
    assert_eq!(
        change.printed,
        [
            "СУМА 100.37 грн",
            "ЗАОКРУГЛЕННЯ 0.03",
            "ДО СПЛАТИ 100.40 грн",
            "РЕШТА 9.60 грн"
        ]
    );
    assert_eq!(
        printed(&change.answer, &["ГОТІВКА", "БЕЗГОТІВКОВА"]),
        ["ГОТІВКА 60.00 грн", "БЕЗГОТІВКОВА 50.00 грн"]
    );

    // By the National Bank's table: 50.37 to 50.50. And down: 50.37 to 50.30.
    for (idem, rounding, in_cash, rounded_by) in [
        ("half", 13, 5050, ("SMP", "13")),
        ("down", -7, 5030, ("SMM", "7")),
    ] {
        let got = issue(&s, &r, &split("SELL", idem, 10037, rounding, 5000, in_cash)).await;
        assert_eq!(
            elements(&got.xml, "M"),
            [
                card_row.clone(),
                el(&[
                    ("N", "3"),
                    ("NM", "Готівка"),
                    ("SM", &in_cash.to_string()),
                    ("SMB", "5037"),
                    rounded_by,
                    ("T", "0"),
                ]),
            ]
        );
        assert_the_cash_row_adds_up(&got.xml);
        assert_eq!(got.answer["to_pay_kopecks"], 5000 + in_cash);
        assert_eq!(got.drawer_delta, i64::try_from(in_cash).unwrap());
    }
    assert_clean(&s).await;
}

/// A return is given back form by form: the card's part as it is, the cash rounded, exactly.
#[tokio::test]
async fn a_return_paid_partly_by_card_gives_back_the_rounded_cash() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(5050)).await;
    // More cash than the drawer has, after rounding.
    refused(
        &s,
        &r,
        &split("RETURN", "floor", 10057, 3, 5000, 5060),
        "CASH_INSUFFICIENT",
    )
    .await;
    // One kopeck more by card is another cash sum: 50.50 before rounding, no coin for it after.
    refused(
        &s,
        &r,
        &split("RETURN", "card", 10051, -1, 5001, 5049),
        "CASH_ROUNDING_NOT_TEN_KOPECKS",
    )
    .await;
    // The cash unrounded, or less than what is owed.
    for (idem, in_cash) in [("more", 5051), ("less", 5040)] {
        refused(
            &s,
            &r,
            &split("RETURN", idem, 10051, -1, 5000, in_cash),
            "RETURN_PAYMENTS_MISMATCH",
        )
        .await;
    }
    let got = issue(&s, &r, &split("RETURN", "ret", 10051, -1, 5000, 5050)).await;
    assert!(got.xml.contains(r#"<C T="1">"#), "{}", got.xml);
    assert_eq!(
        elements(&got.xml, "M"),
        [
            el(&[("N", "2"), ("NM", "Картка"), ("SM", "5000"), ("T", "1")]),
            el(&[
                ("N", "3"),
                ("NM", "Готівка"),
                ("SM", "5050"),
                ("SMB", "5051"),
                ("SMM", "1"),
                ("T", "0"),
            ]),
        ]
    );
    assert_the_cash_row_adds_up(&got.xml);
    assert_eq!(elements(&got.xml, "E")[0]["SM"], "10051");
    assert_eq!(got.answer["return_total_kopecks"], 10051);
    assert_eq!(got.answer["cash_rounding_kopecks"], -1);
    assert_eq!(got.answer["to_pay_kopecks"], 10050);
    assert_eq!(got.drawer_delta, -5050);
    assert_eq!(drawer(&s).await, 0);
    assert_clean(&s).await;
}

/// The refusals of a receipt paid partly in cash: judged by the cash, not by the total.
#[tokio::test]
async fn the_rounding_beside_a_card_is_judged_by_the_cash() {
    let (s, r) = opened().await;
    // 100.37 rounds to 100.40, but the cash left after 50.13 by card to 50.27.
    let text = refused(
        &s,
        &r,
        &split("SELL", "coins", 10037, 3, 5013, 5027),
        "CASH_ROUNDING_NOT_TEN_KOPECKS",
    )
    .await;
    assert_eq!(
        text,
        "товари 10037 коп., інші оплати 5013 коп., заокруглення 3 коп.: до сплати готівкою 5027 \
         коп. — не кратно 10 коп."
    );
    // The other way round: the total is no multiple of ten, the cash is.
    issue(&s, &r, &split("SELL", "cash", 10037, 6, 5013, 5030)).await;

    // The card pays all of it: nothing to round, whatever cash is handed over.
    for (idem, by_card, rounding) in [
        ("all", 10037, 3),      // nothing before rounding
        ("over", 10040, 3),     // below nothing before rounding, nothing after it
        ("rescued", 10040, 13), // below nothing before rounding, 0.10 after it
        ("rounded", 10030, -7), // 0.07 before rounding, nothing after it
        ("below", 10030, -17),  // 0.07 before rounding, below nothing after it
    ] {
        let text = refused(
            &s,
            &r,
            &split("SELL", idem, 10037, rounding, by_card, 1000),
            "CASH_ROUNDING_TOTAL_NOT_POSITIVE",
        )
        .await;
        assert!(text.contains("має бути більше нуля"), "{text}");
    }
    // More by card than the goods come to: refused by the name it has without a rounding.
    let above = split("SELL", "above", 10037, 3, 11000, 1000);
    refused(&s, &r, &above, "CHANGE_EXCEEDS_CASH").await;
    refused(&s, &r, &rounded(above, 0), "CHANGE_EXCEEDS_CASH").await;

    // 0.10 short of 100.40.
    let text = refused(
        &s,
        &r,
        &split("SELL", "short", 10037, 3, 5000, 5030),
        "UNDERPAYMENT_REFUSED",
    )
    .await;
    assert!(text.contains("10040"), "what is owed: {text}");
}

/// More by card than a rounded sale comes to: the refusal states the change as what was paid less
/// the ROUNDED total, and the cash it cannot come out of.
#[tokio::test]
async fn change_that_cannot_come_out_of_cash_is_counted_from_the_rounded_total() {
    let (s, r) = opened().await;
    let text = refused(
        &s,
        &r,
        &split("SELL", "excess", 10003, -3, 15000, 2000),
        "CHANGE_EXCEEDS_CASH",
    )
    .await;
    assert_eq!(
        text,
        "SELL paid 17000 kop, owed 10000 kop (goods 10003 kop): change 7000 kop exceeds the cash \
         leg it would be given from (2000 kop) — fail-closed"
    );
}

/// The limit on a cash settlement counts the cash owed after rounding, not the card beside it
/// and not the banknotes.
#[tokio::test]
async fn the_cash_cap_counts_the_rounded_cash_beside_a_card() {
    let (s, r) = opened().await;
    // The cash left is 49 999.95: up to 50 000.00 it is above the limit.
    refused(
        &s,
        &r,
        &split("SELL", "up", 5_999_995, 5, 1_000_000, 5_000_000),
        "CASH_CAP_EXCEEDED",
    )
    .await;
    // Down to 49 999.90 it is below it, and 0.10 of the 50 000.00 is change.
    let got = issue(
        &s,
        &r,
        &split("SELL", "down", 5_999_995, -5, 1_000_000, 5_000_000),
    )
    .await;
    assert_eq!(got.answer["change_kopecks"], 10);
    assert_eq!(got.drawer_delta, 4_999_990);
}

/// The same request answers the same; the same key with the money split otherwise is another
/// request.
#[tokio::test]
async fn a_replay_of_a_split_receipt_answers_the_same_and_another_split_is_a_conflict() {
    let (s, r) = opened().await;
    let cmd = split("SELL", "sale", 10037, 3, 5000, 6000);
    let first = post_ok(&r, "?print=1&width=40", &cmd).await;
    let documents = count_all(&s, "fiscal_documents").await;
    assert_eq!(post_ok(&r, "?print=1&width=40", &cmd).await, first);
    for (what, other) in [
        ("split", split("SELL", "sale", 10037, 3, 4000, 7000)),
        ("rounding", split("SELL", "sale", 10037, 13, 5000, 6000)),
        ("all cash", cash_sale("sale", 10037, 3, 11000)),
    ] {
        let (status, text) = post_text(&r, "", &other).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {text}");
        assert!(text.contains("IDEMPOTENCY_CONFLICT"), "{what}: {text}");
    }
    assert_eq!(count_all(&s, "fiscal_documents").await, documents);
}

/// What is rounded depends on which form is cash, a setting: an issued receipt asked about again
/// after its form stopped being cash is not told it was refused.
#[tokio::test]
async fn a_recorded_split_receipt_is_not_refused_after_its_form_stopped_being_cash() {
    let (s, r) = opened().await;
    add_second_cash_form(&s).await;
    let cmd = |idem| {
        let payments = json!([card(5017), form(5, 5030)]);
        rounded(receipt("SELL", idem, 10037, payments), 10)
    };
    post_ok(&r, "", &cmd("sale")).await;
    payment_methods::update(s.app.db_secure(), FN, 5, "Готівка 2", false)
        .await
        .unwrap();
    let (status, text) = post_text(&r, "", &cmd("sale")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    refused(&s, &r, &cmd("new"), "CASH_ROUNDING_WITHOUT_CASH").await;
}

/// The Z of a shift of receipts paid partly in cash: the cash row counts the cash as settled and
/// each rounding once, the card's row the card; the drawer agrees.
#[tokio::test]
async fn the_z_counts_the_rounded_cash_of_split_receipts() {
    let (s, r) = opened().await;
    for cmd in [
        split("SELL", "sale-up", 10037, 3, 5000, 6000), // 50.40 of the 60.00
        split("SELL", "sale-down", 10051, -1, 5000, 5050),
        split("RETURN", "return-down", 5051, -1, 3000, 2050),
        split("RETURN", "return-up", 2046, 4, 1000, 1050),
    ] {
        post_ok(&r, "", &cmd).await;
    }
    let x = post_ok(&r, "", &command("X_REPORT", "x", totals_only(0, 0))).await;
    assert_eq!(
        x["turnover"]["payments"],
        json!([
            {"name": "Готівка", "sum_in_kop": 5040 + 5050, "sum_out_kop": 2050 + 1050,
             "type_code": "0", "smim": 1, "smip": 3, "smom": 1, "smop": 4},
            {"name": "Картка", "sum_in_kop": 10000, "sum_out_kop": 4000, "type_code": "1"},
        ])
    );
    assert_eq!(drawer(&s).await, 6990);
    let z = close_shift(&s, &r, "z").await;
    assert_eq!(
        z.rows,
        [
            el(&[
                ("NM", "Готівка"),
                ("SMI", "10090"),
                ("SMIM", "1"),
                ("SMIP", "3"),
                ("SMO", "3100"),
                ("SMOM", "1"),
                ("SMOP", "4"),
                ("T", "0"),
            ]),
            el(&[
                ("NM", "Картка"),
                ("SMI", "10000"),
                ("SMO", "4000"),
                ("T", "1"),
            ]),
        ]
    );
    assert_eq!(z.turnover["SMI"], "20088", "the goods', before rounding");
    assert_eq!(z.turnover["SMO"], "7097");
    assert_eq!(z.closing_cash, 6990);
}

/// Offline too: signed alike, and the drain sends the signed document unchanged.
#[tokio::test]
async fn an_offline_split_rounded_sale_drains_unchanged() {
    let (s, r) = opened().await;
    go_offline(&s).await;
    let got = issue(&s, &r, &split("SELL", "sale", 10037, 3, 5000, 6000)).await;
    assert_eq!(got.answer["issued_offline"], true, "{}", got.answer);
    assert_eq!(got.answer["to_pay_kopecks"], 10040);
    assert_eq!(got.answer["change_kopecks"], 960);
    assert_eq!(elements(&got.xml, "M")[1]["SMB"], "5037");
    assert_the_cash_row_adds_up(&got.xml);
    delivered_unchanged(&s, &got).await;
    let z = close_shift(&s, &r, "z").await;
    assert_eq!(z.rows[0]["SMI"], "5040");
    assert_eq!(z.rows[0]["SMIP"], "3");
}

/// The note on an unusual rounding is about the cash that was rounded: 50.37 to 50.50 is by the
/// National Bank's table (by the goods' total, 100.60, it would not be); 50.37 to 50.30 is by no
/// rule, and the note names the 50.37.
#[tokio::test]
async fn the_off_table_note_is_about_the_cash_beside_a_card() {
    let (s, r) = opened().await;
    issue(&s, &r, &split("SELL", "table", 10060, 13, 5023, 5050)).await;
    let got = issue(&s, &r, &split("SELL", "off", 10037, -7, 5000, 5030)).await;
    for _ in 0..200 {
        if !off_table_notes(&s).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        off_table_notes(&s).await,
        [(
            "fiscal_document".to_string(),
            got.document_id().to_string(),
            "INFO".to_string(),
            json!({"goods_kop": 5037, "rounding": -7, "table_rounding": 13, "ten_rounding": 3}),
        )]
    );
}

// ═══ without the field — byte for byte what it was before the field existed ══

/// What one receipt left behind, less what differs from run to run.
#[derive(Debug, PartialEq)]
struct Trace {
    payload: String,
    hash: String,
    xml: String,
    answer: String,
}

/// A [`Trace`] as it was recorded.
fn golden(payload: &str, hash: &str, xml: &str, answer: &str) -> Trace {
    Trace {
        payload: payload.to_string(),
        hash: hash.to_string(),
        xml: xml.to_string(),
        answer: answer.to_string(),
    }
}

/// Issue `cmd` and read its [`Trace`]; the inbox row and the document carry one payload.
async fn trace(s: &Stand, r: &Router, cmd: &Value) -> Trace {
    let (status, text) = post_text(r, "", cmd).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    let document_id = v["document_id"].as_str().expect("a document id");
    let (payload, hash) = inbox_payload(s, cmd["idempotency_key"].as_str().unwrap()).await;
    assert_eq!(
        document_payload(s, document_id).await,
        (payload.clone(), hash.clone()),
        "the inbox and the document carry one payload"
    );
    Trace {
        payload,
        hash,
        xml: without_run_values(&stored_xml(s, document_id).await),
        answer: answer_without_run_values(&text),
    }
}

/// A shift without rounding, taken from the code before the field existed: a sale with change
/// (a total that is no multiple of 10 kopecks included), a mixed sale, a return; then the X and
/// the Z. Every byte the gateway stores, signs and answers is the same.
#[tokio::test]
async fn golden_a_shift_without_rounding_is_what_it_was() {
    let (s, r) = opened().await;
    post_ok(&r, "", &service_in(50000)).await;

    let change = trace(
        &s,
        &r,
        &receipt("SELL", "change", 9997, json!([cash(10000)])),
    )
    .await;
    let mixed = trace(
        &s,
        &r,
        &receipt("SELL", "mixed", 23837, json!([cash(20000), card(3837)])),
    )
    .await;
    let returned = trace(&s, &r, &receipt("RETURN", "ret", 1013, json!([cash(1013)]))).await;
    let x = post_ok(&r, "", &command("X_REPORT", "x", totals_only(0, 0))).await;
    let z = post_ok(&r, "", &command("Z_REPORT", "z", totals_only(0, 0))).await;
    let z_id = z["document_id"].as_str().unwrap();
    let (z_payload, _) = document_payload(&s, z_id).await;
    let z_xml = without_run_values(&stored_xml(&s, z_id).await);

    assert_eq!(
        change,
        golden(
            r#"{"items":[{"code":"101","name":"Товар","price_kop":9997,"quantity_thousandths":1000,"sum_kop":9997,"tax_group_1":1}],"payments":[{"name":"Готівка","rm":3,"sum_kop":10000,"type_code":"0"}]}"#,
            "4ebb83936a1842008406429bda5cf4c2700f7daf44e4924b66a50d3eb14ed286",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="3" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Товар" PRC="9997" Q="1000" SM="9997" TX="1"></P><M N="2" NM="Готівка" RM="3" SM="10000" T="0"></M><E FN="4000000055" N="3" NO="3" SM="9997" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="1666" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
            r#"{"ok":true,"request_id":"@","schema_version":"1.0","document_id":"@","fiscal_id":"7000000002","fiscal_ts":"@","issued_offline":false,"document_state":"ACK","sale_total_kopecks":9997,"return_total_kopecks":0,"change_kopecks":3}"#,
        )
    );
    assert_eq!(
        mixed,
        golden(
            r#"{"items":[{"code":"101","name":"Товар","price_kop":23837,"quantity_thousandths":1000,"sum_kop":23837,"tax_group_1":1}],"payments":[{"name":"Готівка","sum_kop":20000,"type_code":"0"},{"name":"Картка","sum_kop":3837,"type_code":"1"}]}"#,
            "5603fec41162d07af542e0e37abfdfbb7d5bc0087d685c34375663738f4cac75",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="4" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="0"><P C="101" N="1" NM="Товар" PRC="23837" Q="1000" SM="23837" TX="1"></P><M N="2" NM="Готівка" SM="20000" T="0"></M><M N="3" NM="Картка" SM="3837" T="1"></M><E FN="4000000055" N="4" NO="4" SM="23837" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="3973" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
            r#"{"ok":true,"request_id":"@","schema_version":"1.0","document_id":"@","fiscal_id":"7000000003","fiscal_ts":"@","issued_offline":false,"document_state":"ACK","sale_total_kopecks":23837,"return_total_kopecks":0}"#,
        )
    );
    assert_eq!(
        returned,
        golden(
            r#"{"items":[{"code":"101","name":"Товар","price_kop":1013,"quantity_thousandths":1000,"sum_kop":1013,"tax_group_1":1}],"payments":[{"name":"Готівка","sum_kop":1013,"type_code":"0"}]}"#,
            "62a915a41c78f6fa2affcdaf771cb2311514293c0e43ea6d63e08a51a0643f82",
            r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="5" FN="4000000055" TN="12345678" V="1" ZN="0"><C T="1"><P C="101" N="1" NM="Товар" PRC="1013" Q="1000" SM="1013" TX="1"></P><M N="2" NM="Готівка" SM="1013" T="0"></M><E FN="4000000055" N="3" NO="5" SM="1013" TS="@"><TX DTPR="0.00" DTSM="0" TX="1" TXAL="0" TXPR="20.00" TXSM="169" TXTY="0"></TX></E></C><TS>@</TS></DAT><MAC>@</MAC></RQ>"#,
            r#"{"ok":true,"request_id":"@","schema_version":"1.0","document_id":"@","fiscal_id":"7000000004","fiscal_ts":"@","issued_offline":false,"document_state":"ACK","sale_total_kopecks":0,"return_total_kopecks":1013}"#,
        )
    );
    // The X's turnover and the Z's stored payload are one text: the same aggregation.
    let turnover = r#"{"payments":[{"name":"Готівка","sum_in_kop":29997,"sum_out_kop":1013,"type_code":"0"},{"name":"Картка","sum_in_kop":3837,"sum_out_kop":0,"type_code":"1"}],"return_count":1,"sell_count":2,"service_sums":[{"name":"SERVICE_IN","sum_in_kop":50000,"sum_out_kop":0}],"tax_summaries":[{"dtpr":"0.00","smi":33834,"smo":1013,"tx":1,"tx_short_form":false,"txal":0,"txi":5639,"txo":169,"txpr":"20.00","txty":0}]}"#;
    assert_eq!(x["turnover"].to_string(), turnover);
    assert_eq!(z_payload, turnover);
    assert_eq!(
        z_xml,
        r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="6" FN="4000000055" TN="12345678" V="1" ZN="1"><Z NO="1"><TXS DTPR="0.00" SMI="33834" SMO="1013" TS="@" TX="1" TXAL="0" TXI="5639" TXO="169" TXPR="20.00" TXTY="0"></TXS><M NM="Готівка" SMI="29997" SMO="1013" T="0"></M><M NM="Картка" SMI="3837" SMO="0" T="1"></M><IO NM="ГОТІВКА" SMI="50000" SMO="0" T="0"></IO><NC NI="2" NO="1"></NC></Z><TS>@</TS></DAT><MAC>@</MAC></RQ>"#
    );
}
