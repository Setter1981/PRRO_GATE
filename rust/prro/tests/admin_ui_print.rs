//! Receipt printing, slice B1 — the admin UI's print page, driven through the REAL admin router
//! over the console stand: documents issued through the ONE production write path (the
//! register's REST listener router, a stub tax service), real migrated databases.
//!
//! What is pinned:
//! - every kind (sale, return, service in, cash advance, Z, X, period, last receipt, last Z)
//!   prints as a STANDALONE page: its title, its number, every text line of the print block the
//!   register software gets for the same document, the QR whose link is `link_for` of the
//!   document (no QR where the document carries none), no admin chrome, the print page's own CSP;
//! - the shift opening and an offline session's begin and end print under their own tab titles;
//!   every text line carries the bold / centred mark its print item has;
//! - refusals: signed out → sign-in; unknown / malformed / foreign document, unknown register →
//!   404; not issued → 409 with its code; bad dates → 400; no open shift for the X → 404;
//! - the roll: `w` beats the stored setting, the stored setting beats the default, a bad `w` is a
//!   400; `auto=1` adds the print-on-load script and nothing else does; `copy=1` the mark;
//! - the footer from the stored settings, escaped; the 1C block carries the same footer;
//! - the entry points: receipt, shift, period and console pages carry the print link, and the
//!   console's result carries `auto=1` when the register prints console documents at once.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, Resp, HOST};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::admin_ui::html::esc;
use prro::admin_ui::print::AUTO_PRINT_TAG;
use prro::admin_ui::security::{CSP, PRINT_CSP};
use prro::db::models::enums::{FiscalMode, Protocol};
use prro::db::models::ids::DriverId;
use prro::db::repositories::fiscal_number_config as fn_cfg;
use prro::db::repositories::print_settings::{self, StoredPrintSettings};
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::offline_sync::return_online_probe;
use prro::services::print_view::{document_view, Selector};
use prro::services::printable::{self, document_id_from_hex, PrintSource};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use prro_print::{link_for, render_item, Align, Paper, PrintItem, Width};
use serde_json::{json, Value};
use tower::ServiceExt;

/// A second register of the gateway, with the same default tax table.
const OTHER: &str = "4000000066";

// ── issuing documents through the register's REST listener ──────────────────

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

/// `POST /v1/ingress/webcheck` with `cmd`; the command must succeed.
async fn issue(r: &Router, cmd: &Value) -> Value {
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
    let v: Value = serde_json::from_slice(&bytes).expect("JSON answer");
    assert_eq!(status, StatusCode::OK, "{cmd}: {v}");
    assert_eq!(v["ok"], true, "{v}");
    v
}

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

/// 200.00 paid out to a cardholder, with the terminal's slip.
fn cash_advance(idem: &str) -> Value {
    command(
        "CASH_ADVANCE_EPZ",
        idem,
        Value::Null,
        json!({
            "direction": "SALE",
            "goods": [],
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": 20000, "acquirer_slip": {
                "payment_form_index": 2, "merchant_id": "M0000001", "terminal_id": "T0000001",
                "operation_type": "ВИДАЧА ГОТІВКИ", "pan": "4111XXXXXXXX1111",
                "approval_code": "123456", "payment_system": "ПС-ПРИКЛАД",
                "transaction_code": "000000000002", "fee_kopecks": 0,
                "cashier_signature_placeholder": false,
                "cardholder_signature_placeholder": false}}],
            "totals": {"sale_kopecks": 0, "return_kopecks": 0},
        }),
    )
}

// ── reading the pages ───────────────────────────────────────────────────────

async fn page(s: &Stand, cookie: &str, path: &str) -> Resp {
    send(&s.router, get(path, Some(cookie))).await
}

fn hex_id(answer: &Value) -> String {
    answer["document_id"]
        .as_str()
        .expect("document_id")
        .to_string()
}

fn doc_id(answer: &Value) -> [u8; 16] {
    document_id_from_hex(&hex_id(answer)).expect("a document id")
}

fn doc_path(answer: &Value) -> String {
    format!("/kasa/{FN}/chek/{}/druk", hex_id(answer))
}

fn number(answer: &Value) -> String {
    answer["fiscal_id"].as_str().expect("fiscal_id").to_string()
}

/// The value of attribute `name` on the page's `<body>`.
fn body_attr(r: &Resp, name: &str) -> String {
    let marker = format!("{name}=\"");
    let at = r.body.find(&marker).unwrap_or_else(|| panic!("no {name}")) + marker.len();
    r.body[at..at + r.body[at..].find('"').unwrap()].to_string()
}

/// `GET path` signed in, with the browser's `Sec-Fetch-Site` header when given.
async fn fetched(s: &Stand, cookie: &str, path: &str, site: Option<&str>) -> Resp {
    let mut b = Request::get(path)
        .header(header::HOST, HOST)
        .header(header::COOKIE, cookie);
    if let Some(v) = site {
        b = b.header("sec-fetch-site", v);
    }
    send(&s.router, b.body(Body::empty()).unwrap()).await
}

/// The browser tab's title of each kind's page — pinned here, independently of the page's own
/// table, so a kind the page does not know (the «документ» fallback) is caught.
fn page_title(kind: &str) -> &'static str {
    match kind {
        "SALE" => "чек",
        "RETURN" => "видатковий чек",
        "SERVICE_IN" => "службове внесення",
        "SERVICE_OUT" => "службова видача",
        "CASH_ADVANCE" => "видача готівки",
        "Z_REPORT" => "Z-звіт",
        "X_REPORT" => "X-звіт",
        "PERIOD_REPORT" => "звіт за період",
        "SHIFT_OPEN" => "відкриття зміни",
        "OFFLINE_BEGIN" | "OFFLINE_END" => "офлайн-режим",
        other => panic!("no page title pinned for {other}"),
    }
}

/// What every print page is: the kind, its tab title, the title line, no admin chrome, the
/// print CSP, the «Друк» script and no print-on-load unless asked.
fn standalone(r: &Resp, kind: &str, title: &str) {
    assert_eq!(r.status, StatusCode::OK, "{kind}: {}", r.body);
    assert_eq!(body_attr(r, "data-kind"), kind);
    assert!(
        r.body
            .contains(&format!("<title>Друк: {}</title>", page_title(kind))),
        "{kind}: tab title in {}",
        r.body
    );
    assert!(
        r.body.contains(title),
        "{kind}: title {title:?} in {}",
        r.body
    );
    for chrome in [
        "class=\"top\"",
        "/static/app.css",
        "action=\"/logout\"",
        "адміністрування",
    ] {
        assert!(!r.body.contains(chrome), "{kind}: admin chrome {chrome:?}");
    }
    assert_eq!(
        r.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap(),
        PRINT_CSP
    );
    assert!(r
        .body
        .contains("<script src=\"/static/druk/druk.js\" defer></script>"));
    assert!(r.body.contains("id=\"druk\">Друк</button>"));
    assert!(
        !r.body.contains("/static/druk/auto.js"),
        "{kind}: no print-on-load unless asked"
    );
}

/// The page shows every text line of the print block the register software gets for the same
/// document at the same width (`printable::build`, the slice-A route's own function).
async fn same_lines_as_the_block(s: &Stand, r: &Resp, source: &PrintSource, width: Width) {
    assert_eq!(body_attr(r, "data-chars"), width.chars().to_string());
    let b = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        source,
        Some(width),
        chrono::Utc::now(),
    )
    .await
    .expect("the print block");
    let mut seen = 0;
    for line in &b.lines {
        let t = line.trim();
        if t.is_empty() || t.chars().all(|c| c == '-') {
            continue;
        }
        assert!(r.body.contains(&esc(line)), "line {line:?} not on the page");
        seen += 1;
    }
    assert!(seen > 5, "a real document: {seen} lines");
}

/// The page's QR carries the document's check link (`link_for` of its view).
async fn qr_is_the_link(s: &Stand, r: &Resp, answer: &Value) {
    let doc = document_view(s.db(), s.app.db_secure(), FN, &Selector::Id(doc_id(answer)))
        .await
        .expect("the view");
    let link = link_for(&doc, FN).expect("a receipt has a link");
    assert!(link.contains(&format!("id={}&", number(answer))), "{link}");
    assert_eq!(r.body.matches("<svg").count(), 1, "one QR");
    assert!(
        r.body.contains(&format!("data-link=\"{}\"", esc(&link))),
        "the QR's link is the document's: {link}"
    );
}

async fn store(s: &Stand, settings: StoredPrintSettings) {
    prro::db::tx::with_immediate(s.db(), move |tx| {
        Box::pin(async move {
            print_settings::upsert(tx, FN, &settings, "2026-12-13T00:00:00+00:00").await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .expect("print settings stored");
}

async fn set_state(s: &Stand, answer: &Value, state: &str) {
    sqlx::query("UPDATE fiscal_documents SET state = ? WHERE lower(hex(document_id)) = ?")
        .bind(state)
        .bind(hex_id(answer).to_lowercase())
        .execute(s.db())
        .await
        .unwrap();
}

/// The latest document of `doc_type` (lower-case hex id).
async fn latest(s: &Stand, doc_type: &str) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = ? ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(s.db())
    .await
    .unwrap_or_else(|e| panic!("no {doc_type}: {e}"))
}

// ── every kind ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_kind_prints_as_a_standalone_page_with_its_number_and_its_qr() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, _) = sign_in(&s.router).await;

    issue(&r, &open("open")).await;
    let svc = issue(&r, &service_in("svc", 50000)).await;
    let svc_out = issue(
        &r,
        &command("SERVICE_OUT", "svc-out", Value::Null, totals_only(0, 10000)),
    )
    .await;
    let sale = issue(&r, &cash_sale("sale")).await;
    let ret = issue(&r, &cash_return("ret", &number(&sale))).await;
    let adv = issue(&r, &cash_advance("adv")).await;

    for (answer, kind, title, qr) in [
        (&sale, "SALE", "ТЕСТОВИЙ ЧЕК", true),
        (&ret, "RETURN", "ВИДАТКОВИЙ ЧЕК", true),
        (&svc, "SERVICE_IN", "С Л У Ж Б О В И Й", false),
        (&svc_out, "SERVICE_OUT", "С Л У Ж Б О В И Й", false),
        (&adv, "CASH_ADVANCE", "ТЕСТОВИЙ ЧЕК", true),
    ] {
        let p = page(&s, &cookie, &doc_path(answer)).await;
        standalone(&p, kind, title);
        assert!(p.body.contains(&esc(&number(answer))), "{kind}: its number");
        let source = PrintSource::Stored(Selector::Id(doc_id(answer)));
        same_lines_as_the_block(&s, &p, &source, Width::PAPER_58).await;
        if qr {
            qr_is_the_link(&s, &p, answer).await;
        } else {
            assert!(!p.body.contains("<svg"), "{kind}: no QR");
        }
    }

    // The X report of the open shift: not a document, no number, no QR.
    let x = page(&s, &cookie, &format!("/kasa/{FN}/druk/x")).await;
    standalone(&x, "X_REPORT", "X ЗВІТ");
    assert!(!x.body.contains("<svg"));

    // The last receipt is the return.
    let last = page(&s, &cookie, &format!("/kasa/{FN}/druk/ostannii")).await;
    standalone(&last, "RETURN", "ВИДАТКОВИЙ ЧЕК");
    assert!(last.body.contains(&esc(&number(&ret))));

    // Z, by its id and as the last Z.
    let zed = issue(&r, &z("z")).await;
    let zp = page(&s, &cookie, &doc_path(&zed)).await;
    standalone(&zp, "Z_REPORT", "Z ЗВІТ #");
    assert!(zp.body.contains(&esc(&number(&zed))));
    assert!(!zp.body.contains("<svg"));
    let z_source = PrintSource::Stored(Selector::Id(doc_id(&zed)));
    same_lines_as_the_block(&s, &zp, &z_source, Width::PAPER_58).await;
    let last_z = page(&s, &cookie, &format!("/kasa/{FN}/druk/ostannii-z")).await;
    standalone(&last_z, "Z_REPORT", "Z ЗВІТ #");
    assert!(last_z.body.contains(&esc(&number(&zed))));

    // The period report of today, with the dates and without them (today).
    let today = chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Kiev)
        .date_naive();
    for path in [
        format!("/kasa/{FN}/zvit/druk?from={today}&to={today}"),
        format!("/kasa/{FN}/zvit/druk"),
    ] {
        let p = page(&s, &cookie, &path).await;
        standalone(&p, "PERIOD_REPORT", "ПЕРІОДИЧНИЙ ЗВІТ");
        assert!(!p.body.contains("<svg"));
        assert!(
            p.body.contains(&esc(&format!(
                "/kasa/{FN}/zvit/druk?w=80&from={today}&to={today}"
            ))),
            "the switch keeps the period: {path}"
        );
    }

    // After the Z no shift is open: the X is refused with its code, not a 500.
    let x_after = page(&s, &cookie, &format!("/kasa/{FN}/druk/x")).await;
    assert_eq!(x_after.status, StatusCode::NOT_FOUND, "{}", x_after.body);
    assert!(x_after.body.contains("no_open_shift"));
    assert!(!x_after.body.contains("data-kind"));
}

/// Offline codes, then the register goes offline (the tax service is unreachable).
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
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(s.db())
                .await
                .unwrap();
        if mode == "ONLINE" {
            return;
        }
    }
    panic!("the drain did not bring the register back ONLINE");
}

/// The service documents print too, each under its own tab title: the shift opening, and the
/// begin (minted by the first offline sale) and end (minted by the drain) of an offline session.
#[tokio::test]
async fn the_shift_open_and_offline_documents_print_under_their_own_tab_titles() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, _) = sign_in(&s.router).await;
    let path = |id: String| format!("/kasa/{FN}/chek/{id}/druk");

    issue(&r, &open("open")).await;
    let opened = page(&s, &cookie, &path(latest(&s, "SHIFT_OPEN").await)).await;
    standalone(&opened, "SHIFT_OPEN", "ВІДКРИТТЯ ЗМІНИ ПРРО");
    assert!(opened.body.contains("<title>Друк: відкриття зміни</title>"));

    go_offline_with_codes(&s).await;
    issue(&r, &cash_sale("sale-off")).await;
    let begin = page(
        &s,
        &cookie,
        &path(latest(&s, "OFFLINE_SESSION_BEGIN").await),
    )
    .await;
    standalone(&begin, "OFFLINE_BEGIN", "ПОЧАТОК ПЕРЕВЕДЕННЯ");
    assert!(begin.body.contains("<title>Друк: офлайн-режим</title>"));

    link_returns_and_drain(&s).await;
    let end = page(&s, &cookie, &path(latest(&s, "OFFLINE_SESSION_END").await)).await;
    standalone(&end, "OFFLINE_END", "ЗАВЕРШЕННЯ РЕЖИМУ ОФЛАЙН");
    assert!(end.body.contains("<title>Друк: офлайн-режим</title>"));
}

/// Each text item of the print block is one `<div>` marked as the block places it: `t`, then
/// `b` when bold and `c` when centred. A sale has centred lines and lines that are not, so a
/// mark given to every line or to none is caught.
#[tokio::test]
async fn each_text_line_is_marked_bold_and_centred_as_the_block_places_it() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, _) = sign_in(&s.router).await;
    issue(&r, &open("open")).await;
    let sale = issue(&r, &cash_sale("sale")).await;
    let p = page(&s, &cookie, &doc_path(&sale)).await;
    standalone(&p, "SALE", "ТЕСТОВИЙ ЧЕК");

    let block = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::Stored(Selector::Id(doc_id(&sale))),
        Some(Width::PAPER_58),
        chrono::Utc::now(),
    )
    .await
    .expect("the print block");
    let (mut centred, mut not_centred) = (0, 0);
    for item in &block.items {
        let PrintItem::Text { align, bold, .. } = item else {
            continue;
        };
        let class = match (*bold, *align) {
            (false, Align::Center) => "t c",
            (true, Align::Center) => "t b c",
            (false, _) => "t",
            (true, _) => "t b",
        };
        if *align == Align::Center {
            centred += 1;
        } else {
            not_centred += 1;
        }
        let div = format!(
            "<div class=\"{class}\">{}</div>",
            esc(&render_item(item, Width::PAPER_58).join("\n"))
        );
        assert!(p.body.contains(&div), "{div} is not on the page");
    }
    assert!(
        centred > 0 && not_centred > 0,
        "{centred} centred lines, {not_centred} not centred"
    );
}

// ── refusals and access ─────────────────────────────────────────────────────

#[tokio::test]
async fn refusals_signed_out_unknown_foreign_and_not_issued() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, _) = sign_in(&s.router).await;
    issue(&r, &open("open")).await;
    let sale = issue(&r, &cash_sale("sale")).await;
    let path = doc_path(&sale);

    // Signed out: the sign-in page, for every print route.
    for p in [
        path.clone(),
        format!("/kasa/{FN}/druk/x"),
        format!("/kasa/{FN}/druk/ostannii"),
        format!("/kasa/{FN}/druk/ostannii-z"),
        format!("/kasa/{FN}/zvit/druk"),
    ] {
        let resp = send(&s.router, get(&p, None)).await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{p}: {}", resp.body);
        assert_eq!(
            resp.location(),
            Some(format!("/login?next={p}").as_str()),
            "{p}"
        );
        assert!(!resp.body.contains("data-kind"), "{p}");
    }

    // Unknown document, malformed id, unknown register: the admin UI's 404.
    for p in [
        format!("/kasa/{FN}/chek/{}/druk", "ab".repeat(16)),
        format!("/kasa/{FN}/chek/zz/druk"),
        format!("/kasa/4999999999/chek/{}/druk", hex_id(&sale)),
    ] {
        let resp = page(&s, &cookie, &p).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{p}: {}", resp.body);
        assert!(!resp.body.contains("data-kind"), "{p}");
    }

    // A document of THIS register asked for under ANOTHER register's address: not found, and
    // nothing of it is shown (the other register has the same tax table, so nothing else
    // would stop the page).
    fn_cfg::insert(
        s.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: OTHER.into(),
            tax_number: "87654321".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: false,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("another register");
    prro::runtime::bootstrap::bootstrap_fn_defaults(s.app.db_secure(), OTHER)
        .await
        .expect("its tax table");
    let foreign = page(
        &s,
        &cookie,
        &format!("/kasa/{OTHER}/chek/{}/druk", hex_id(&sale)),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND, "{}", foreign.body);
    assert!(
        foreign.body.contains("document_not_found"),
        "{}",
        foreign.body
    );
    assert!(!foreign.body.contains(&number(&sale)));
    assert!(!foreign.body.contains("data-kind"));
    // The same document under its own register prints.
    assert_eq!(page(&s, &cookie, &path).await.status, StatusCode::OK);

    // A document that is not issued: 409 with the refusal's code, never a 500.
    let sale2 = issue(&r, &cash_sale("sale2")).await;
    set_state(&s, &sale2, "REJECTED").await;
    let refused = page(&s, &cookie, &doc_path(&sale2)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert!(refused.body.contains("not_issued"), "{}", refused.body);
    assert!(!refused.body.contains("data-kind"));

    // Bad period dates: 400.
    for q in ["?from=2026-12-10&to=2026-12-01", "?from=12.12.2026"] {
        let resp = page(&s, &cookie, &format!("/kasa/{FN}/zvit/druk{q}")).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{q}: {}", resp.body);
    }
    // No Z yet: the last Z is not found.
    let no_z = page(&s, &cookie, &format!("/kasa/{FN}/druk/ostannii-z")).await;
    assert_eq!(no_z.status, StatusCode::NOT_FOUND, "{}", no_z.body);
}

// ── the roll, auto-print, the copy mark, the assets, the policy ─────────────

#[tokio::test]
async fn the_roll_follows_w_then_the_stored_setting_then_the_default_and_only_auto_prints() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, _) = sign_in(&s.router).await;
    issue(&r, &open("open")).await;
    let sale = issue(&r, &cash_sale("sale")).await;
    let path = doc_path(&sale);
    let source = PrintSource::Stored(Selector::Id(doc_id(&sale)));
    let roll = |r: &Resp| (body_attr(r, "data-paper"), body_attr(r, "data-chars"));

    // No stored settings: the default (the narrow roll, operator decision D1).
    let d = page(&s, &cookie, &path).await;
    assert_eq!(roll(&d), ("57".into(), "29".into()));
    assert!(d.body.contains("href=\"/static/druk/57.css\""));
    same_lines_as_the_block(&s, &d, &source, Width::PAPER_58).await;
    // `w` beats the default.
    let w80 = page(&s, &cookie, &format!("{path}?w=80")).await;
    assert_eq!(roll(&w80), ("80".into(), "40".into()));
    assert!(w80.body.contains("href=\"/static/druk/80.css\""));
    same_lines_as_the_block(&s, &w80, &source, Width::PAPER_80).await;

    // The stored roll beats the default ...
    store(
        &s,
        StoredPrintSettings {
            paper: Paper::Mm80,
            ..StoredPrintSettings::default()
        },
    )
    .await;
    let stored = page(&s, &cookie, &path).await;
    assert_eq!(roll(&stored), ("80".into(), "40".into()));
    // ... and `w` beats the stored roll.
    let w57 = page(&s, &cookie, &format!("{path}?w=57")).await;
    assert_eq!(roll(&w57), ("57".into(), "29".into()));
    same_lines_as_the_block(&s, &w57, &source, Width::PAPER_58).await;

    // A bad `w`: 400, no page.
    for bad in ["58", "", "abc", "800", "29", "40", "%2057"] {
        let resp = page(&s, &cookie, &format!("{path}?w={bad}")).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "w={bad:?}");
        assert!(!resp.body.contains("data-kind"), "w={bad:?}");
    }

    // `auto=1` asked for from this origin (a link of the admin UI) or by the user (address bar)
    // adds the print-on-load script ...
    let auto = fetched(
        &s,
        &cookie,
        &format!("{path}?auto=1&copy=1"),
        Some("same-origin"),
    )
    .await;
    assert_eq!(auto.status, StatusCode::OK);
    assert!(auto.body.contains(AUTO_PRINT_TAG));
    let typed = fetched(&s, &cookie, &format!("{path}?auto=1"), Some("none")).await;
    assert!(typed.body.contains(AUTO_PRINT_TAG));
    // ... asked for by anything else — another local port (`same-site`: it carries the session
    // cookie too), another site, an unknown value, no header — the page is shown without it.
    for site in [
        Some("same-site"),
        Some("cross-site"),
        Some("Same-Origin"),
        Some(""),
        None,
    ] {
        let p = fetched(&s, &cookie, &format!("{path}?auto=1"), site).await;
        assert_eq!(p.status, StatusCode::OK, "{site:?}");
        assert_eq!(body_attr(&p, "data-kind"), "SALE", "{site:?}");
        assert!(p.body.contains("id=\"druk\">Друк</button>"), "{site:?}");
        assert!(
            !p.body.contains("/static/druk/auto.js"),
            "{site:?}: no print-on-load"
        );
    }
    // Without `auto=1` nothing adds it, from this origin either.
    for q in ["", "?auto=0", "?auto=true", "?auto=", "?w=80", "?copy=1"] {
        let p = fetched(&s, &cookie, &format!("{path}{q}"), Some("same-origin")).await;
        assert_eq!(p.status, StatusCode::OK, "{q}");
        assert!(
            !p.body.contains("/static/druk/auto.js"),
            "{q}: no auto-print"
        );
    }
    // The roll switch keeps the copy mark and never prints by itself.
    for w in ["57", "80"] {
        assert!(
            auto.body.contains(&format!(
                "href=\"{}\"",
                esc(&format!("{path}?w={w}&copy=1"))
            )),
            "switch to {w}: {}",
            auto.body
        );
    }
    assert!(
        !auto.body.contains(&esc("auto=1")),
        "no link prints by itself"
    );

    // `copy=1` adds the mark; without it there is none.
    assert!(auto.body.contains("КОПІЯ"));
    assert!(!page(&s, &cookie, &path).await.body.contains("КОПІЯ"));

    // The assets: the button script prints on click only, the auto script on load.
    let js = send(&s.router, get("/static/druk/druk.js", None)).await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(js.headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/javascript"));
    assert!(js.body.contains("'click'") && !js.body.contains("'load'"));
    let auto_js = send(&s.router, get("/static/druk/auto.js", None)).await;
    assert!(auto_js.body.contains("'load'") && auto_js.body.contains("window.print()"));
    for (file, size) in [("57.css", "size:58mm auto"), ("80.css", "size:80mm auto")] {
        let css = send(&s.router, get(&format!("/static/druk/{file}"), None)).await;
        assert_eq!(css.status, StatusCode::OK, "{file}");
        assert!(css.body.contains(size), "{file}");
        assert!(css.body.contains("@media print"), "{file}");
    }
    assert_eq!(
        send(&s.router, get("/static/druk/other.js", None))
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // The scripts are the print page's alone: the receipt page keeps the no-script policy.
    let receipt = page(&s, &cookie, &format!("/kasa/{FN}/chek/{}", hex_id(&sale))).await;
    assert_eq!(receipt.status, StatusCode::OK);
    let csp = receipt.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(csp, CSP);
    assert!(!csp.contains("script-src"));
    assert!(PRINT_CSP.contains("script-src 'self'") && !PRINT_CSP.contains("unsafe-inline"));
}

// ── the footer from the stored settings ─────────────────────────────────────

#[tokio::test]
async fn the_stored_footer_is_printed_escaped_and_the_1c_block_has_the_same() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, _) = sign_in(&s.router).await;
    store(
        &s,
        StoredPrintSettings {
            footer_text: "<b>Дякуємо</b>\nЗаходьте ще".to_string(),
            ..StoredPrintSettings::default()
        },
    )
    .await;
    issue(&r, &open("open")).await;
    let sale = issue(&r, &cash_sale("sale")).await;

    let p = page(&s, &cookie, &doc_path(&sale)).await;
    standalone(&p, "SALE", "ТЕСТОВИЙ ЧЕК");
    assert!(p.body.contains("&lt;b&gt;Дякуємо&lt;/b&gt;"), "{}", p.body);
    assert!(!p.body.contains("<b>Дякуємо"), "the footer is escaped");
    assert!(p.body.contains("Заходьте ще"));

    // One source: the print block the register software gets carries the same footer.
    let block = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::Stored(Selector::Id(doc_id(&sale))),
        None,
        chrono::Utc::now(),
    )
    .await
    .expect("the block");
    assert!(block.lines.iter().any(|l| l.contains("<b>Дякуємо</b>")));
    assert!(block.lines.iter().any(|l| l.contains("Заходьте ще")));
}

// ── entry points ────────────────────────────────────────────────────────────

/// One console form: the cashier `OPENER` with the factory PIN.
async fn console_submit(s: &Stand, cookie: &str, csrf: &str, op: &str) -> Resp {
    let console = page(s, cookie, &format!("/kasa/{FN}/konsol")).await;
    assert_eq!(console.status, StatusCode::OK, "{}", console.body);
    let key = form_field(&console.body, &konsol(op), "idem");
    let r = send(
        &s.router,
        post(
            &konsol(op),
            Some(cookie),
            &[
                ("csrf", csrf),
                ("idem", &key),
                ("cashier", OPENER),
                ("cashier_pin", "2101"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{op}: {}", r.body);
    r
}

#[tokio::test]
async fn the_receipt_shift_period_and_console_pages_link_to_the_print_page() {
    let s = stand().await;
    let r = ingress(&s);
    let (cookie, csrf) = sign_in(&s.router).await;

    // The console's print menu.
    let console = page(&s, &cookie, &format!("/kasa/{FN}/konsol")).await;
    for to in ["druk/ostannii", "druk/ostannii-z", "druk/x"] {
        assert!(
            console.body.contains(&format!("href=\"/kasa/{FN}/{to}\"")),
            "{to}"
        );
    }
    assert!(!console.body.contains("друку тут немає"));

    // Auto-print off (the default): the console's result links to the print page without it.
    let opened = console_submit(&s, &cookie, &csrf, "vidkryty-zminu").await;
    let open_id = latest(&s, "SHIFT_OPEN").await;
    assert!(
        opened.body.contains(&format!(
            "href=\"/kasa/{FN}/chek/{open_id}/druk\" target=\"_blank\" id=\"print-link\""
        )),
        "{}",
        opened.body
    );

    // The receipt page, the shift page, the period page.
    let sale = issue(&r, &cash_sale("sale")).await;
    let id = hex_id(&sale).to_lowercase();
    let receipt = page(&s, &cookie, &format!("/kasa/{FN}/chek/{id}")).await;
    assert!(receipt
        .body
        .contains(&format!("href=\"/kasa/{FN}/chek/{id}/druk\"")));
    // ... with the receipt's check link where the note "no link yet" was.
    let doc = document_view(s.db(), s.app.db_secure(), FN, &Selector::Id(doc_id(&sale)))
        .await
        .unwrap();
    let link = link_for(&doc, FN).unwrap();
    assert!(
        receipt
            .body
            .contains(&format!("<a href=\"{}\" rel=\"noreferrer\"", esc(&link))),
        "{}",
        receipt.body
    );
    let shift: String = sqlx::query_scalar(
        "SELECT lower(hex(shift_id)) FROM fiscal_documents WHERE lower(hex(document_id)) = ?",
    )
    .bind(&id)
    .fetch_one(s.db())
    .await
    .unwrap();
    let shift_page = page(&s, &cookie, &format!("/kasa/{FN}/zmina/{shift}")).await;
    for d in [&id, &open_id] {
        assert!(
            shift_page
                .body
                .contains(&format!("href=\"/kasa/{FN}/chek/{d}/druk\"")),
            "{d}"
        );
    }
    let period = page(&s, &cookie, &format!("/kasa/{FN}/zvit")).await;
    assert!(period
        .body
        .contains(&format!("href=\"/kasa/{FN}/zvit/druk?from=")));

    // Auto-print on: the console's results carry `auto=1`.
    store(
        &s,
        StoredPrintSettings {
            console_auto_print: true,
            ..StoredPrintSettings::default()
        },
    )
    .await;
    let x = console_submit(&s, &cookie, &csrf, "x-zvit").await;
    assert!(
        x.body
            .contains(&format!("href=\"/kasa/{FN}/druk/x?auto=1\"")),
        "{}",
        x.body
    );
    // Followed from the console (a new tab of the same origin: `Sec-Fetch-Site: same-origin`),
    // the page prints on load.
    let followed = fetched(
        &s,
        &cookie,
        &format!("/kasa/{FN}/druk/x?auto=1"),
        Some("same-origin"),
    )
    .await;
    assert_eq!(followed.status, StatusCode::OK, "{}", followed.body);
    assert_eq!(body_attr(&followed, "data-kind"), "X_REPORT");
    assert!(followed.body.contains(AUTO_PRINT_TAG), "{}", followed.body);
    let zed = console_submit(&s, &cookie, &csrf, "z-zvit").await;
    let z_id = latest(&s, "Z_REPORT").await;
    assert!(
        zed.body
            .contains(&format!("href=\"/kasa/{FN}/chek/{z_id}/druk?auto=1\"")),
        "{}",
        zed.body
    );
}
