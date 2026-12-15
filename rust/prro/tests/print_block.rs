//! Receipt printing, slice A — the print block in the ingress answer (`?print=1`) and the
//! read-only reprint route `GET /v1/print/:fn`, driven through the REAL ingress router
//! (`runtime::ingress::server::router`) over the console stand: the ONE production write path,
//! real migrated databases, a stub tax service that accepts everything (nothing contacts a
//! real server).
//!
//! What is pinned:
//! - without `print=1` the answer is byte-for-byte the answer of before (layout pinned against
//!   a golden with the run-dependent values replaced; unknown parameters still ignored);
//! - with `print=1` every issued kind carries the block, its number is the answer's own, and a
//!   replay carries the same block; a Z also carries `report_xml`;
//! - a block that cannot be built changes neither the status nor a fiscal field;
//! - the reprint route: every selector, the refusals, the status route's access posture, and
//!   no side effect on the ledger;
//! - the same commands with and without `print=1` leave the same ledger.

mod admin_ui_common;
mod common;
mod console_stand;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Kiev;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use prro_print::{render_text, PrintItem, Width};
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

async fn call(r: &Router, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes.to_vec())
}

/// `POST /v1/ingress/webcheck<query>` with `cmd`: the status and the raw body.
async fn post_raw(r: &Router, query: &str, cmd: &Value) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/ingress/webcheck{query}"))
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    call(r, req).await
}

/// [`post_raw`], parsed; the command must succeed.
async fn post(r: &Router, query: &str, cmd: &Value) -> Value {
    let (status, body) = post_raw(r, query, cmd).await;
    let v: Value = serde_json::from_slice(&body).expect("JSON answer");
    assert_eq!(status, StatusCode::OK, "{query} {cmd}: {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

async fn get(r: &Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let (status, body) = call(r, req).await;
    (
        status,
        serde_json::from_slice(&body).expect("JSON answer of the print route"),
    )
}

// ── commands ────────────────────────────────────────────────────────────────

fn command(command_type: &str, idem: &str, reference: Value, payload: Value) -> Value {
    json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": reference,
        "payload": payload,
    })
}

fn totals_only(sale: u64, ret: u64) -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": sale, "return_kopecks": ret}})
}

fn open(idem: &str) -> Value {
    command("SHIFT_OPEN", idem, Value::Null, totals_only(0, 0))
}

fn z(idem: &str) -> Value {
    command("Z_REPORT", idem, Value::Null, totals_only(0, 0))
}

fn x(idem: &str) -> Value {
    command("X_REPORT", idem, Value::Null, totals_only(0, 0))
}

fn service_in(idem: &str, kop: u64) -> Value {
    command("SERVICE_IN", idem, Value::Null, totals_only(kop, 0))
}

/// Apples ×1.5 at 40.00 (group 1), 60.00 cash.
fn cash_sale(idem: &str) -> Value {
    command(
        "SELL",
        idem,
        Value::Null,
        json!({
            "direction": "SALE",
            "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
            "payments": [{"type": "CASH", "amount_kopecks": 6000}],
            "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
        }),
    )
}

/// One apple-kilo back (40.00 cash), naming the sale `of`.
fn cash_return(idem: &str, of: &str) -> Value {
    command(
        "RETURN",
        idem,
        json!(of),
        json!({
            "direction": "RETURN",
            "goods": [{"name": "Яблука", "quantity_milli": 1000, "price_kopecks": 4000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
            "payments": [{"type": "CASH", "amount_kopecks": 4000}],
            "totals": {"sale_kopecks": 0, "return_kopecks": 4000},
        }),
    )
}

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
            "SELECT COUNT(*) FROM node_state WHERE mode = 'ONLINE'",
        )
        .await
            == 1
        {
            return;
        }
    }
    panic!("the drain did not bring the register back ONLINE");
}

// ── the ledger, read independently of the builder ───────────────────────────

/// `(unsigned_xml_sha256 hex, business_ts, lnd)` of the answer's document.
async fn ledger_row(s: &Stand, answer: &Value) -> (Option<String>, String, i64) {
    let (hash, ts, lnd): (Option<Vec<u8>>, String, i64) = sqlx::query_as(
        "SELECT unsigned_xml_sha256, business_ts, lnd FROM fiscal_documents \
         WHERE lower(hex(document_id)) = ?",
    )
    .bind(answer["document_id"].as_str().unwrap())
    .fetch_one(s.db())
    .await
    .expect("the answer's document");
    (
        hash.map(|h| h.iter().map(|b| format!("{b:02x}")).collect()),
        ts,
        lnd,
    )
}

/// An example answer for a reader, in cargo's per-test scratch directory (inside the target
/// directory): `print_block_<name>.json`.
fn keep_example(name: &str, answer: &Value) {
    let path =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("print_block_{name}.json"));
    std::fs::write(path, serde_json::to_string_pretty(answer).unwrap()).expect("example");
}

/// The stored UTC instant as Kyiv wall-clock time, `YYYY-MM-DDTHH:MM:SS`.
fn kyiv_iso(business_ts: &str) -> String {
    let t: DateTime<Utc> = business_ts.parse().expect("business_ts");
    t.with_timezone(&Kiev)
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

/// The answer without the print fields (and `report_xml`, which `print=1` fills for a Z).
fn fiscal_part(answer: &Value) -> Value {
    let mut v = answer.clone();
    let m = v.as_object_mut().expect("an object");
    m.remove("print");
    m.remove("print_error");
    m.remove("report_xml");
    v
}

/// Checks every block must pass, whatever its kind.
fn check_block(block: &Value, kind: &str, width: u16) {
    assert_eq!(block["schema"], 1, "{block}");
    assert_eq!(block["kind"], kind, "{block}");
    assert_eq!(block["width_chars"], width, "{block}");
    let lines: Vec<String> = serde_json::from_value(block["lines"].clone()).expect("lines");
    assert!(!lines.is_empty(), "{kind}: no lines");
    for l in &lines {
        assert_eq!(l.chars().count(), usize::from(width), "{kind}: line {l:?}");
    }
    // `lines` is the rendering of `items` — the plain and the structured form agree.
    let items: Vec<PrintItem> = serde_json::from_value(block["items"].clone()).expect("items");
    assert_eq!(
        render_text(&items, Width::new(width).unwrap()),
        lines,
        "{kind}: lines = render_text(items)"
    );
    let qr: Vec<&PrintItem> = items
        .iter()
        .filter(|i| matches!(i, PrintItem::Qr { .. }))
        .collect();
    match block["check_link"].as_str() {
        Some(link) => {
            assert_eq!(
                qr,
                vec![&PrintItem::Qr {
                    content: link.to_string()
                }],
                "{kind}: the QR carries the link"
            );
            let before = block["qr_after_line"].as_u64().expect("qr_after_line") as usize;
            assert!(before > 0 && before <= lines.len(), "{kind}: qr_after_line");
        }
        None => {
            assert!(qr.is_empty(), "{kind}: a QR without a link");
            assert!(block["qr_after_line"].is_null(), "{kind}: qr_after_line");
        }
    }
}

/// The block of a stored document: its stamp is the ledger's and the answer's.
async fn check_stamped(s: &Stand, answer: &Value, kind: &str, width: u16) -> Value {
    let block = answer["print"].clone();
    assert!(answer.get("print_error").is_none(), "{answer}");
    if kind != "Z_REPORT" {
        assert!(answer.get("report_xml").is_none(), "{kind}: report_xml");
    }
    check_block(&block, kind, width);
    assert_eq!(block["fiscal_id"], answer["fiscal_id"], "{kind}: number");
    assert!(block["fiscal_id"].is_string(), "{kind}: a number");
    assert_eq!(
        block["issued_offline"], answer["issued_offline"],
        "{kind}: issued offline"
    );
    let (hash, ts, _) = ledger_row(s, answer).await;
    assert_eq!(block["doc_hash"].as_str(), hash.as_deref(), "{kind}: hash");
    assert_eq!(block["issued_at"], kyiv_iso(&ts), "{kind}: time");
    let number = block["fiscal_id"].as_str().unwrap();
    assert!(
        block["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap().contains(number)),
        "{kind}: the number is printed"
    );
    block
}

// ── A1: without print=1 the answer is the answer of before ──────────────────

/// The body with every run-dependent value (ids, times, numbers) replaced by a placeholder.
fn normalised_body(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap();
    let mut text = String::from_utf8(body.to_vec()).unwrap();
    for (key, ph) in [
        ("request_id", "<RID>"),
        ("document_id", "<DOC>"),
        ("fiscal_id", "<FID>"),
        ("fiscal_ts", "<TS>"),
    ] {
        if let Some(s) = v[key].as_str() {
            text = text.replace(&format!("\"{s}\""), &format!("\"{ph}\""));
        }
    }
    text
}

const SALE_ANSWER: &str = r#"{"ok":true,"request_id":"<RID>","schema_version":"1.0","document_id":"<DOC>","fiscal_id":"<FID>","fiscal_ts":"<TS>","issued_offline":false,"document_state":"ACK","sale_total_kopecks":6000,"return_total_kopecks":0}"#;
const Z_ANSWER: &str = r#"{"ok":true,"request_id":"<RID>","schema_version":"1.0","document_id":"<DOC>","fiscal_id":"<FID>","fiscal_ts":"<TS>","issued_offline":false,"document_state":"ACK","sale_total_kopecks":0,"return_total_kopecks":0}"#;

#[tokio::test]
async fn an_answer_without_print_is_byte_identical_to_the_answer_of_before() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post(&r, "", &open("open")).await;

    // The sale's answer, its replay, and the same with queries that do not ask for the block
    // (unknown parameters, `print` other than 1, `print` twice): one layout, no print field.
    let (st, first) = post_raw(&r, "", &cash_sale("sale")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(normalised_body(&first), SALE_ANSWER);
    for query in [
        "",
        "?width=40&foo=bar",
        "?print=0",
        "?print=true",
        "?print=1&print=1",
        "?PRINT=1",
        "?print",
        "?%zz=1&print=%ff",
    ] {
        let (st, again) = post_raw(&r, query, &cash_sale("sale")).await;
        assert_eq!(st, StatusCode::OK, "{query}");
        assert_eq!(again, first, "replay {query:?}: the same bytes");
    }
    let (_, other) = post_raw(&r, "?width=40&copy=1", &cash_sale("sale-2")).await;
    assert_eq!(normalised_body(&other), SALE_ANSWER);

    // The X answer: exactly the serialisation of its DTO, no print field.
    let (st, xb) = post_raw(&r, "?width=29", &x("x")).await;
    assert_eq!(st, StatusCode::OK);
    let xp: prro::runtime::ingress::dto::XReportPayload = serde_json::from_slice(&xb).unwrap();
    assert_eq!(
        serde_json::to_vec(&xp).unwrap(),
        xb,
        "X: the DTO's own bytes"
    );

    // A Z without print=1: no report_xml, no print.
    let (st, zb) = post_raw(&r, "", &z("z")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(normalised_body(&zb), Z_ANSWER);
}

// ── A1: the block on every issued kind, the replay, the Z's XML ─────────────

#[tokio::test]
async fn every_issued_kind_carries_its_block_and_a_replay_the_same_block() {
    let s = stand_with(false).await;
    let r = ingress(&s);

    let opened = post(&r, "?print=1", &open("open")).await;
    check_stamped(&s, &opened, "SHIFT_OPEN", 29).await;
    let svc = post(&r, "?print=1", &service_in("svc", 50000)).await;
    check_stamped(&s, &svc, "SERVICE_IN", 29).await;

    // An online sale at 29 characters (the 58 mm default) — no `mac` online.
    let sale = post(&r, "?print=1&width=29", &cash_sale("sale")).await;
    let sale_block = check_stamped(&s, &sale, "SALE", Width::PAPER_58.chars()).await;
    keep_example("sale_online_29", &sale);
    assert_eq!(sale_block["issued_offline"], false);
    let link = sale_block["check_link"]
        .as_str()
        .expect("a sale has a link");
    assert!(link.contains(&format!("id={}&", sale["fiscal_id"].as_str().unwrap())));
    assert!(
        link.contains(&format!("fn={FN}")) && !link.contains("mac="),
        "{link}"
    );
    // Without `width` the register's default (58 mm = 29) — the same block.
    let replay = post(&r, "?print=1", &cash_sale("sale")).await;
    assert_eq!(replay["print"], sale["print"], "replay: the same block");
    assert_eq!(
        fiscal_part(&replay),
        fiscal_part(&sale),
        "replay: the same answer"
    );
    // At 40 characters.
    let wide = post(&r, "?print=1&width=40", &cash_sale("sale")).await;
    check_stamped(&s, &wide, "SALE", 40).await;

    let ret = post(
        &r,
        "?print=1",
        &cash_return("ret", sale["fiscal_id"].as_str().unwrap()),
    )
    .await;
    check_stamped(&s, &ret, "RETURN", 29).await;

    // X: the answer's own fields are those of an X without print=1.
    let x_plain = post(&r, "", &x("x")).await;
    let x_print = post(&r, "?print=1", &x("x")).await;
    assert_eq!(x_print["turnover"], x_plain["turnover"]);
    assert_eq!(x_print["cash_on_hand_kop"], x_plain["cash_on_hand_kop"]);
    check_block(&x_print["print"], "X_REPORT", 29);
    assert!(x_print["print"]["fiscal_id"].is_null());
    assert_eq!(x_print["print"]["issued_offline"], false);

    // Offline: the offline number, the own hash in the link, the same after the drain.
    go_offline_with_codes(&s).await;
    let off = post(&r, "?print=1", &cash_sale("sale-off")).await;
    assert_eq!(off["issued_offline"], true, "{off}");
    let off_block = check_stamped(&s, &off, "SALE", 29).await;
    let hash = off_block["doc_hash"].as_str().expect("offline: own hash");
    let link = off_block["check_link"].as_str().unwrap();
    assert!(
        link.contains(&format!("id={}&", off["fiscal_id"].as_str().unwrap()))
            && link.ends_with(&format!("&mac={hash}")),
        "{link}"
    );
    assert_eq!(
        post(&r, "?print=1", &cash_sale("sale-off")).await["print"],
        off["print"],
        "offline replay: the same block"
    );
    link_returns_and_drain(&s).await;
    let after = post(&r, "?print=1", &cash_sale("sale-off")).await;
    assert_eq!(
        after["print"], off["print"],
        "after the drain: the same block"
    );
    // (The replay's `document_state` follows the ledger — `ACK` once confirmed; the identity
    // stays the offline one.)
    for key in ["document_id", "fiscal_id", "fiscal_ts", "issued_offline"] {
        assert_eq!(after[key], off[key], "after the drain: {key}");
    }

    // Z: the block and the stored XML as text.
    let zed = post(&r, "?print=1", &z("z")).await;
    check_stamped(&s, &zed, "Z_REPORT", 29).await;
    let xml = zed["report_xml"].as_str().expect("report_xml with print=1");
    let stored: Vec<u8> = sqlx::query_scalar(
        "SELECT content FROM document_files WHERE lower(hex(document_id)) = ? \
         AND kind = 'PAYLOAD_XML'",
    )
    .bind(zed["document_id"].as_str().unwrap())
    .fetch_one(s.db())
    .await
    .unwrap();
    // cp1251 is one byte per character: same length, every ASCII byte in place.
    assert_eq!(xml.chars().count(), stored.len());
    for (c, b) in xml.chars().zip(&stored) {
        if b.is_ascii() {
            assert_eq!(c, char::from(*b));
        } else {
            assert!(!c.is_ascii());
        }
    }
    assert!(xml.contains("<Z NO="), "{xml}");
    let z_replay = post(&r, "?print=1", &z("z")).await;
    assert_eq!(z_replay["print"], zed["print"]);
    assert_eq!(z_replay["report_xml"], zed["report_xml"]);
    let z_plain = post(&r, "", &z("z")).await;
    assert!(z_plain.get("report_xml").is_none() && z_plain.get("print").is_none());
}

// ── A1: a block that cannot be built leaves the fiscal answer intact ────────

#[tokio::test]
async fn a_block_that_cannot_be_built_changes_neither_the_status_nor_the_fiscal_answer() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post(&r, "", &open("open")).await;

    // A width the layout does not take: the sale is issued and answered, the block is not.
    let bad_widths = [
        "5".to_string(),
        "abc".to_string(),
        (Width::MIN - 1).to_string(),
        (Width::MAX + 1).to_string(),
    ];
    let (st, body) = post_raw(
        &r,
        &format!("?print=1&width={}", bad_widths[0]),
        &cash_sale("sale"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let first: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(first["ok"], true);
    assert!(
        first["print"].is_null() && first.get("print").is_some(),
        "{first}"
    );
    assert_eq!(first["print_error"], "bad_width");
    let plain = post(&r, "", &cash_sale("sale")).await;
    assert_eq!(
        fiscal_part(&first),
        plain,
        "the fiscal answer is the one without print"
    );
    for w in &bad_widths[1..] {
        let v = post(&r, &format!("?print=1&width={w}"), &cash_sale("sale")).await;
        assert_eq!(v["print_error"], "bad_width", "{w}");
        assert_eq!(fiscal_part(&v), plain, "{w}");
    }
    let twice = post(&r, "?print=1&width=29&width=40", &cash_sale("sale")).await;
    assert_eq!(twice["print_error"], "bad_width");

    // The stored payload is unreadable: the replay answers as before, `print` is null.
    sqlx::query(
        "UPDATE fiscal_documents SET payload_json = '{}' WHERE lower(hex(document_id)) = ?",
    )
    .bind(plain["document_id"].as_str().unwrap())
    .execute(s.db())
    .await
    .unwrap();
    let (st, body) = post_raw(&r, "?print=1", &cash_sale("sale")).await;
    assert_eq!(st, StatusCode::OK);
    let broken: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        broken["print"].is_null() && broken.get("print").is_some(),
        "{broken}"
    );
    assert_eq!(broken["print_error"], "unreadable");
    assert_eq!(fiscal_part(&broken), plain);
    assert_eq!(post(&r, "", &cash_sale("sale")).await, plain);
}

// ── A2: the reprint route ───────────────────────────────────────────────────

/// Everything a read could disturb: the row counts and the register's state.
async fn side_effects(s: &Stand) -> (i64, i64, i64, String) {
    let ns: (String, String, i64) = sqlx::query_as(
        "SELECT mode, shift_state, next_lnd FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    (
        count(s.db(), "SELECT COUNT(*) FROM ingress_inbox").await,
        count(s.db(), "SELECT COUNT(*) FROM audit_log").await,
        count(s.db(), "SELECT COUNT(*) FROM fiscal_documents").await,
        format!("{ns:?}"),
    )
}

fn refused(v: &Value, code: &str) {
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error_code"], code, "{v}");
    assert!(v.get("print").is_none(), "{v}");
}

#[tokio::test]
async fn the_reprint_route_prints_by_every_selector_reads_only_and_refuses_the_rest() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    let p = format!("/v1/print/{FN}");

    post(&r, "", &open("open")).await;
    let sale = post(&r, "?print=1", &cash_sale("sale")).await;
    let ret = post(
        &r,
        "",
        &cash_return("ret", sale["fiscal_id"].as_str().unwrap()),
    )
    .await;
    let (_, _, sale_lnd) = ledger_row(&s, &sale).await;

    // X of the open shift.
    let (st, xr) = get(&r, &format!("{p}?x=1")).await;
    assert_eq!(st, StatusCode::OK, "{xr}");
    check_block(&xr["print"], "X_REPORT", 29);

    go_offline_with_codes(&s).await;
    let off = post(&r, "", &cash_sale("sale-off")).await;
    link_returns_and_drain(&s).await;
    let zed = post(&r, "", &z("z")).await;

    let before = side_effects(&s).await;

    // By number, document id and local number: the block the answer carried.
    for sel in [
        format!("number={}", sale["fiscal_id"].as_str().unwrap()),
        format!("doc={}", sale["document_id"].as_str().unwrap()),
        format!(
            "doc={}",
            sale["document_id"].as_str().unwrap().to_uppercase()
        ),
        format!("lnd={sale_lnd}"),
        format!("lnd={sale_lnd}&copy=1&foo=bar"),
    ] {
        let (st, v) = get(&r, &format!("{p}?{sel}")).await;
        assert_eq!(st, StatusCode::OK, "{sel}: {v}");
        assert_eq!(v["ok"], true);
        assert_eq!(v["schema_version"], "1.0");
        assert_eq!(v["print"], sale["print"], "{sel}: the answer's block");
    }
    let (_, wide) = get(&r, &format!("{p}?lnd={sale_lnd}&width=40")).await;
    check_block(&wide["print"], "SALE", 40);

    // The offline receipt by its number, after the drain: the offline number and hash.
    let (st, offv) = get(
        &r,
        &format!("{p}?number={}", off["fiscal_id"].as_str().unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{offv}");
    let mut off_answer = off.clone();
    off_answer["print"] = offv["print"].clone();
    check_stamped(&s, &off_answer, "SALE", 29).await;
    assert_eq!(offv["print"]["issued_offline"], true);
    keep_example("get_offline_receipt", &offv);

    // The latest receipt is the offline sale; the latest Z is the Z.
    let (_, last) = get(&r, &format!("{p}?last=1")).await;
    assert_eq!(last["print"], offv["print"]);
    let (st, last_z) = get(&r, &format!("{p}?last_z=1")).await;
    assert_eq!(st, StatusCode::OK);
    let mut z_answer = zed.clone();
    z_answer["print"] = last_z["print"].clone();
    check_stamped(&s, &z_answer, "Z_REPORT", 29).await;

    // The period of today (Kyiv).
    let today = Utc::now()
        .with_timezone(&Kiev)
        .format("%Y-%m-%d")
        .to_string();
    let (st, period) = get(&r, &format!("{p}?period_from={today}&period_to={today}")).await;
    assert_eq!(st, StatusCode::OK, "{period}");
    check_block(&period["print"], "PERIOD_REPORT", 29);
    assert!(period["print"]["fiscal_id"].is_null());

    // Nothing to print.
    for sel in [
        "number=nope",
        "doc=5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
        "lnd=9999",
        "x=1",
        "period_from=2001-01-01&period_to=2001-01-02",
    ] {
        let (st, v) = get(&r, &format!("{p}?{sel}")).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{sel}: {v}");
        assert_eq!(v["error_code"], "DOCUMENT_NOT_FOUND", "{sel}");
        assert!(v["print_error"].is_string(), "{sel}");
    }
    let (_, v) = get(&r, &format!("{p}?x=1")).await;
    assert_eq!(v["print_error"], "no_open_shift");

    // Another register's number on this listener: the status route's answer.
    let (st, v) = get(&r, "/v1/print/4000000999?last=1").await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    refused(&v, "FN_FORBIDDEN");
    let (st, sv) = get(&r, "/v1/status/4000000999").await;
    assert_eq!(
        (st, &sv["error_code"]),
        (StatusCode::FORBIDDEN, &v["error_code"])
    );

    // Malformed selectors and widths.
    for (q, code) in [
        ("", "BAD_SELECTOR"),
        ("?foo=bar", "BAD_SELECTOR"),
        ("?last=1&last_z=1", "BAD_SELECTOR"),
        ("?number=1&lnd=1", "BAD_SELECTOR"),
        ("?number=1&number=2", "BAD_SELECTOR"),
        ("?number=%20", "BAD_SELECTOR"),
        ("?last=2", "BAD_SELECTOR"),
        ("?lnd=-1", "BAD_SELECTOR"),
        ("?lnd=x", "BAD_SELECTOR"),
        ("?doc=xyz", "BAD_SELECTOR"),
        ("?period_from=2026-12-01", "BAD_SELECTOR"),
        (
            "?period_from=2026-12-1&period_to=2026-12-02",
            "BAD_SELECTOR",
        ),
        (
            "?period_from=2026-12-02&period_to=2026-12-01",
            "BAD_SELECTOR",
        ),
        ("?last=1&width=5", "BAD_WIDTH"),
        ("?last=1&width=abc", "BAD_WIDTH"),
    ] {
        let (st, v) = get(&r, &format!("{p}{q}")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{q}: {v}");
        refused(&v, code);
    }
    for w in [Width::MIN - 1, Width::MAX + 1] {
        let (st, v) = get(&r, &format!("{p}?last=1&width={w}")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{w}");
        refused(&v, "BAD_WIDTH");
    }
    for w in [Width::MIN, Width::MAX] {
        let (st, v) = get(&r, &format!("{p}?last=1&width={w}")).await;
        assert_eq!(st, StatusCode::OK, "{w}");
        check_block(&v["print"], "SALE", w);
    }

    // Reading changed nothing.
    assert_eq!(
        side_effects(&s).await,
        before,
        "the reprint route wrote nothing"
    );

    // A document that is not issued: 409 with the builder's code.
    let ret_doc = ret["document_id"].as_str().unwrap();
    for state in ["REJECTED", "CANCELLED", "ABORTED", "SIGNED"] {
        sqlx::query("UPDATE fiscal_documents SET state = ? WHERE lower(hex(document_id)) = ?")
            .bind(state)
            .bind(ret_doc)
            .execute(s.db())
            .await
            .unwrap();
        let (st, v) = get(&r, &format!("{p}?doc={ret_doc}")).await;
        assert_eq!(st, StatusCode::CONFLICT, "{state}: {v}");
        refused(&v, "DOCUMENT_NOT_ISSUED");
        assert_eq!(v["print_error"], "not_issued", "{state}");
    }

    // A stored document that cannot be read: 500, the builder's code, nothing printed.
    let sale_doc = sale["document_id"].as_str().unwrap();
    sqlx::query(
        "UPDATE fiscal_documents SET payload_json = '{}' WHERE lower(hex(document_id)) = ?",
    )
    .bind(sale_doc)
    .execute(s.db())
    .await
    .unwrap();
    let (st, v) = get(&r, &format!("{p}?doc={sale_doc}")).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    refused(&v, "INTERNAL");
    assert_eq!(v["print_error"], "unreadable");
}

// ── A1: a block that would contradict the answer, a kind with no printed form ─

#[tokio::test]
async fn a_block_that_contradicts_the_answer_or_has_no_printed_form_is_not_given() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post(&r, "", &open("open")).await;
    let svc = post(&r, "", &service_in("svc", 10000)).await;
    go_offline_with_codes(&s).await;
    let off = post(&r, "?print=1", &cash_sale("sale-off")).await;
    assert!(off["print"].is_object(), "{off}");

    // The tax service's code row and the copy on the document disagree: the answer states
    // the copy, the paper would state the code row — the two must be one, so no block.
    sqlx::query(
        "UPDATE offline_codes SET dps_code = 'other-code' \
         WHERE lower(hex(consumed_by_document_id)) = ?",
    )
    .bind(off["document_id"].as_str().unwrap())
    .execute(s.db())
    .await
    .unwrap();
    let (st, body) = post_raw(&r, "?print=1", &cash_sale("sale-off")).await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["print"].is_null() && v.get("print").is_some(), "{v}");
    assert_eq!(v["print_error"], "identity_mismatch");
    assert_eq!(fiscal_part(&v), fiscal_part(&off));

    // A document kind the gateway never prints: no print field at all.
    sqlx::query(
        "UPDATE fiscal_documents SET doc_type = 'CASH_WITHDRAWAL' \
         WHERE lower(hex(document_id)) = ?",
    )
    .bind(svc["document_id"].as_str().unwrap())
    .execute(s.db())
    .await
    .unwrap();
    let v = post(&r, "?print=1", &service_in("svc", 10000)).await;
    assert!(
        v.get("print").is_none() && v.get("print_error").is_none(),
        "{v}"
    );
    assert_eq!(v, post(&r, "", &service_in("svc", 10000)).await);
}

// ── the same commands with and without print=1 ──────────────────────────────

/// The ledger as the fiscal outcome sees it (no times, no hashes: those differ per run).
async fn ledger(s: &Stand) -> Vec<(String, String, i64, Option<String>, Option<i64>)> {
    sqlx::query_as(
        "SELECT doc_type, state, lnd, server_fiscal_no, total_sum_kop FROM fiscal_documents \
         ORDER BY lnd",
    )
    .fetch_all(s.db())
    .await
    .unwrap()
}

async fn audit_trail(s: &Stand) -> Vec<String> {
    sqlx::query_scalar("SELECT event_type FROM audit_log ORDER BY rowid")
        .fetch_all(s.db())
        .await
        .unwrap()
}

/// The answer without the print fields and the run-dependent values.
fn comparable(answer: &Value) -> Value {
    let mut v = fiscal_part(answer);
    let m = v.as_object_mut().unwrap();
    for key in ["request_id", "document_id", "fiscal_ts"] {
        m.remove(key);
    }
    v
}

#[tokio::test]
async fn the_same_commands_with_and_without_print_leave_the_same_ledger() {
    let plain = stand_with(false).await;
    let printing = stand_with(false).await;
    let (rp, rq) = (ingress(&plain), ingress(&printing));
    let mut sale_number = String::new();
    for step in 0..9 {
        let cmd = match step {
            0 => open("open"),
            1 => service_in("svc", 20000),
            2 | 3 => cash_sale("sale"),
            4 => x("x"),
            5 => cash_sale("sale-2"),
            6 => cash_return("ret", &sale_number),
            _ => z("z"),
        };
        let a = post(&rp, "", &cmd).await;
        let b = post(&rq, "?print=1&width=40", &cmd).await;
        assert!(a.get("print").is_none(), "{a}");
        assert!(b["print"].is_object(), "{b}");
        if cmd["command_type"] == "X_REPORT" {
            assert_eq!(a["turnover"], b["turnover"]);
            assert_eq!(a["cash_on_hand_kop"], b["cash_on_hand_kop"]);
        } else {
            assert_eq!(comparable(&a), comparable(&b), "{cmd}");
        }
        if step == 2 {
            sale_number = a["fiscal_id"].as_str().unwrap().to_string();
        }
    }
    assert_eq!(ledger(&plain).await, ledger(&printing).await);
    assert_eq!(audit_trail(&plain).await, audit_trail(&printing).await);
    assert_eq!(
        count(plain.db(), "SELECT COUNT(*) FROM ingress_inbox").await,
        count(printing.db(), "SELECT COUNT(*) FROM ingress_inbox").await
    );
    assert_eq!(plain.dps.sent(), printing.dps.sent());
}

// ── row 8: the barcode in the block ─────────────────────────────────────────

/// Apples ×1.5 at 40.00 with a barcode, bread at 35.00 without one (group 1), 95.00 cash.
fn barcode_sale(idem: &str) -> Value {
    command(
        "SELL",
        idem,
        Value::Null,
        json!({
            "direction": "SALE",
            "goods": [
                {"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                 "tax_group_1": 1, "tax_group_2": 0, "article_code": 303,
                 "barcode": "4820000000031"},
                {"name": "Хліб житній", "quantity_milli": 1000, "price_kopecks": 3500,
                 "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}
            ],
            "payments": [{"type": "CASH", "amount_kopecks": 9500}],
            "totals": {"sale_kopecks": 9500, "return_kopecks": 0},
        }),
    )
}

/// One apple-kilo back with its barcode (40.00 cash), naming the sale `of`.
fn barcode_return(idem: &str, of: &str) -> Value {
    command(
        "RETURN",
        idem,
        json!(of),
        json!({
            "direction": "RETURN",
            "goods": [{"name": "Яблука", "quantity_milli": 1000, "price_kopecks": 4000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 303,
                       "barcode": "4820000000031"}],
            "payments": [{"type": "CASH", "amount_kopecks": 4000}],
            "totals": {"sale_kopecks": 0, "return_kopecks": 4000},
        }),
    )
}

/// A block's barcode lines (trimmed) and the typed items that carry them.
fn block_barcodes(block: &Value) -> (Vec<String>, Vec<PrintItem>) {
    let lines: Vec<String> = serde_json::from_value(block["lines"].clone()).expect("lines");
    let items: Vec<PrintItem> = serde_json::from_value(block["items"].clone()).expect("items");
    (
        lines
            .iter()
            .map(|l| l.trim_end().to_string())
            .filter(|l| l.starts_with("ШК"))
            .collect(),
        items
            .into_iter()
            .filter(|i| matches!(i, PrintItem::Text { left, .. } if left.starts_with("ШК")))
            .collect(),
    )
}

/// The block's lines just before and just after its line `text`, spaces collapsed.
fn around(block: &Value, text: &str) -> (String, String) {
    let lines: Vec<String> = serde_json::from_value::<Vec<String>>(block["lines"].clone())
        .expect("lines")
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let at = lines
        .iter()
        .position(|l| l == text)
        .unwrap_or_else(|| panic!("`{text}` not in {lines:#?}"));
    (lines[at - 1].clone(), lines[at + 1].clone())
}

/// Row 8 (operator, 2026-12-13): with `print=1` the block of a sale, a return and an offline
/// sale carries the barcode of the item that has one — in `lines` and in `items`, at 29 and at
/// 40 characters — and nothing for the item without one; the reprint route the same.
#[tokio::test]
async fn the_print_block_carries_an_items_barcode_on_a_sale_a_return_and_an_offline_sale() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    post(&r, "", &open("open")).await;
    let want = (
        vec!["ШК 4820000000031".to_string()],
        vec![PrintItem::Text {
            left: "ШК 4820000000031".into(),
            right: None,
            align: prro_print::Align::Left,
            bold: false,
            wide: false,
        }],
    );

    // The sale, at 29 and (its replay) at 40.
    let sale = post(&r, "?print=1&width=29", &barcode_sale("sale")).await;
    let block = check_stamped(&s, &sale, "SALE", 29).await;
    assert_eq!(block_barcodes(&block), want, "29");
    let wide = post(&r, "?print=1&width=40", &barcode_sale("sale")).await;
    let block40 = check_stamped(&s, &wide, "SALE", 40).await;
    assert_eq!(block_barcodes(&block40), want, "40");
    // No UKTZED: the barcode right after the quantity line, the article code after it; the
    // bread (article code only) as before.
    for (b, w) in [(&block, 29), (&block40, 40)] {
        assert_eq!(
            around(b, "ШК 4820000000031"),
            ("1.500 x 40.00".to_string(), "303".to_string()),
            "{w}"
        );
        assert_eq!(around(b, "101").0, "1.000 x 35.00", "{w}");
    }
    keep_example("sale_with_barcode_40", &wide);

    // A sale without a barcode: no such line.
    let plain = post(&r, "?print=1", &cash_sale("plain")).await;
    assert_eq!(block_barcodes(&plain["print"]), (Vec::new(), Vec::new()));

    // The return.
    let number = sale["fiscal_id"].as_str().unwrap();
    let ret = post(&r, "?print=1", &barcode_return("ret", number)).await;
    let block = check_stamped(&s, &ret, "RETURN", 29).await;
    assert_eq!(block_barcodes(&block), want, "return");

    // The reprint route: the same.
    let (st, again) = get(&r, &format!("/v1/print/{FN}?number={number}&width=40")).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(block_barcodes(&again["print"]), want, "reprint");

    // Offline.
    go_offline_with_codes(&s).await;
    let off = post(&r, "?print=1&width=40", &barcode_sale("sale-off")).await;
    assert_eq!(off["issued_offline"], true, "{off}");
    let block = check_stamped(&s, &off, "SALE", 40).await;
    assert_eq!(block_barcodes(&block), want, "offline");
}

// ── the Z's figures on the reprint route (the parallel run's reconciliation) ─

#[tokio::test]
async fn a_reprinted_z_carries_its_figures_and_no_other_block_does() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    let p = format!("/v1/print/{FN}");

    post(&r, "", &open("open")).await;
    let sale = post(&r, "", &cash_sale("sale")).await;
    post(&r, "", &service_in("in", 10_000)).await;
    let (_, xr) = get(&r, &format!("{p}?x=1")).await;
    assert_eq!(xr["print"]["kind"], "X_REPORT", "{xr}");
    assert!(
        xr.get("z_report").is_none(),
        "an X report has no Z figures: {xr}"
    );
    let zed = post(&r, "?print=1", &z("z")).await;
    let xml = zed["report_xml"]
        .as_str()
        .expect("the Z answer's report_xml");
    assert!(xml.contains(r#"<NC NI="1" NO="0""#), "{xml}");
    let z_number = zed["fiscal_id"].as_str().unwrap();

    // By the latest Z and by its number: the stored XML, the closed shift's drawer (60.00 cash
    // sale + 100.00 service deposit, the shift opened at 0) and the mode it was opened in.
    let figures =
        json!({"report_xml": xml, "cash_in_safe_kop": 16_000, "opening_cash_mode": "RESET"});
    for sel in ["last_z=1".to_string(), format!("number={z_number}")] {
        let (st, v) = get(&r, &format!("{p}?{sel}")).await;
        assert_eq!(st, StatusCode::OK, "{sel}: {v}");
        assert_eq!(v["print"]["kind"], "Z_REPORT", "{sel}");
        assert_eq!(v["z_report"], figures, "{sel}");
    }

    // A sale, its own number looked up directly, the period report: no Z figures.
    let sale_number = sale["fiscal_id"].as_str().unwrap();
    for sel in [format!("number={sale_number}"), "last=1".to_string()] {
        let (st, v) = get(&r, &format!("{p}?{sel}")).await;
        assert_eq!(st, StatusCode::OK, "{sel}: {v}");
        assert!(v.get("z_report").is_none(), "{sel}: {v}");
    }
    assert_eq!(
        prro::services::printable::z_report_figures(s.db(), FN, sale_number)
            .await
            .unwrap(),
        None,
        "a sale's number is not a Z's"
    );
    let today = Utc::now()
        .with_timezone(&Kiev)
        .format("%Y-%m-%d")
        .to_string();
    let (_, period) = get(&r, &format!("{p}?period_from={today}&period_to={today}")).await;
    assert!(period.get("z_report").is_none(), "{period}");

    // The shift's own mode, and no drawer while its shift is not closed.
    sqlx::query(
        "UPDATE shifts SET opening_cash_mode = 'CARRY', state = 'CLOSING' WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(s.db())
    .await
    .unwrap();
    let (_, v) = get(&r, &format!("{p}?number={z_number}")).await;
    assert_eq!(
        v["z_report"],
        json!({"report_xml": xml, "cash_in_safe_kop": null, "opening_cash_mode": "CARRY"}),
        "{v}"
    );
}
