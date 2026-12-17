//! The excise WARNINGS (operator decision 2026-12-16 — "the product must protect the client where
//! it can": where the gateway reliably sees a fined violation it refuses; where it cannot know for
//! sure it WARNS without blocking).
//!
//! Over the console stand (the one production write path, real migrated databases, the default
//! tax table — `ГА` 4 and `ГБ` 5 are excise groups, `А` 1 and `ДА` 6 are not — a stub tax service
//! that accepts everything; nothing contacts a real server), at the register's REST listener:
//!
//! - W1 spirits (2208) without an excise stamp, only on a register selling by whole bottles only;
//! - W2 goods that look excisable sold in an ordinary group on a register not allowed to sell
//!   excisable goods;
//! - W3 an excise group used for goods whose code does not look excisable;
//! - each fires in its case and not in its neighbours'; a return is never warned; a code is
//!   compared by its first four digits with every whitespace removed;
//! - the receipt and its answer are the same with and without a warning; a retry adds nothing; a
//!   failing warning write leaves the receipt alone;
//! - the problem journal collapses the repeats into one row per (warning, heading) with a count
//!   and the last time; its page and `prro admin problems` say it in Ukrainian; the register's
//!   page names each; telemetry carries the heading and the count, never a goods name;
//! - the excise REFUSALS (each code) are the operator's in the problem journal, explained in
//!   Ukrainian — not "possible gateway defect".
//!
//! The warning rows are written after the answer, detached from it: a positive case waits for its
//! rows; a negative case is settled by a later receipt that IS warned (its row is awaited), so a
//! warning wrongly spawned for the earlier one would have landed first.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use admin_ui_common::{get, send, visible_text};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::Utc;
use console_stand::*;
use prro::admin_w4_z0::set_excise_sale_by;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::problems::journal::{Journal, Thresholds};
use prro::problems::{report, store, ProblemClass};
use prro::runtime::ingress::convert::EXCISE_LOOKING_HEADINGS;
use prro::runtime::ingress::server::{router, IngressState};
use prro::telemetry::build::{build, Inputs};
use prro::telemetry::TelemetryHandle;
use serde_json::{json, Value};
use tower::ServiceExt;

const W1: &str = "INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP";
const W2: &str = "INGRESS_EXCISE_WARNING_ORDINARY_GROUP";
const W3: &str = "INGRESS_EXCISE_WARNING_ORDINARY_CODE";
/// УКТ ЗЕД codes (synthetic goods; only the heading matters).
const SPIRITS: &str = "2208 40 00 00";
const WINE: &str = "2204 21 00 00";
const BEER: &str = "2203 00 10 00";
const TOBACCO: &str = "2402 20 90 00";
const BREAD: &str = "1905 90 90 00";
const STAMP: &str = "ABCD000001";
/// The goods names — synthetic; they must never leave the machine.
const SPIRITS_NAME: &str = "Горілка тестова";
const BREAD_NAME: &str = "Хліб тестовий";

// ── the register's REST listener ────────────────────────────────────────────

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

async fn post_raw(r: &Router, cmd: &Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/ingress/webcheck")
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

async fn post_ok(r: &Router, cmd: &Value) -> Value {
    let (status, v) = post_raw(r, cmd).await;
    assert_eq!(status, StatusCode::OK, "expected accepted: {v} <- {cmd}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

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

/// A line at 100.00 per unit in `group`, with a УКТ ЗЕД code (or none) and stamps.
fn line(name: &str, group: u8, code: Option<&str>, quantity_milli: u64, stamps: &[&str]) -> Value {
    let mut l = json!({"name": name, "quantity_milli": quantity_milli, "price_kopecks": 10000,
                       "tax_group_1": group, "tax_group_2": 0, "article_code": 7,
                       "excise_stamps": stamps});
    if let Some(code) = code {
        l["uktzed"] = json!(code);
    }
    l
}

/// One unit in `group` with `code`, no stamp.
fn unit(name: &str, group: u8, code: &str) -> Value {
    line(name, group, Some(code), 1000, &[])
}

fn total(lines: &[Value]) -> u64 {
    lines
        .iter()
        .map(|l| l["quantity_milli"].as_u64().unwrap() * 10000 / 1000)
        .sum()
}

/// A sale of `lines`, paid in cash.
fn sale(idem: &str, lines: Vec<Value>) -> Value {
    let total = total(&lines);
    command(
        "SELL",
        idem,
        json!({
            "direction": "SALE",
            "goods": lines,
            "payments": [{"type": "CASH", "amount_kopecks": total}],
            "totals": {"sale_kopecks": total, "return_kopecks": 0},
        }),
    )
}

/// A return of `lines`, paid back by card.
fn take_back(idem: &str, lines: Vec<Value>) -> Value {
    let total = total(&lines);
    command(
        "RETURN",
        idem,
        json!({
            "direction": "RETURN",
            "goods": lines,
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": total}],
            "totals": {"sale_kopecks": 0, "return_kopecks": total},
        }),
    )
}

async fn open_shift(r: &Router) {
    post_ok(
        r,
        &command(
            "SHIFT_OPEN",
            "open-1",
            json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}}),
        ),
    )
    .await;
}

/// The register's two excise settings (`None` keeps the one in force).
async fn set(s: &Stand, allowed: Option<bool>, whole_units_only: Option<bool>) {
    set_excise_sale_by(s.db(), FN, allowed, whole_units_only, None)
        .await
        .expect("the settings");
}

async fn assert_clean(s: &Stand) {
    let v = prro::db::invariant_scan::scan(s.db()).await.unwrap();
    assert!(v.is_empty(), "invariant_scan is clean: {v:#?}");
}

// ── the warning rows ────────────────────────────────────────────────────────

/// The excise warnings audited for the request `idem` so far: `(event, code)`, sorted. Each row
/// is the register's, a WARNING, and names the command and its key.
async fn of(s: &Stand, idem: &str) -> Vec<(String, String)> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, severity, event_type, event_payload_json FROM audit_log \
         WHERE event_type LIKE 'INGRESS!_EXCISE!_WARNING!_%' ESCAPE '!' \
           AND json_extract(event_payload_json, '$.idempotency_key') = ? ORDER BY audit_id",
    )
    .bind(idem)
    .fetch_all(s.db())
    .await
    .unwrap();
    let mut out: Vec<(String, String)> = rows
        .into_iter()
        .map(|(entity_type, entity_id, severity, event, payload)| {
            assert_eq!(
                (entity_type.as_str(), entity_id.as_str(), severity.as_str()),
                ("fiscal_number", FN, "WARNING")
            );
            let p: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                (p["fn"].as_str(), p["command_type"].as_str()),
                (Some(FN), Some("SELL"))
            );
            (event, p["code"].as_str().unwrap().to_string())
        })
        .collect();
    out.sort();
    out
}

/// Wait (up to 10 s) until `n` warnings of `idem` are audited — they are written after the answer,
/// detached from it — and return them.
async fn warnings_for(s: &Stand, idem: &str, n: usize) -> Vec<(String, String)> {
    for _ in 0..200 {
        let rows = of(s, idem).await;
        if rows.len() >= n {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "{n} warning(s) of {idem:?} never came: {:?}",
        of(s, idem).await
    );
}

fn pair(event: &str, code: &str) -> (String, String) {
    (event.to_string(), code.to_string())
}

/// Ring a sale that IS warned under the settings in force — W2 (tobacco in an ordinary group)
/// when the excise sale is not allowed, W3 (bread in an excise group) when it is — and wait for
/// its row: every warning of an earlier request has landed by then.
async fn settle(s: &Stand, r: &Router, allowed: bool, idem: &str) {
    let (cmd, expected) = if allowed {
        (
            sale(idem, vec![unit(BREAD_NAME, 5, BREAD)]),
            pair(W3, "1905"),
        )
    } else {
        (
            sale(idem, vec![unit("Сигарети", 1, TOBACCO)]),
            pair(W2, "2402"),
        )
    };
    post_ok(r, &cmd).await;
    assert_eq!(
        warnings_for(s, idem, 1).await,
        vec![expected],
        "the settling sale"
    );
}

// ── W1 ──────────────────────────────────────────────────────────────────────

/// W1: by whole bottles only, spirits without a stamp are warned (and issued); with a stamp, wine
/// (2204), a return, or a register pouring by the portion — nothing.
#[tokio::test]
async fn w1_spirits_without_a_stamp_are_warned_only_by_whole_bottles() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, Some(true), Some(true)).await;

    post_ok(&r, &sale("spirits", vec![unit(SPIRITS_NAME, 4, SPIRITS)])).await;
    assert_eq!(warnings_for(&s, "spirits", 1).await, vec![pair(W1, "2208")]);

    post_ok(
        &r,
        &sale(
            "stamped",
            vec![line(SPIRITS_NAME, 4, Some(SPIRITS), 1000, &[STAMP])],
        ),
    )
    .await;
    post_ok(&r, &sale("wine", vec![unit("Вино тестове", 4, WINE)])).await;
    post_ok(
        &r,
        &take_back("return", vec![unit(SPIRITS_NAME, 4, SPIRITS)]),
    )
    .await;
    settle(&s, &r, true, "settle-1").await;
    for idem in ["stamped", "wine", "return"] {
        assert!(
            of(&s, idem).await.is_empty(),
            "{idem}: {:?}",
            of(&s, idem).await
        );
    }

    // Not by whole bottles only (a venue pouring by the portion): nothing.
    set(&s, None, Some(false)).await;
    post_ok(
        &r,
        &sale(
            "portion",
            vec![line(SPIRITS_NAME, 4, Some(SPIRITS), 50, &[])],
        ),
    )
    .await;
    post_ok(&r, &sale("bottle", vec![unit(SPIRITS_NAME, 4, SPIRITS)])).await;
    settle(&s, &r, true, "settle-2").await;
    for idem in ["portion", "bottle"] {
        assert!(of(&s, idem).await.is_empty(), "{idem}");
    }
    assert_clean(&s).await;
}

// ── W2 ──────────────────────────────────────────────────────────────────────

/// W2: the excise sale not allowed (the default), goods that look excisable in an ordinary group
/// are warned (and issued) — a code with spaces and no-break spaces inside too; a code of three
/// digits, an excise group (refused, not warned), a return, or the sale allowed — nothing.
#[tokio::test]
async fn w2_excise_looking_goods_in_an_ordinary_group_are_warned_when_not_allowed() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;

    post_ok(&r, &sale("beer", vec![unit("Пиво тестове", 1, BEER)])).await;
    assert_eq!(warnings_for(&s, "beer", 1).await, vec![pair(W2, "2203")]);
    post_ok(
        &r,
        &sale(
            "spaced",
            vec![unit("Пиво тестове", 1, "2\u{a0}2 03\u{a0}00 10\u{a0}00")],
        ),
    )
    .await;
    assert_eq!(warnings_for(&s, "spaced", 1).await, vec![pair(W2, "2203")]);

    for (idem, code) in [("three", "220"), ("three-spaced", "2\u{a0}2 0")] {
        post_ok(&r, &sale(idem, vec![unit("Пиво тестове", 1, code)])).await;
    }
    let (status, v) = post_raw(&r, &sale("excise", vec![unit("Пиво тестове", 5, BEER)])).await;
    assert_eq!(
        (status, v["error_code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("EXCISE_SALE_NOT_ALLOWED")
        )
    );
    post_ok(
        &r,
        &take_back("return", vec![unit("Пиво тестове", 1, BEER)]),
    )
    .await;
    settle(&s, &r, false, "settle-1").await;
    for idem in ["three", "three-spaced", "excise", "return"] {
        assert!(of(&s, idem).await.is_empty(), "{idem}");
    }

    set(&s, Some(true), None).await;
    post_ok(&r, &sale("allowed", vec![unit("Пиво тестове", 1, BEER)])).await;
    settle(&s, &r, true, "settle-2").await;
    assert!(of(&s, "allowed").await.is_empty());
    assert_clean(&s).await;
}

// ── W3 ──────────────────────────────────────────────────────────────────────

/// W3: an excise group for goods whose code does not look excisable is warned (and issued) — a
/// code without four digits too, under no heading; each of the ten listed headings in an excise
/// group, or such a code in a group that is no excise group — nothing.
#[tokio::test]
async fn w3_an_excise_group_for_goods_that_do_not_look_excisable_is_warned() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, Some(true), None).await;

    post_ok(&r, &sale("bread", vec![unit(BREAD_NAME, 5, BREAD)])).await;
    assert_eq!(warnings_for(&s, "bread", 1).await, vec![pair(W3, "1905")]);
    post_ok(&r, &sale("short", vec![unit(BREAD_NAME, 4, "19")])).await;
    assert_eq!(warnings_for(&s, "short", 1).await, vec![pair(W3, "")]);

    for (n, heading) in EXCISE_LOOKING_HEADINGS.iter().enumerate() {
        let code = format!("{heading}\u{a0}00\u{a0}00");
        post_ok(
            &r,
            &sale(&format!("listed-{n}"), vec![unit("Товар", 5, &code)]),
        )
        .await;
    }
    post_ok(&r, &sale("levy", vec![unit(BREAD_NAME, 6, BREAD)])).await;
    settle(&s, &r, true, "settle-1").await;
    for n in 0..EXCISE_LOOKING_HEADINGS.len() {
        assert!(of(&s, &format!("listed-{n}")).await.is_empty(), "{n}");
    }
    assert!(of(&s, "levy").await.is_empty());
    assert_clean(&s).await;
}

// ── the receipt is untouched ────────────────────────────────────────────────

/// `(doc_type, state, lnd, total, fs_mode, server fiscal number, payload, payload hash)`.
type Doc = (
    String,
    String,
    i64,
    Option<i64>,
    String,
    Option<String>,
    String,
    String,
);

/// The register's one sale, and the inbox status, payload and hash of `idem`.
async fn issued(s: &Stand, idem: &str) -> Vec<String> {
    let doc: Doc = sqlx::query_as(
        "SELECT doc_type, state, lnd, total_sum_kop, fs_mode, server_fiscal_no, payload_json, \
                hex(payload_sha256_canonical) \
         FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    let inbox: (String, String, String) = sqlx::query_as(
        "SELECT status, payload_json, hex(payload_sha256_canonical) FROM ingress_inbox \
         WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(FN)
    .bind(idem)
    .fetch_one(s.db())
    .await
    .unwrap();
    vec![
        doc.0,
        doc.1,
        doc.2.to_string(),
        format!("{:?}", doc.3),
        doc.4,
        format!("{:?}", doc.5),
        doc.6,
        doc.7,
        inbox.0,
        inbox.1,
        inbox.2,
    ]
}

/// The answer without what differs between any two requests (its id, the document's id, the
/// tax service's confirmation time).
fn comparable(mut v: Value) -> Value {
    let o = v.as_object_mut().expect("an object");
    for volatile in ["request_id", "document_id", "fiscal_ts"] {
        o.remove(volatile);
    }
    v
}

/// The same sale on two registers alike but for "sale by whole bottles only": warned on one,
/// not on the other — the same answer, the same document, the same inbox row.
#[tokio::test]
async fn the_receipt_and_its_answer_are_the_same_with_and_without_a_warning() {
    let warned = stand_with(false).await;
    let quiet = stand_with(false).await;
    for (s, whole_units_only) in [(&warned, true), (&quiet, false)] {
        open_shift(&ingress(s)).await;
        set(s, Some(true), Some(whole_units_only)).await;
    }
    let cmd = sale("same", vec![unit(SPIRITS_NAME, 4, SPIRITS)]);
    let a = post_ok(&ingress(&warned), &cmd).await;
    let b = post_ok(&ingress(&quiet), &cmd).await;
    assert_eq!(comparable(a), comparable(b), "the same answer");
    assert_eq!(
        issued(&warned, "same").await,
        issued(&quiet, "same").await,
        "the same document"
    );

    assert_eq!(
        warnings_for(&warned, "same", 1).await,
        vec![pair(W1, "2208")]
    );
    settle(&quiet, &ingress(&quiet), true, "settle").await;
    assert!(of(&quiet, "same").await.is_empty());
    assert_clean(&warned).await;
    assert_clean(&quiet).await;
}

/// A retry of a warned sale (answered from the inbox with its document) and a conflicting reuse
/// of its key add no warning.
#[tokio::test]
async fn a_retry_adds_no_warning() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;

    let cmd = sale("once", vec![unit("Пиво тестове", 1, BEER)]);
    let first = post_ok(&r, &cmd).await;
    assert_eq!(warnings_for(&s, "once", 1).await, vec![pair(W2, "2203")]);
    let again = post_ok(&r, &cmd).await;
    assert_eq!(again["document_id"], first["document_id"], "{again}");
    let (status, _) = post_raw(
        &r,
        &sale("once", vec![line("Пиво тестове", 1, Some(BEER), 2000, &[])]),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    settle(&s, &r, false, "settle").await;
    assert_eq!(of(&s, "once").await, vec![pair(W2, "2203")], "still one");
    assert_clean(&s).await;
}

/// A warning write that fails (the database refuses it) is logged — its message names no goods —
/// and the receipt is issued as ever; once the database takes the rows again, they land.
#[tokio::test]
async fn a_failing_warning_write_leaves_the_receipt_alone() {
    use tracing_subscriber::layer::SubscriberExt;
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(prro::telemetry::logs::ErrorCountLayer),
    );
    prro::telemetry::logs::set_keep_messages(true);
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    sqlx::query(
        "CREATE TRIGGER refuse_excise_warnings BEFORE INSERT ON audit_log \
         WHEN NEW.event_type LIKE 'INGRESS!_EXCISE!_WARNING!_%' ESCAPE '!' \
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
    )
    .execute(s.db())
    .await
    .unwrap();

    let v = post_ok(
        &r,
        &sale("refused-write", vec![unit("Пиво тестове", 1, BEER)]),
    )
    .await;
    assert_eq!(v["document_state"], "ACK", "{v}");
    let failed = || {
        prro::telemetry::logs::snapshot().into_iter().find(|site| {
            site.location.contains("runtime/ingress/handler.rs")
                && site
                    .last_message
                    .as_deref()
                    .is_some_and(|m| m.contains("excise warning audit append failed"))
        })
    };
    let mut site = None;
    for _ in 0..200 {
        site = failed();
        if site.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let site = site.expect("the failed write is logged");
    assert_eq!((site.level, site.count), ("WARN", 1));
    assert!(
        !site.last_message.unwrap_or_default().contains("Пиво"),
        "the log names no goods"
    );
    assert!(of(&s, "refused-write").await.is_empty());

    sqlx::query("DROP TRIGGER refuse_excise_warnings")
        .execute(s.db())
        .await
        .unwrap();
    post_ok(&r, &sale("next", vec![unit("Пиво тестове", 1, BEER)])).await;
    assert_eq!(warnings_for(&s, "next", 1).await, vec![pair(W2, "2203")]);
    let sales: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL' \
         AND state = 'ACK'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(sales, 2);
    assert_clean(&s).await;
}

// ── the problem journal, its page, telemetry ────────────────────────────────

async fn journal_rows(s: &Stand, kind: &str) -> Vec<store::ProblemRow> {
    store::list(s.db(), Some(FN))
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == kind)
        .collect()
}

/// Repeats of a warning on a register collapse into ONE journal row per heading with a count
/// and the last time (class "the operator has to act"); the journal page and `prro admin
/// problems` say it in Ukrainian, the register's page names each warning; telemetry, at either
/// consent level, carries the warning's kind, heading and count — never a goods name.
#[tokio::test]
async fn the_journal_counts_the_repeats_in_one_row_and_says_it_in_ukrainian() {
    let s = stand().await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, Some(true), Some(true)).await;
    let mut journal = Journal::new(
        s.db().clone(),
        Thresholds::from_cfg(&prro::config::ProblemsCfg::default()),
        Arc::new(prro::services::time_budget::SystemClock),
    );

    for n in 0..3 {
        let idem = format!("spirits-{n}");
        post_ok(&r, &sale(&idem, vec![unit(SPIRITS_NAME, 4, SPIRITS)])).await;
        warnings_for(&s, &idem, 1).await;
    }
    post_ok(&r, &sale("bread", vec![unit(BREAD_NAME, 5, BREAD)])).await;
    warnings_for(&s, "bread", 1).await;
    journal.tick().await.unwrap();

    let w1 = journal_rows(&s, W1).await;
    assert_eq!(w1.len(), 1, "{w1:#?}");
    assert_eq!(
        (w1[0].source.as_str(), w1[0].code.as_str(), w1[0].count),
        ("AUDIT", "2208", 3)
    );
    assert_eq!(w1[0].class(), ProblemClass::OperatorAction);
    let w3 = journal_rows(&s, W3).await;
    assert_eq!(w3.len(), 1);
    assert_eq!((w3[0].code.as_str(), w3[0].count), ("1905", 1));

    // Two more (one with no-break spaces in its code): the same row.
    for (n, code) in [(3, SPIRITS), (4, "2208\u{a0}60\u{a0}00\u{a0}00")] {
        let idem = format!("spirits-{n}");
        post_ok(&r, &sale(&idem, vec![unit(SPIRITS_NAME, 4, code)])).await;
        warnings_for(&s, &idem, 1).await;
    }
    journal.tick().await.unwrap();
    let w1 = journal_rows(&s, W1).await;
    assert_eq!(w1.len(), 1, "{w1:#?}");
    assert_eq!(w1[0].count, 5);
    let last: String =
        sqlx::query_scalar("SELECT MAX(created_at) FROM audit_log WHERE event_type = ?")
            .bind(W1)
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(w1[0].last_seen_at, last, "the last time");
    assert_eq!(journal_rows(&s, W3).await[0].count, 1);

    // The journal page, filtered by the register.
    let (cookie, _) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/problemy?kasa={FN}"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    let text = visible_text(&page.body);
    assert!(
        text.contains(
            "Попередження, чек видано: рядок «код 2208…» без акцизної марки на касі, що продає \
             лише цілими пляшками."
        ),
        "{text}"
    );
    // One row: the kind and code under the explanation, then the register, then the count.
    assert!(
        page.body.contains(&format!(
            "<div class=\"small mono\">{W1} · 2208</div></td>\
             <td class=\"mono\">{FN}</td><td class=\"num\">5</td>"
        )),
        "the register, the heading and the count: {}",
        page.body
    );
    assert!(
        text.contains("рядок «код 1905…» в акцизній податковій групі, але код не схожий на"),
        "{text}"
    );
    // `prro admin problems` prints the same.
    let cli = report::text(&report::load(s.db(), Some(FN)).await.unwrap());
    assert!(
        cli.contains(&format!("каса {FN} · {W1} (2208) · 5 раз(и)"))
            && cli.contains("рядок «код 2208…» без акцизної марки"),
        "{cli}"
    );
    // The register's page names the warning in its journal.
    let register = send(&s.router, get(&format!("/kasa/{FN}"), Some(&cookie))).await;
    assert!(
        visible_text(&register.body)
            .contains("попередження, чек видано: спиртне без акцизної марки на касі"),
        "{}",
        visible_text(&register.body)
    );

    // Telemetry, either consent level: the kind, the heading and the count — no goods name.
    for level in [1u8, 2] {
        let handle = TelemetryHandle::new(&s.cfg, Arc::new(tokio::sync::Notify::new()), Utc::now());
        let built = build(
            s.db(),
            Inputs {
                handle: &handle,
                level,
                now: Utc::now(),
                refusals_before: &BTreeMap::new(),
                clock: None,
            },
        )
        .await
        .unwrap();
        let text = String::from_utf8(built.json.clone()).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let problems = v["problems"].as_array().expect("problems");
        for (kind, code, count) in [(W1, "2208", 5), (W3, "1905", 1)] {
            let p = problems
                .iter()
                .find(|p| p["kind"] == kind)
                .unwrap_or_else(|| panic!("{kind} at level {level}: {text}"));
            assert_eq!(
                (
                    p["source"].as_str(),
                    p["class"].as_str(),
                    p["code"].as_str(),
                    p["count"].as_u64()
                ),
                (
                    Some("AUDIT"),
                    Some("OPERATOR_ACTION"),
                    Some(code),
                    Some(count)
                ),
                "level {level}"
            );
            assert!(p["document"].is_null(), "tied to no document: {p}");
            let shown = p.to_string();
            assert!(!shown.contains(SPIRITS_NAME) && !shown.contains(BREAD_NAME));
            let cases = v["cases"].as_array().cloned().unwrap_or_default();
            assert!(
                cases
                    .iter()
                    .all(|c| c["problem_fingerprint"] != p["fingerprint"]),
                "no case for a warning"
            );
        }
        if level == 1 {
            for name in [SPIRITS_NAME, BREAD_NAME] {
                assert!(!text.contains(name), "{name:?} must not leave at level 1");
            }
        }
    }
}

// ── the excise refusals in the problem journal ──────────────────────────────

/// `cmd` is refused with `code`; after one tick of the journal the refusal is there twice — as
/// the refusal answered to the till program (`REFUSAL`) and as its audit row (`AUDIT`,
/// `audit_kind`) — each of class "the operator has to act" (the shop's catalogue or the
/// register's settings need attention), never "possible gateway defect", and each explained in
/// Ukrainian with `phrase`.
async fn refusal_is_the_operators(
    s: &Stand,
    r: &Router,
    cmd: &Value,
    code: &str,
    audit_kind: &str,
    phrase: &str,
) {
    let (status, v) = post_raw(r, cmd).await;
    assert_eq!(
        (status, v["error_code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(code)),
        "{v}"
    );
    let mut journal = Journal::new(
        s.db().clone(),
        Thresholds::from_cfg(&prro::config::ProblemsCfg::default()),
        Arc::new(prro::services::time_budget::SystemClock),
    );
    journal.tick().await.unwrap();
    let rows: Vec<store::ProblemRow> = store::list(s.db(), Some(FN))
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.code == code)
        .collect();
    let mut got: Vec<(String, String, ProblemClass)> = rows
        .iter()
        .map(|row| (row.source.clone(), row.kind.clone(), row.class()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            (
                "AUDIT".to_string(),
                audit_kind.to_string(),
                ProblemClass::OperatorAction
            ),
            (
                "REFUSAL".to_string(),
                "INGRESS_REFUSED".to_string(),
                ProblemClass::OperatorAction
            ),
        ],
        "{code}"
    );
    for line in report::lines(&rows) {
        assert!(
            line.explanation.starts_with("Відмова, чек не видано: ")
                && line.explanation.contains(phrase),
            "{code} / {}: {}",
            line.kind,
            line.explanation
        );
    }
}

#[tokio::test]
async fn the_refusal_of_an_excise_sale_not_allowed_is_the_operators() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    refusal_is_the_operators(
        &s,
        &r,
        &sale("refused", vec![unit("Пиво тестове", 5, BEER)]),
        "EXCISE_SALE_NOT_ALLOWED",
        "INGRESS_EXCISE_REFUSED",
        "продаж підакцизних товарів на цій касі не дозволено",
    )
    .await;
}

#[tokio::test]
async fn the_refusal_of_an_excise_line_without_its_code_is_the_operators() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, Some(true), None).await;
    refusal_is_the_operators(
        &s,
        &r,
        &sale("refused", vec![line("Пиво тестове", 5, None, 1000, &[])]),
        "EXCISE_UKTZED_REQUIRED",
        "INGRESS_EXCISE_REFUSED",
        "без коду УКТ ЗЕД",
    )
    .await;
}

#[tokio::test]
async fn the_refusal_of_a_stamp_that_is_not_a_stamp_is_the_operators() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    refusal_is_the_operators(
        &s,
        &r,
        &sale(
            "refused",
            vec![line(SPIRITS_NAME, 1, Some(SPIRITS), 1000, &["abcd000001"])],
        ),
        "EXCISE_STAMP_INVALID",
        "INGRESS_EXCISE_STAMP_REFUSED",
        "4 латинських великих літер і 6 цифр",
    )
    .await;
}

#[tokio::test]
async fn the_refusal_of_a_stamp_given_twice_is_the_operators() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    refusal_is_the_operators(
        &s,
        &r,
        &sale(
            "refused",
            vec![line(SPIRITS_NAME, 1, Some(SPIRITS), 2000, &[STAMP, STAMP])],
        ),
        "EXCISE_STAMP_REPEATED",
        "INGRESS_EXCISE_STAMP_REFUSED",
        "двічі",
    )
    .await;
}

#[tokio::test]
async fn the_refusal_of_stamps_not_one_per_bottle_is_the_operators() {
    let s = stand_with(false).await;
    let r = ingress(&s);
    open_shift(&r).await;
    set(&s, None, Some(true)).await;
    refusal_is_the_operators(
        &s,
        &r,
        &sale(
            "refused",
            vec![line(SPIRITS_NAME, 1, Some(SPIRITS), 2000, &[STAMP])],
        ),
        "EXCISE_STAMP_COUNT_MISMATCH",
        "INGRESS_EXCISE_STAMP_REFUSED",
        "лише цілими пляшками",
    )
    .await;
}
