//! Admin page (slice A2) — the ledger pages through the real router over real databases:
//! the documents the tax service will not register (with its offline CODE, and the cohort a
//! `NotAcceptedOffline` ruling cancels — driven through the real ruling), the shifts list,
//! one shift, one receipt, the period report (compared with `period_report` itself), and
//! the backup status block. Every new field is checked escaped.

mod admin_ui_common;

use admin_ui_common::*;
use axum::http::StatusCode;
use prro::admin::resolve_operator_pending;
use prro::db::models::ids::{DocumentId, ShiftId};
use prro::db::repositories::delivery_reservation::{self, NewReservation, OperatorResolution};
use prro::db::tx::with_immediate;
use prro::services::period_report::period_report;
use sqlx::SqlitePool;

const FN: &str = "8000000031";
const TS: &str = "2026-12-01T10:00:00Z";
const SHIFT: [u8; 16] = [0x5A; 16];
const SESSION: [u8; 16] = [0x5E; 16];
const OTHER_SESSION: [u8; 16] = [0x5F; 16];
const RESERVATION: [u8; 16] = [0x31; 16];
const HELD: u8 = 0x10;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn receipt_payload(name: &str, sum: i64) -> String {
    serde_json::json!({
        "items": [{"code": "1", "name": name, "price_kop": sum / 2, "quantity_thousandths": 2000,
                   "sum_kop": sum, "uktzed": "2203", "excise_stamps": ["AAAB123456"]}],
        "payments": [{"name": "Готівка", "sum_kop": sum, "type_code": "0"}]
    })
    .to_string()
}

async fn register(pool: &SqlitePool, shift_state: &str) {
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd, current_shift_id, \
            last_known_unsigned_xml_sha256) VALUES (?, 'ONLINE', ?, 1, ?, ?)",
    )
    .bind(FN)
    .bind(shift_state)
    .bind(&SHIFT[..])
    .bind(&[0xEEu8; 32][..])
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
            opened_by_cashier_id) VALUES (?, ?, ?, 'ONLINE', 0, '1234567890')",
    )
    .bind(&SHIFT[..])
    .bind(FN)
    .bind(shift_state)
    .execute(pool)
    .await
    .unwrap();
    for (s, st) in [(SESSION, "DRAINING"), (OTHER_SESSION, "CLOSED")] {
        sqlx::query(
            "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
             VALUES (?, ?, ?, '2026-12-01T09:00:00Z')",
        )
        .bind(&s[..])
        .bind(FN)
        .bind(st)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// An offline-issued document: ordinal `900 + lnd`, the tax service's code `code`.
#[allow(clippy::too_many_arguments)]
async fn offline_doc(
    pool: &SqlitePool,
    b: u8,
    lnd: i64,
    state: &str,
    session: [u8; 16],
    prev: Option<[u8; 32]>,
    code: &str,
    payload: &str,
) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, unsigned_xml_sha256, offline_fiscal_no, \
            offline_session_id, previous_hash, total_sum_kop) \
         VALUES (?, ?, ?, ?, ?, 'SELL', ?, 'b1', 't1', 'OFFLINE', ?, ?, ?, ?, ?, ?, ?, 5000)",
    )
    .bind(vec![b; 16])
    .bind(vec![b ^ 0xFF; 16])
    .bind(FN)
    .bind(&SHIFT[..])
    .bind(lnd)
    .bind(state)
    .bind(TS)
    .bind(payload)
    .bind(vec![0u8; 32])
    .bind(&[0x77u8; 32][..])
    .bind(900 + lnd)
    .bind(&session[..])
    .bind(prev.map(|h| h.to_vec()))
    .execute(pool)
    .await
    .expect("offline doc");
    sqlx::query(
        "INSERT INTO offline_codes (fiscal_number, code_lnd, consumed_at, consumed_by_document_id, \
            dps_code) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(FN)
    .bind(900 + lnd)
    .bind(TS)
    .bind(vec![b; 16])
    .bind(code)
    .execute(pool)
    .await
    .expect("offline code");
}

async fn hold(pool: &SqlitePool) {
    let row = NewReservation {
        reservation_id: RESERVATION,
        document_id: DocumentId::from_bytes([HELD; 16]),
        fiscal_number: FN.to_string(),
        dps_protocol_id: "FSCO_ZZD".to_string(),
        protocol_contract_version: 1,
        capability_profile_version: None,
        endpoint_config_revision: None,
        envelope_hash: [0xAB; 32],
    };
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::authorize_submission(tx, row, TS)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("authorize");
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::resume_crashed_reservation(tx, RESERVATION, FN)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("resume");
}

/// The offline number as the page renders it — the code and nothing else in the element.
fn code_cell(escaped_code: &str) -> String {
    format!("<span class=\"mono\">{escaped_code}</span>")
}

fn section<'a>(body: &'a str, from: &str, to: &str) -> &'a str {
    let a = body.find(from).unwrap_or_else(|| panic!("{from} in page"));
    let b = body[a..].find(to).map(|i| a + i).unwrap_or(body.len());
    &body[a..b]
}

/// The row of the table that links to document `b`.
fn row_of(body: &str, b: u8) -> &str {
    let link = format!("/chek/{}", hex(&[b; 16]));
    let at = body.find(&link).unwrap_or_else(|| panic!("row of {b:#x}"));
    let start = body[..at].rfind("<tr>").unwrap();
    let end = at + body[at..].find("</tr>").unwrap();
    &body[start..end]
}

/// The real ruling: an offline SELL the tax service did not accept, operator rules
/// `NotAcceptedOffline` → it is held, the later receipts of the session are CANCELLED. The
/// page lists all of them — by the tax service's code, never by our ordinal — and nothing
/// else (an earlier receipt of the session, a cancelled one of another session).
#[tokio::test]
async fn the_list_shows_codes_and_the_receipts_cancelled_with_the_rejected_one() {
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    let p = receipt_payload("Пиво світле", 5000);
    offline_doc(
        &ui.main,
        0x08,
        9,
        "OFFLINE_LOCAL_ACK",
        SESSION,
        None,
        "EARLIER-9",
        &p,
    )
    .await;
    offline_doc(
        &ui.main,
        HELD,
        10,
        "SENDING",
        SESSION,
        Some([0xBB; 32]),
        "Bh9nYI-5zwI",
        &p,
    )
    .await;
    offline_doc(
        &ui.main,
        0x11,
        11,
        "OFFLINE_LOCAL_ACK",
        SESSION,
        None,
        "ALzOp7ybYi0",
        &p,
    )
    .await;
    offline_doc(
        &ui.main,
        0x12,
        12,
        "OFFLINE_LOCAL_ACK",
        SESSION,
        None,
        "<i>x</i>&1",
        &p,
    )
    .await;
    // Cancelled in another session, by nothing this ruling did.
    offline_doc(
        &ui.main,
        0x05,
        5,
        "CANCELLED",
        OTHER_SESSION,
        None,
        "UNRELATED-5",
        &p,
    )
    .await;
    hold(&ui.main).await;
    let outcome = resolve_operator_pending(
        &ui.main,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");
    assert_eq!(outcome.cancelled_cohort_count, 2, "lnd 11 and 12 cancelled");

    let cookie = login(&ui, "2101").await;
    let page = send(&ui.router, get(&format!("/kasa/{FN}"), Some(&cookie))).await;
    assert_eq!(page.status, StatusCode::OK);
    let held = section(&page.body, "Чеки, які ДПС не прийняв", "<h2>Журнал");
    let held_row = row_of(held, HELD);
    // The number cell holds the code and nothing else (an ordinal glued to it is caught too).
    assert!(held_row.contains(&code_cell("Bh9nYI-5zwI")), "{held_row}");
    assert!(held_row.contains("не прийнято"), "{held_row}");
    for (b, code) in [(0x11, "ALzOp7ybYi0"), (0x12, "&lt;i&gt;x&lt;/i&gt;&amp;1")] {
        let r = row_of(held, b);
        assert!(r.contains(&code_cell(code)), "{r}");
        assert!(r.contains("скасовано разом із відхиленим"), "{r}");
        assert!(r.contains("Пиво світле"), "the content to re-issue: {r}");
    }
    assert!(!held.contains("<i>x</i>"), "the code is escaped");
    assert!(
        !held.contains("EARLIER-9") && !held.contains("UNRELATED-5"),
        "{held}"
    );
    // Our ordinals (909…912) are never shown as a number. Searched in what a person sees, as
    // a number of its own — not in links / CSRF tokens, where three hex digits can occur by
    // chance (the flake CI saw).
    let seen = visible_text(&page.body);
    for ordinal in ["909", "910", "911", "912", "905"] {
        assert!(!has_token(&seen, ordinal), "ordinal {ordinal} on the page");
    }

    // The shift page: every offline document by its code, its state in words.
    let shift = send(
        &ui.router,
        get(&format!("/kasa/{FN}/zmina/{}", hex(&SHIFT)), Some(&cookie)),
    )
    .await;
    assert_eq!(shift.status, StatusCode::OK);
    for (b, code, word) in [
        (0x08, "EARLIER-9", "офлайн"),
        (HELD, "Bh9nYI-5zwI", "не прийнято — рішення ухвалено"),
        (0x11, "ALzOp7ybYi0", "скасовано"),
    ] {
        let r = row_of(&shift.body, b);
        assert!(r.contains(&code_cell(code)) && r.contains(word), "{r}");
    }
    let seen = visible_text(&shift.body);
    for ordinal in ["909", "910", "911", "912"] {
        assert!(
            !has_token(&seen, ordinal),
            "ordinal {ordinal} on the shift page"
        );
    }
    // The receipt page of the held one: its code, never the ordinal.
    let r = send(
        &ui.router,
        get(
            &format!("/kasa/{FN}/chek/{}", hex(&[HELD; 16])),
            Some(&cookie),
        ),
    )
    .await;
    assert!(
        r.body.contains(&code_cell("Bh9nYI-5zwI")) && !has_token(&visible_text(&r.body), "910"),
        "{}",
        r.body
    );
}

// ── shifts, one shift, one receipt ──────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn online_doc(
    pool: &SqlitePool,
    b: u8,
    shift: [u8; 16],
    lnd: i64,
    doc_type: &str,
    sfn: Option<&str>,
    z: Option<i64>,
    total: Option<i64>,
    payload: &str,
) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, server_fiscal_no, z_report_number, total_sum_kop, \
            signed_by_cashier_id) \
         VALUES (?, ?, ?, ?, ?, ?, 'ACK', 'b1', 't1', 'ONLINE', ?, ?, ?, ?, ?, ?, '1234567890')",
    )
    .bind(vec![b; 16])
    .bind(vec![b ^ 0xFF; 16])
    .bind(FN)
    .bind(&shift[..])
    .bind(lnd)
    .bind(doc_type)
    .bind(TS)
    .bind(payload)
    .bind(vec![0u8; 32])
    .bind(sfn)
    .bind(z)
    .bind(total)
    .execute(pool)
    .await
    .expect("online doc");
}

#[tokio::test]
async fn shifts_list_shift_and_receipt_pages_reuse_the_z_aggregation() {
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    // An older CLOSED shift with two sales, a return and its Z report.
    let old = [0x40u8; 16];
    // rowid -1: older than the register's open shift (`SHIFT`), which `register` inserted.
    sqlx::query(
        "INSERT INTO shifts (rowid, shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
            opened_by_cashier_id, closed_at) VALUES (-1, ?, ?, 'CLOSED', 'ONLINE', 12345, \
            '1234567890', '2026-12-01 18:00:00')",
    )
    .bind(&old[..])
    .bind(FN)
    .execute(&ui.main)
    .await
    .unwrap();
    let evil = "<script>alert(1)</script>";
    let sale = serde_json::json!({
        "items": [{"code": "1", "name": evil, "price_kop": 2550, "quantity_thousandths": 1500,
                   "sum_kop": 3825, "uktzed": "1905", "excise_stamps": ["\"><svg onload=1>"]}],
        "payments": [{"name": "<img src=x>", "sum_kop": 3825, "type_code": "1",
                      "rrn": "RRN-777", "pd": "4111********1111"}]
    })
    .to_string();
    online_doc(
        &ui.main,
        0x41,
        old,
        1,
        "SHIFT_OPEN",
        Some("SO-1"),
        None,
        None,
        "{}",
    )
    .await;
    online_doc(
        &ui.main,
        0x42,
        old,
        2,
        "SELL",
        Some("SFN-2"),
        None,
        Some(3825),
        &sale,
    )
    .await;
    online_doc(
        &ui.main,
        0x43,
        old,
        3,
        "SELL",
        Some("SFN-3"),
        None,
        Some(1000),
        &receipt_payload("Хліб", 1000),
    )
    .await;
    online_doc(
        &ui.main,
        0x44,
        old,
        4,
        "RETURN",
        Some("SFN-4"),
        None,
        Some(400),
        &receipt_payload("Хліб", 400),
    )
    .await;
    online_doc(
        &ui.main,
        0x45,
        old,
        5,
        "Z_REPORT",
        Some("Z-5"),
        Some(7),
        None,
        "{}",
    )
    .await;

    let cookie = login(&ui, "2101").await;
    let list = send(&ui.router, get(&format!("/kasa/{FN}/zminy"), Some(&cookie))).await;
    assert_eq!(list.status, StatusCode::OK);
    // Newest first: the open shift's row precedes the closed one.
    let open_at = list.body.find(&hex(&SHIFT)).expect("open shift row");
    let old_at = list.body.find(&hex(&old)).expect("closed shift row");
    assert!(open_at < old_at);
    // The closed shift's numbers ARE the Z aggregation of that shift.
    let z = prro::runtime::ingress::convert::aggregate_z_payload_for_shift(
        &ui.main,
        FN,
        ShiftId::from_bytes(old),
    )
    .await
    .unwrap();
    let z: serde_json::Value = serde_json::from_str(&z.payload_json).unwrap();
    let pays = z["payments"].as_array().unwrap();
    let sales: i64 = pays.iter().map(|p| p["sum_in_kop"].as_i64().unwrap()).sum();
    let returns: i64 = pays
        .iter()
        .map(|p| p["sum_out_kop"].as_i64().unwrap())
        .sum();
    let count = z["sell_count"].as_i64().unwrap() + z["return_count"].as_i64().unwrap();
    assert_eq!(
        (sales, returns, count),
        (4825, 400, 3),
        "the fixture itself"
    );
    let row = {
        let at = old_at;
        let start = list.body[..at].rfind("<tr>").unwrap();
        &list.body[start..at + list.body[at..].find("</tr>").unwrap()]
    };
    assert!(row.contains(">7</a>"), "Z number: {row}");
    assert!(row.contains(">3<"), "receipts: {row}");
    assert!(
        row.contains("48,25") && row.contains("4,00"),
        "sales / returns: {row}"
    );
    assert!(row.contains("123,45"), "closing cash: {row}");
    assert!(row.contains("закрита"), "{row}");

    // One shift: its documents in words, with the tax service's numbers.
    let s = send(
        &ui.router,
        get(&format!("/kasa/{FN}/zmina/{}", hex(&old)), Some(&cookie)),
    )
    .await;
    assert_eq!(s.status, StatusCode::OK);
    for (b, kind, number) in [
        (0x41, "відкриття зміни", "SO-1"),
        (0x42, "продаж", "SFN-2"),
        (0x44, "повернення", "SFN-4"),
        (0x45, "Z-звіт", "Z-5"),
    ] {
        let r = row_of(&s.body, b);
        assert!(
            r.contains(kind) && r.contains(number) && r.contains("прийнято"),
            "{r}"
        );
    }
    assert!(s.body.contains("Z №7"));

    // One receipt: items, payment with slip fields, all escaped.
    let r = send(
        &ui.router,
        get(
            &format!("/kasa/{FN}/chek/{}", hex(&[0x42; 16])),
            Some(&cookie),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    for want in [
        "1,5",
        "25,50",
        "38,25",
        "1905",
        "RRN: RRN-777",
        "картка: 4111********1111",
        "SFN-2",
    ] {
        assert!(r.body.contains(want), "{want}");
    }
    // Receipt printing B1: the old "no link yet" note is gone (the link is shown when the
    // receipt has a printed form — `tests/admin_ui_print.rs`).
    assert!(
        !r.body.contains("поки не формує"),
        "no longer says there is no link"
    );
    for bad in ["<script", "<img", "<svg", "onload="] {
        assert!(!r.body.contains(bad), "unescaped {bad}");
    }
    assert!(r.body.contains("&lt;script&gt;"));

    // Unknown ids are 404s, not errors.
    for path in [
        format!("/kasa/{FN}/zmina/{}", "00".repeat(16)),
        format!("/kasa/{FN}/chek/zz"),
        "/kasa/4999999999/zminy".to_string(),
    ] {
        assert_eq!(
            send(&ui.router, get(&path, Some(&cookie))).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

/// A sale and a return signed under a tax configuration with group 1 at 20 %: each receipt
/// page shows the taxes the Z derivation gives that receipt — the sales columns for the
/// sale, the returns columns for the return.
#[tokio::test]
async fn receipt_pages_show_the_taxes_of_their_own_kind() {
    use prro::db::repositories::signing_config_snapshots;
    use prro::services::write_path::tax_summary::{ResolvedTaxGroupBps, TaxResolutionSnapshot};
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    let snapshot = TaxResolutionSnapshot::new(vec![ResolvedTaxGroupBps {
        tx: 1,
        txpr_bps: 2000,
        dtpr_bps: 0,
        txal: 0,
        txty: 0,
    }]);
    let snap = signing_config_snapshots::insert_or_get_id(&ui.main, FN, "driver-1", &snapshot)
        .await
        .expect("snapshot");
    let payload = |sum: i64| {
        serde_json::json!({
            "items": [{"code": "1", "name": "Товар", "price_kop": sum, "quantity_thousandths": 1000,
                       "sum_kop": sum, "tax_group_1": 1}],
            "payments": [{"name": "Готівка", "sum_kop": sum, "type_code": "0"}]
        })
        .to_string()
    };
    for (b, lnd, kind, sum) in [(0x71u8, 1, "SELL", 12_000i64), (0x72, 2, "RETURN", 6_000)] {
        online_doc(
            &ui.main,
            b,
            SHIFT,
            lnd,
            kind,
            Some("N"),
            None,
            Some(sum),
            &payload(sum),
        )
        .await;
        sqlx::query(
            "UPDATE fiscal_documents SET signing_config_snapshot_id = ? WHERE document_id = ?",
        )
        .bind(snap)
        .bind(vec![b; 16])
        .execute(&ui.main)
        .await
        .unwrap();
    }
    let cookie = login(&ui, "2101").await;
    for (b, kind, sum, turnover_key, tax_key) in [
        (0x71u8, "SELL", 12_000i64, "smi", "txi"),
        (0x72, "RETURN", 6_000, "smo", "txo"),
    ] {
        let dt = if kind == "SELL" {
            prro::db::models::enums::DocType::Sell
        } else {
            prro::db::models::enums::DocType::Return
        };
        let p = payload(sum);
        let json = prro::runtime::ingress::convert::receipt_tax_summaries_json(
            &ui.main,
            dt,
            &p,
            Some(snap),
        )
        .await
        .unwrap();
        let rows: serde_json::Value = serde_json::from_str(&json).unwrap();
        let row = &rows[0];
        let (turnover, tax) = (
            row[turnover_key].as_i64().unwrap(),
            row[tax_key].as_i64().unwrap(),
        );
        assert!(turnover > 0 && tax > 0, "the fixture itself: {row}");
        let m = |kop: i64| prro::admin_ui::html::esc(&prro::admin_ui::html::money(kop));
        let r = send(
            &ui.router,
            get(&format!("/kasa/{FN}/chek/{}", hex(&[b; 16])), Some(&cookie)),
        )
        .await;
        let t = section(&r.body, "<h2>Податки</h2>", "</table>");
        assert!(
            t.contains(&format!(
                "<td class=\"num\">1</td><td class=\"num\">20.00%</td><td class=\"num\">{}</td>\
                 <td class=\"num\">{}</td>",
                m(turnover),
                m(tax)
            )),
            "{kind}: {t}"
        );
    }
}

// ── a receipt paid above its total: the change ─────────────────────────────

/// A sale paid without change — cash 100,00 + card 50,00, no `rm` on any leg.
fn receipt_without_change() -> String {
    serde_json::json!({
        "items": [{"code": "1", "name": "Хліб", "price_kop": 15_000, "quantity_thousandths": 1000,
                   "sum_kop": 15_000}],
        "payments": [
            {"name": "Готівка", "sum_kop": 10_000, "type_code": "0"},
            {"name": "Картка", "sum_kop": 5_000, "type_code": "1", "rrn": "R-1"}
        ]
    })
    .to_string()
}

/// What `GET /kasa/:fn/chek/:doc` rendered for [`receipt_without_change`], from its `<h1>` to
/// the end of `<main>`, on a page that does NOT show change: first captured on the base
/// `a4c37749`; re-captured from main `a6e8c72a`'s own `admin_ui/ledger.rs` (which shows no
/// change) after main added the tax service's check link and the «Файли» section — printed by
/// a probe test run on that file, the bytes taken verbatim. A receipt without `rm` must keep
/// rendering byte for byte the same; a change line or an «Отримано» column breaks the pin.
const RECEIPT_WITHOUT_CHANGE: &str = concat!(
    "<h1>продаж № 1</h1><section class=\"card\"><dl><dt>Час</dt><dd>01.12.202",
    "6 12:00</dd><dt>Стан</dt><dd><span class=\"badge ok\">прийнято</span></d",
    "d><dt>Фіскальний номер</dt><dd><span class=\"mono\">SFN-51</span><div cl",
    "ass=\"small\"><a href=\"https://cabinet.tax.gov.ua/cashregs/check?id&#61;",
    "SFN-51&amp;date&#61;20261201&amp;time&#61;1200&amp;fn&#61;8000000031&a",
    "mp;sm&#61;150.00\" rel=\"noreferrer\" target=\"_blank\" id=\"check-link\">Чек",
    " у кабінеті ДПС →</a></div></dd><dt>Сума</dt><dd>150,00\u{a0}грн</dd><dt>Ка",
    "сир</dt><dd>1234567890</dd></dl></section><h2>Товари</h2><div class=\"t",
    "able-wrap\"><table><thead><tr><th>Назва</th><th>Кількість</th><th>Ціна<",
    "/th><th>Сума</th><th>УКТЗЕД</th><th>Акцизні марки</th></tr></thead><tb",
    "ody><tr><td>Хліб</td><td class=\"num\">1</td><td class=\"num\">150,00\u{a0}грн<",
    "/td><td class=\"num\">150,00\u{a0}грн</td><td class=\"mono\"></td><td></td></tr",
    "></tbody></table></div><h2>Оплата</h2><div class=\"table-wrap\"><table><",
    "thead><tr><th>Форма</th><th>Сума</th><th>Дані картки / термінала</th><",
    "/tr></thead><tbody><tr><td>Готівка</td><td class=\"num\">100,00\u{a0}грн</td>",
    "<td></td></tr><tr><td>Картка</td><td class=\"num\">50,00\u{a0}грн</td><td><di",
    "v class=\"small\">RRN: R-1</div></td></tr></tbody></table></div><h2>Пода",
    "тки</h2><p class=\"small\">Без податкових груп.</p><h2>Файли</h2><sectio",
    "n class=\"card\"><dl><dt>XML документа</dt><dd>XML немає: документ ще не",
    " підписано</dd><dt>Відповідь ДПС</dt><dd>квитанцію ДПС для цього докум",
    "ента не збережено</dd></dl><p class=\"small\">XML — документ у тому вигл",
    "яді, в якому його підписано; він зберігається з моменту підпису для ко",
    "жного документа, онлайн і офлайн. Квитанція ДПС — підписана відповідь ",
    "податкової, її зберігають, щойно ДПС підтвердила документ (для офлайн-",
    "документа — після досилання).</p></section>",
);

/// Where two renderings first differ, with the text around it (`None` when equal).
fn first_difference(got: &str, want: &str) -> Option<String> {
    if got == want {
        return None;
    }
    let at = got
        .char_indices()
        .zip(want.chars())
        .find(|((_, g), w)| g != w)
        .map_or(got.len().min(want.len()), |((i, _), _)| i);
    let around = |s: &str| -> String {
        let start = s[..at].char_indices().rev().nth(40).map_or(0, |(i, _)| i);
        s[start..].chars().take(100).collect()
    };
    Some(format!(
        "TRACE differs at byte {at} (got {} bytes, want {})\nTRACE got:  {}\nTRACE want: {}",
        got.len(),
        want.len(),
        around(got),
        around(want)
    ))
}

/// The receipt page of document `b`, from its `<h1>` to the end of `<main>`.
async fn receipt_page(ui: &Ui, cookie: &str, b: u8) -> String {
    let r = send(
        &ui.router,
        get(&format!("/kasa/{FN}/chek/{}", hex(&[b; 16])), Some(cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let start = r.body.find("<h1>").expect("<h1>");
    let end = r.body.find("</main>").expect("</main>");
    r.body[start..end].to_string()
}

/// A receipt without change renders exactly as it did before change was shown: the whole
/// document part of the page is pinned byte for byte.
#[tokio::test]
async fn a_receipt_without_change_renders_as_before_change_was_shown() {
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    online_doc(
        &ui.main,
        0x51,
        SHIFT,
        1,
        "SELL",
        Some("SFN-51"),
        None,
        Some(15_000),
        &receipt_without_change(),
    )
    .await;
    let cookie = login(&ui, "2101").await;
    let page = receipt_page(&ui, &cookie, 0x51).await;
    if let Some(d) = first_difference(&page, RECEIPT_WITHOUT_CHANGE) {
        panic!("{d}");
    }
}

/// A sale of 150,00 paid card 50,00 + cash 200,00: the cash leg stores what was handed over
/// (200,00) and the change given from it (`rm` 100,00). The page reads «Отримано» 200,00 with
/// «Решта: 100,00 грн» beside it — not "paid 200,00" — and the card leg gets no change line.
#[tokio::test]
async fn a_receipt_paid_with_change_shows_the_change_beside_what_was_handed_over() {
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    let payload = serde_json::json!({
        "items": [{"code": "1", "name": "Хліб", "price_kop": 15_000, "quantity_thousandths": 1000,
                   "sum_kop": 15_000}],
        "payments": [
            {"name": "Картка", "sum_kop": 5_000, "type_code": "1", "rrn": "R-1"},
            {"name": "Готівка", "sum_kop": 20_000, "type_code": "0", "rm": 10_000}
        ]
    })
    .to_string();
    online_doc(
        &ui.main,
        0x52,
        SHIFT,
        1,
        "SELL",
        Some("SFN-52"),
        None,
        Some(15_000),
        &payload,
    )
    .await;
    let cookie = login(&ui, "2101").await;
    let page = receipt_page(&ui, &cookie, 0x52).await;
    let pays = section(&page, "<h2>Оплата</h2>", "</table>");
    assert!(
        pays.contains("<th>Форма</th><th>Отримано</th><th>Дані картки / термінала</th>"),
        "the column is what was handed over: {pays}"
    );
    assert!(
        pays.contains(
            "<tr><td>Готівка</td><td class=\"num\">200,00\u{a0}грн\
             <div class=\"small\">Решта: 100,00\u{a0}грн</div></td><td></td></tr>"
        ),
        "the cash leg: handed over, and the change beside it: {pays}"
    );
    assert!(
        pays.contains(
            "<tr><td>Картка</td><td class=\"num\">50,00\u{a0}грн</td>\
             <td><div class=\"small\">RRN: R-1</div></td></tr>"
        ),
        "no change line on the card leg: {pays}"
    );
    assert_eq!(pays.matches("Решта").count(), 1, "{pays}");
    assert!(
        visible_text(&page).contains("Сума  150,00\u{a0}грн"),
        "the receipt's total is still the total: {}",
        visible_text(&page)
    );
}

/// An item's stored barcode is shown beside its UKTZED code, labelled «ШК» as the receipt
/// prints it; an item without one — or with a blank one — shows nothing more; escaped.
#[tokio::test]
async fn a_receipt_page_shows_an_items_barcode_beside_its_uktzed() {
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    let payload = serde_json::json!({
        "items": [
            {"code": "1", "name": "Пиво", "price_kop": 5_000, "quantity_thousandths": 1000,
             "sum_kop": 5_000, "uktzed": "2203", "barcode": "4820000000017"},
            {"code": "2", "name": "Хліб", "price_kop": 3_000, "quantity_thousandths": 1000,
             "sum_kop": 3_000, "barcode": "<b>48</b>"},
            {"code": "3", "name": "Сіль", "price_kop": 1_000, "quantity_thousandths": 1000,
             "sum_kop": 1_000, "uktzed": "2501", "barcode": "  "},
            {"code": "4", "name": "Цукор", "price_kop": 1_000, "quantity_thousandths": 1000,
             "sum_kop": 1_000}
        ],
        "payments": [{"name": "Готівка", "sum_kop": 10_000, "type_code": "0"}]
    })
    .to_string();
    online_doc(
        &ui.main,
        0x53,
        SHIFT,
        1,
        "SELL",
        Some("SFN-53"),
        None,
        Some(10_000),
        &payload,
    )
    .await;
    let cookie = login(&ui, "2101").await;
    let page = receipt_page(&ui, &cookie, 0x53).await;
    let items = section(&page, "<h2>Товари</h2>", "</table>");
    for (name, cell) in [
        (
            "Пиво",
            "<td class=\"mono\">2203<div>ШК 4820000000017</div></td>",
        ),
        (
            "Хліб",
            "<td class=\"mono\"><div>ШК &lt;b&gt;48&lt;/b&gt;</div></td>",
        ),
        ("Сіль", "<td class=\"mono\">2501</td>"),
        ("Цукор", "<td class=\"mono\"></td>"),
    ] {
        let at = items.find(&format!("<tr><td>{name}</td>")).expect(name);
        let row = &items[at..at + items[at..].find("</tr>").unwrap()];
        assert!(row.contains(cell), "{name}: {row}");
    }
    assert_eq!(items.matches("ШК").count(), 2, "{items}");
}

// ── period report ───────────────────────────────────────────────────────────

fn stored_z(cash_in: i64, card_in: i64, out: i64, smi: i64, txi: i64) -> String {
    serde_json::json!({
        "payments": [
            {"name": "Готівка", "sum_in_kop": cash_in, "sum_out_kop": out, "type_code": "0"},
            {"name": "Картка", "sum_in_kop": card_in, "sum_out_kop": 0, "type_code": "1"}
        ],
        "tax_summaries": [{"tx": 1, "tx_short_form": false, "txpr": "20.00", "txal": 0, "txty": 0,
                           "dtpr": "", "smi": smi, "smo": out, "txi": txi, "txo": 0}],
        "sell_count": 3, "return_count": 1
    })
    .to_string()
}

async fn z_doc(pool: &SqlitePool, b: u8, lnd: i64, day: &str, sfn: Option<&str>, payload: &str) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, server_fiscal_no, offline_fiscal_no, z_report_number) \
         VALUES (?, ?, ?, ?, ?, 'Z_REPORT', ?, 'b1', 't1', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(vec![b; 16])
    .bind(vec![b ^ 0xFF; 16])
    .bind(FN)
    .bind(&SHIFT[..])
    .bind(lnd)
    .bind(if sfn.is_some() { "ACK" } else { "OFFLINE_LOCAL_ACK" })
    .bind(if sfn.is_some() { "ONLINE" } else { "OFFLINE" })
    .bind(format!("{day}T12:00:00Z"))
    .bind(payload)
    .bind(vec![0u8; 32])
    .bind(sfn)
    .bind(sfn.is_none().then_some(900 + lnd))
    .bind(lnd)
    .execute(pool)
    .await
    .expect("z doc");
    if sfn.is_none() {
        sqlx::query(
            "INSERT INTO offline_codes (fiscal_number, code_lnd, consumed_at, consumed_by_document_id, \
                dps_code) VALUES (?, ?, ?, ?, 'ZCODE-OFF')",
        )
        .bind(FN)
        .bind(900 + lnd)
        .bind(TS)
        .bind(vec![b; 16])
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn the_period_page_shows_exactly_what_period_report_computes() {
    let ui = ui().await;
    register(&ui.main, "OPENED").await;
    z_doc(
        &ui.main,
        0x61,
        1,
        "2026-12-01",
        Some("Z-ONE"),
        &stored_z(10_000, 2_550, 300, 12_250, 2_042),
    )
    .await;
    z_doc(
        &ui.main,
        0x62,
        2,
        "2026-12-02",
        None,
        &stored_z(7_000, 0, 0, 7_000, 1_167),
    )
    .await;
    // Outside the period.
    z_doc(
        &ui.main,
        0x63,
        3,
        "2026-12-05",
        Some("Z-LATER"),
        &stored_z(99_900, 0, 0, 1, 1),
    )
    .await;

    let from = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let to = chrono::NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let report = period_report(&ui.main, FN, from, to).await.unwrap();
    assert_eq!(report.z_count, 2, "the fixture itself");

    let cookie = login(&ui, "2101").await;
    let p = send(
        &ui.router,
        get(
            &format!("/kasa/{FN}/zvit?from=2026-12-01&to=2026-12-02"),
            Some(&cookie),
        ),
    )
    .await;
    assert_eq!(p.status, StatusCode::OK);
    let m = |kop: i64| prro::admin_ui::html::esc(&prro::admin_ui::html::money(kop));
    // Every payment row and the totals, as period_report computed them.
    let (mut tin, mut tout) = (0, 0);
    for pay in &report.payments {
        let row = format!(
            "<tr><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            pay.name,
            m(pay.sum_in_kop),
            m(pay.sum_out_kop)
        );
        assert!(p.body.contains(&row), "{row}");
        tin += pay.sum_in_kop;
        tout += pay.sum_out_kop;
    }
    assert!(p.body.contains(&format!(
        "<tr><th>Разом</th><th class=\"num\">{}</th><th class=\"num\">{}</th></tr>",
        m(tin),
        m(tout)
    )));
    let mut tax = [0i64; 4];
    for t in &report.tax_summaries {
        for (i, v) in [t.smi, t.smo, t.txi, t.txo].into_iter().enumerate() {
            assert!(p.body.contains(&m(v)), "tax value {v}");
            tax[i] += v;
        }
    }
    assert!(
        p.body.contains(&format!(
            "<tr><th colspan=\"2\">Разом</th><th class=\"num\">{}</th><th class=\"num\">{}</th>\
             <th class=\"num\">{}</th><th class=\"num\">{}</th></tr>",
            m(tax[0]),
            m(tax[1]),
            m(tax[2]),
            m(tax[3])
        )),
        "the tax totals row"
    );
    assert!(p.body.contains(&format!(
        "<dt>Чеків продажу</dt><dd>{}</dd>",
        report.sell_count
    )));
    assert!(p.body.contains(&format!(
        "<dt>Чеків повернення</dt><dd>{}</dd>",
        report.return_count
    )));
    // The Z reports by number: the tax service's, or the offline code — not the ordinal.
    assert!(p.body.contains(&code_cell("Z-ONE")) && p.body.contains(&code_cell("ZCODE-OFF")));
    assert!(!p.body.contains("Z-LATER"));
    assert!(
        !has_token(&visible_text(&p.body), "902"),
        "the ordinal of the offline Z"
    );
    assert!(!p.body.contains("999,00"), "outside the period");

    // Wrong input is a plain 400.
    for q in ["from=2026-12-02&to=2026-12-01", "from=yesterday"] {
        let r = send(
            &ui.router,
            get(&format!("/kasa/{FN}/zvit?{q}"), Some(&cookie)),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{q}");
    }
}

// ── backups ─────────────────────────────────────────────────────────────────

fn backup_cfg(dir: &std::path::Path, enabled: bool) -> prro::config::BackupCfg {
    prro::config::BackupCfg {
        enabled,
        dir: dir.to_path_buf(),
        interval_seconds: 3600,
        keep_last: 24,
        max_age_days: 7,
        tip_guard_enabled: false,
    }
}

fn touch_snapshot(dir: &std::path::Path, label: &str, at: chrono::DateTime<chrono::Utc>) {
    let name = format!("{label}-{}-abcdef12.db", at.format("%Y%m%d-%H%M%S"));
    std::fs::write(dir.join(name), vec![0u8; 4096]).unwrap();
}

#[tokio::test]
async fn the_overview_reports_the_last_backup_of_each_database() {
    let backups = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now();
    touch_snapshot(backups.path(), "main", now - chrono::Duration::minutes(10));
    touch_snapshot(backups.path(), "main", now - chrono::Duration::days(2));
    touch_snapshot(backups.path(), "secure", now - chrono::Duration::days(1));
    let ui = ui_with(Some(backup_cfg(backups.path(), true))).await;
    let cookie = login(&ui, "2101").await;
    let b = send(&ui.router, get("/", Some(&cookie))).await.body;
    let main = section(&b, "<dt>Основна база</dt>", "</dd>");
    assert!(
        main.contains("гаразд"),
        "the newest main snapshot is fresh: {main}"
    );
    let secure = section(&b, "<dt>Захищена база</dt>", "</dd>");
    assert!(secure.contains("давно не було нової копії"), "{secure}");
    assert!(
        !b.contains(&backups.path().display().to_string()),
        "no folder path on the page"
    );

    let empty = tempfile::tempdir().unwrap();
    let ui = ui_with(Some(backup_cfg(empty.path(), true))).await;
    let cookie = login(&ui, "2101").await;
    let b = send(&ui.router, get("/", Some(&cookie))).await.body;
    assert_eq!(b.matches("копій ще немає").count(), 2);

    let ui = ui_with(Some(backup_cfg(empty.path(), false))).await;
    let cookie = login(&ui, "2101").await;
    let b = send(&ui.router, get("/", Some(&cookie))).await.body;
    assert!(b.contains("резервне копіювання вимкнене"));
}
