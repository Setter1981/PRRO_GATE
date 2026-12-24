//! Cash rounding as the caller states it (`cash_rounding_kopecks` on a SELL / RETURN), through the
//! real ingress router over the console stand: the one production write path, real migrated
//! databases, a stub tax service that accepts everything (nothing contacts a real server). All
//! values are synthetic.
//!
//! What a receipt WITHOUT the field is — its stored payload and hash, its signed XML, its answer,
//! the shift's X and Z — is pinned by goldens taken from the code before the field existed
//! (`golden_…`): the field must not change a byte of them.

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
#[allow(dead_code)]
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

/// A fresh register with its shift open.
async fn opened() -> (Stand, Router) {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post_ok(&r, "", &command("SHIFT_OPEN", "open", totals_only(0, 0))).await;
    (s, r)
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

    let change = trace(&s, &r, &receipt("SELL", "change", 9997, json!([cash(10000)]))).await;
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
