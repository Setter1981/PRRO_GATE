//! An issued document is shown and printed with ITS OWN data, never with today's settings
//! (PRRO_GATE-y1j.7).
//!
//! Every printable kind is issued through the ONE production write path on the console stand
//! (its tax service is a stub that accepts everything; nothing contacts a real server): shift
//! open, service cash in, an online card sale (groups А — VAT 20 % — and ГА — VAT 20 % + excise
//! 5 %), a cash return, a cash advance to a card, service cash out, an offline sale (with the
//! offline-session begin / end documents the real offline path and the drain mint), and the Z
//! that closes the shift. Each one's form is taken — the print block every route hands out
//! (`printable::build`: the `?print=1` answer and `GET /v1/print/:fn`; the admin print page lays
//! out the same `printable::view` through the same `printable::block`), at the register's own
//! width and at 80 mm — the register's settings are changed through the product's own paths
//! with the shift closed, and the form is taken again:
//! - a tax rate changed, a tax group removed, a payment form renamed → the SAME block, byte for
//!   byte (lines, items, link, numbers, hash): the rates, the tax rows and the payment rows are
//!   the document's own (a receipt's pinned tax snapshot, the Z's own body, the stored `<M NM>`);
//!   the tax letters are the ones its header snapshot recorded (migration 056);
//! - the shop's name, point, address, tax numbers, mode, and a tax group's letter (changed by
//!   hand in the secure database: no product path rewrites a letter) → the SAME block too, the
//!   header and the letters included: the signed bytes carry neither (`<DAT>` holds FN, TN, ZN,
//!   DI only; `<TX>` names a group by its number), so every document names the header and the
//!   letters it was issued under (its header snapshot); the letter of a document issued before
//!   letters were recorded is the one value left on `print_view::FROM_CURRENT_SETTINGS`.
//!
//! A document issued after the change shows the new values (the X and the period report,
//! printed now, today's header and today's letters), and the period report across the change
//! keeps each rate and each form's name as issued — one row each, never merged.
//! The shop data, numbers and names are invented.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Kiev;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, payment_methods, tax_groups};
use prro::runtime::ingress::dto::{CanonicalCommand, CanonicalResponse};
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::offline_sync::return_online_probe;
use prro::services::print_view::{Selector, FROM_CURRENT_SETTINGS};
use prro::services::printable::{self, PrintBlock, PrintSource};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use prro_print::{
    Document, PayClass, RegisterProfile, ReportSection, ShiftReport, TaxKind, TaxRate, Width,
};
use serde_json::{json, Value};

// ── issuing through the real write path ─────────────────────────────────────

fn command(command_type: &str, idem: &str, reference: Value, payload: Value) -> CanonicalCommand {
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": reference,
        "payload": payload,
    }))
    .expect("the command parses")
}

fn totals_only(sale: u64, ret: u64) -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": sale, "return_kopecks": ret}})
}

/// Bread ×2 at 35.00 in group 1 (А) with a 5.00 line discount, wine at 210.00 in group 4 (ГА:
/// VAT 20 % + excise 5 %) with UKTZED and a stamp; paid 275.00 by card through a terminal.
fn online_sale() -> Value {
    json!({
        "direction": "SALE",
        "goods": [
            {"name": "Хліб житній", "quantity_milli": 2000, "price_kopecks": 3500,
             "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
             "discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 500}},
            {"name": "Вино столове біле сухе 0,75 л", "quantity_milli": 1000,
             "price_kopecks": 21000, "tax_group_1": 4, "tax_group_2": 0, "article_code": 202,
             "uktzed": "2204219300", "excise_stamps": ["ABVG123456"]}
        ],
        "payments": [{"type": "CASHLESS_1", "amount_kopecks": 27500, "acquirer_slip": {
            "payment_form_index": 2, "merchant_id": "M0000001", "terminal_id": "T0000001",
            "operation_type": "ОПЛАТА", "pan": "4111XXXXXXXX1111", "approval_code": "123456",
            "payment_system": "ПС-ПРИКЛАД", "transaction_code": "000000000001",
            "fee_kopecks": 125, "cashier_signature_placeholder": false,
            "cardholder_signature_placeholder": false}}],
        "totals": {"sale_kopecks": 27500, "return_kopecks": 0},
    })
}

fn bread_return() -> Value {
    json!({
        "direction": "RETURN",
        "goods": [{"name": "Хліб житній", "quantity_milli": 1000, "price_kopecks": 3500,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
        "payments": [{"type": "CASH", "amount_kopecks": 3500}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 3500},
    })
}

/// Apples 1.5 kg at 40.00 in group 1 (А), 60.00 in cash.
fn apples_cash() -> Value {
    json!({
        "direction": "SALE",
        "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
        "payments": [{"type": "CASH", "amount_kopecks": 6000}],
        "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
    })
}

fn card_advance() -> Value {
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
    })
}

async fn answer(s: &Stand, cmd: &CanonicalCommand) -> CanonicalResponse {
    let r = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    match r.body {
        IngressBody::Success(resp) => {
            assert_eq!(r.http_status, 200, "{resp:?}");
            resp
        }
        other => panic!("{}: expected a success, got {other:?}", cmd.idempotency_key),
    }
}

fn id_of(r: &CanonicalResponse) -> [u8; 16] {
    printable::document_id_from_hex(&r.document_id).expect("the answer's document id")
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

/// Every printable kind, online and offline, issued through the write path; the Z at the end
/// closes the shift.
async fn issue_every_kind(s: &Stand) {
    // The wine is in an excise group: the register may sell it (migration 054).
    prro::admin_w4_z0::set_excise_sale_by(s.db(), FN, Some(true), None, None)
        .await
        .expect("excise sale allowed");
    answer(
        s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(
        s,
        &command("SERVICE_IN", "svc-in", Value::Null, totals_only(50000, 0)),
    )
    .await;
    let sale = answer(s, &command("SELL", "sale", Value::Null, online_sale())).await;
    let sale_number = sale.fiscal_id.clone().expect("online sale number");
    answer(
        s,
        &command("RETURN", "return", json!(sale_number), bread_return()),
    )
    .await;
    answer(
        s,
        &command("CASH_ADVANCE_EPZ", "advance", Value::Null, card_advance()),
    )
    .await;
    answer(
        s,
        &command("SERVICE_OUT", "svc-out", Value::Null, totals_only(0, 10000)),
    )
    .await;
    go_offline_with_codes(s).await;
    answer(s, &command("SELL", "sale-off", Value::Null, apples_cash())).await;
    link_returns_and_drain(s).await;
    answer(s, &command("Z_REPORT", "z", Value::Null, totals_only(0, 0))).await;
}

// ── the forms ───────────────────────────────────────────────────────────────

/// When an X / period form is built (a stored document's form does not read it).
fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap()
}

fn wide() -> Width {
    Width::new(48).expect("80 mm")
}

/// Every document of the register in issue order: `(doc_type, id)`.
async fn documents(s: &Stand) -> Vec<(String, [u8; 16])> {
    let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT doc_type, document_id FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(t, id)| (t, id.try_into().expect("a 16-byte id")))
        .collect()
}

/// The form of a stored document — the print block of `printable::build`, at the register's
/// own width and at 80 mm.
async fn forms(s: &Stand, id: [u8; 16]) -> Result<[PrintBlock; 2], String> {
    let source = PrintSource::Stored(Selector::Id(id));
    let own = printable::build(s.db(), s.app.db_secure(), FN, &source, None, at())
        .await
        .map_err(|e| e.to_string())?;
    let eighty = printable::build(s.db(), s.app.db_secure(), FN, &source, Some(wide()), at())
        .await
        .map_err(|e| e.to_string())?;
    Ok([own, eighty])
}

type Forms = Vec<(String, [PrintBlock; 2])>;

/// The forms of every document of the register; every one must print.
async fn every_form(s: &Stand) -> Forms {
    let mut out = Vec::new();
    for (doc_type, id) in documents(s).await {
        let f = forms(s, id)
            .await
            .unwrap_or_else(|e| panic!("{doc_type}: no form: {e}"));
        out.push((doc_type, f));
    }
    out
}

/// The scenario covers every printable kind, an online and an offline sale.
fn assert_every_kind(forms: &Forms) {
    let kinds: BTreeSet<&str> = forms.iter().map(|(_, f)| f[0].kind.as_str()).collect();
    assert_eq!(
        kinds,
        BTreeSet::from([
            "CASH_ADVANCE",
            "OFFLINE_BEGIN",
            "OFFLINE_END",
            "RETURN",
            "SALE",
            "SERVICE_IN",
            "SERVICE_OUT",
            "SHIFT_OPEN",
            "Z_REPORT",
        ])
    );
    assert!(
        forms
            .iter()
            .any(|(_, f)| f[0].kind == "SALE" && f[0].issued_offline),
        "an offline sale"
    );
    assert!(
        forms
            .iter()
            .any(|(_, f)| f[0].kind == "SALE" && !f[0].issued_offline),
        "an online sale"
    );
}

/// Byte for byte: every document's block (its lines first, for a readable failure; then the
/// whole block — items, link, numbers, hash, time).
fn assert_same_forms(before: &Forms, after: &Forms, change: &str) {
    assert_eq!(before.len(), after.len(), "{change}: the documents");
    for ((doc_type, b), (_, a)) in before.iter().zip(after) {
        for (b, a) in b.iter().zip(a) {
            assert_eq!(
                a.lines, b.lines,
                "{change}: the {doc_type} form at {} characters moved",
                b.width_chars
            );
            assert_eq!(a, b, "{change}: the {doc_type} block moved");
        }
    }
}

/// The labels of a form's lines: each line trimmed and cut before its value.
fn labels(b: &PrintBlock) -> Vec<String> {
    b.lines
        .iter()
        .map(|l| l.trim().split("  ").next().unwrap_or("").trim().to_string())
        .collect()
}

fn has(b: &PrintBlock, label: &str) -> bool {
    labels(b).iter().any(|l| l == label)
}

/// The 80 mm form of the first document of `kind` (and, for a sale, issued online / offline).
fn form_of<'a>(forms: &'a Forms, kind: &str, offline: bool) -> &'a PrintBlock {
    &forms
        .iter()
        .find(|(_, f)| f[1].kind == kind && f[1].issued_offline == offline)
        .unwrap_or_else(|| panic!("no {kind} form"))
        .1[1]
}

// ── the changes, through the product's own paths ────────────────────────────

async fn change_tax_rate(s: &Stand, tx: i64, dtpr: Option<f64>, txpr: Option<f64>) {
    prro::admin_w4_z0::update_tax_rate(s.db(), s.app.db_secure(), FN, tx, dtpr, txpr, None)
        .await
        .unwrap_or_else(|e| panic!("group {tx}: {e:?}"));
}

async fn remove_tax_group(s: &Stand, tx: i64) {
    prro::admin_w4_z0::remove_tax_group(s.db(), s.app.db_secure(), FN, tx)
        .await
        .unwrap_or_else(|e| panic!("group {tx}: {e:?}"));
}

async fn rename_payment_form(s: &Stand, pay_index: i64, name: &str) {
    // The register's REST listener makes it an RS-2 register: a rename keeps the slot's kind,
    // which its guard allows.
    let rs2 = HashSet::from([FN.to_string()]);
    prro::admin_w4_z0::update_payment_method(
        s.db(),
        s.app.db_secure(),
        &rs2,
        FN,
        pay_index,
        Some(name),
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("form {pay_index}: {e:?}"));
}

async fn tax_group(s: &Stand, tx: i64) -> tax_groups::TaxGroup {
    tax_groups::find(s.app.db_secure(), FN, tx)
        .await
        .expect("tax table")
        .expect("the group's row")
}

async fn payment_form_name(s: &Stand, pay_index: i64) -> String {
    payment_methods::find(s.app.db_secure(), FN, pay_index)
        .await
        .expect("payment forms")
        .expect("the form's row")
        .name
}

// ── every kind, after each change ───────────────────────────────────────────

/// Group А to 7 %, group ГА to 14 % + 7.5 % (the levy a 7.5 % rate names `ПФ`), with the shift
/// closed (the product's guard): every form is the one taken before.
#[tokio::test]
async fn every_kind_reprints_byte_for_byte_after_a_tax_rate_changed() {
    let s = stand_with(false).await;
    issue_every_kind(&s).await;
    let before = every_form(&s).await;
    assert_every_kind(&before);
    let sale = form_of(&before, "SALE", false);
    assert!(
        has(sale, "ПДВ А=20.00%") && has(sale, "АКЦ.ПОД. ГА=5.00%"),
        "the sale used both groups: {:#?}",
        sale.lines
    );

    change_tax_rate(&s, 1, None, Some(7.0)).await;
    change_tax_rate(&s, 4, Some(7.5), Some(14.0)).await;
    let (a, ga) = (tax_group(&s, 1).await, tax_group(&s, 4).await);
    assert_eq!(
        (a.txpr, ga.txpr, ga.dtpr),
        (7.0, 14.0, 7.5),
        "the change took"
    );

    assert_same_forms(&before, &every_form(&s).await, "a tax rate changed");
}

/// Groups А and ГА — every group the documents used — removed with the shift closed: every
/// form is the one taken before (no refusal, the same letters and rates).
#[tokio::test]
async fn every_kind_reprints_byte_for_byte_after_a_tax_group_was_removed() {
    let s = stand_with(false).await;
    issue_every_kind(&s).await;
    let before = every_form(&s).await;
    assert_every_kind(&before);

    remove_tax_group(&s, 1).await;
    remove_tax_group(&s, 4).await;
    let active: Vec<i64> = tax_groups::list_active_for_fn(s.app.db_secure(), FN)
        .await
        .expect("tax table")
        .iter()
        .map(|g| g.tx_num)
        .collect();
    assert!(
        !active.contains(&1) && !active.contains(&4),
        "the groups are removed: {active:?}"
    );

    assert_same_forms(&before, &every_form(&s).await, "a tax group was removed");
}

/// The cash form and the card form renamed: every form is the one taken before — a receipt's
/// form names (`<M NM>`) and a Z's (its body) are the document's own.
#[tokio::test]
async fn every_kind_reprints_byte_for_byte_after_a_payment_form_was_renamed() {
    let s = stand_with(false).await;
    issue_every_kind(&s).await;
    let before = every_form(&s).await;
    assert_every_kind(&before);
    assert!(
        has(form_of(&before, "SALE", false), "Картка"),
        "the card sale names its form"
    );
    assert!(
        has(form_of(&before, "Z_REPORT", false), "Готівка"),
        "the Z names the cash form"
    );

    rename_payment_form(&s, 1, "Готівкові кошти").await;
    rename_payment_form(&s, 2, "Платіжна картка").await;
    assert_eq!(
        (
            payment_form_name(&s, 1).await,
            payment_form_name(&s, 2).await
        ),
        ("Готівкові кошти".to_string(), "Платіжна картка".to_string()),
        "the change took"
    );

    assert_same_forms(&before, &every_form(&s).await, "a payment form was renamed");
}

/// The shop's name, point, address, tax numbers and mode changed, and the letters of the two
/// groups the documents used (by hand in the secure database: no product path rewrites a
/// letter). Every form is the one taken before, byte for byte — the HEADER and the LETTERS too:
/// each document is printed under the header and the letters it was issued under (its header
/// snapshot, migration 056, PRRO_GATE-y1j.7), and no header value is left on
/// `print_view::FROM_CURRENT_SETTINGS` (the letter of a document issued before letters were
/// recorded alone is). A document issued after the change shows the new header; the X and the
/// period report, printed now, show today's header and today's letters.
///
/// The name is the one this test had while the header was today's (the open gap it pinned): a
/// renamed test counts as a removed one in the test inventory, so the name stays and the claim
/// is the body's.
#[tokio::test]
async fn the_header_of_a_reprint_is_todays_by_the_list_and_the_document_part_does_not_move() {
    let s = stand_with(false).await;
    issue_every_kind(&s).await;
    let before_forms = every_form(&s).await;
    assert_every_kind(&before_forms);
    let mut before = Vec::new();
    for (doc_type, id) in documents(&s).await {
        let source = PrintSource::Stored(Selector::Id(id));
        let (doc, rp) = printable::view(s.db(), s.app.db_secure(), FN, &source, at())
            .await
            .unwrap_or_else(|e| panic!("{doc_type}: {e}"));
        before.push((doc_type, id, doc, rp));
    }
    let profile_before = before[0].3.profile.clone();
    assert_eq!(
        (
            profile_before.org_name.as_str(),
            profile_before.vat_number.as_deref(),
            profile_before.tax_number.as_str(),
            profile_before.test_mode
        ),
        ("", None, "12345678", true),
        "issued with no shop data, no VAT number, on a test register"
    );

    let changed = fn_cfg::update_org_metadata(
        s.db(),
        FN,
        Some("ТОВ «НОВА ВИГАДАНА НАЗВА»"),
        Some("Кіоск «Інший»"),
        Some("м. Умовне, вул. Нова, буд. 2"),
    )
    .await
    .expect("shop data");
    assert_eq!(changed, 1);
    // By hand: no path of the product changes the mode after registration (the tax numbers —
    // `admin_w4_z0::set_register_header_by`, `register_header_edit.rs`).
    sqlx::query(
        "UPDATE fiscal_number_config SET tax_number = '87654321', \
         vat_payer_inn = '210987654321', fiscal_mode = 'prod' WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(s.db())
    .await
    .unwrap();
    // No path of the product rewrites a tax letter either: by hand, in the secure database.
    for (tx, letter) in [(1, "Л"), (4, "ЛА")] {
        sqlx::query("UPDATE tax_groups SET letter = ? WHERE fn = ? AND tx_num = ?")
            .bind(letter)
            .bind(FN)
            .bind(tx)
            .execute(s.app.db_secure())
            .await
            .unwrap();
    }

    // No header value is on THE list any more: the tax letter alone is.
    let listed: Vec<&str> = FROM_CURRENT_SETTINGS.iter().map(|(f, _)| *f).collect();
    assert_eq!(listed, ["tax letter"]);
    let todays_profile = RegisterProfile {
        org_name: "ТОВ «НОВА ВИГАДАНА НАЗВА»".into(),
        point_name: "Кіоск «Інший»".into(),
        address: "м. Умовне, вул. Нова, буд. 2".into(),
        tax_number: "87654321".into(),
        vat_number: Some("210987654321".into()),
        test_mode: false,
        ..profile_before.clone()
    };
    assert_eq!(
        prro::services::print_view::register_print(s.db(), FN)
            .await
            .expect("today's profile")
            .profile,
        todays_profile,
        "the change took"
    );
    for (doc_type, id, doc_before, rp_before) in &before {
        let source = PrintSource::Stored(Selector::Id(*id));
        let (doc, rp) = printable::view(s.db(), s.app.db_secure(), FN, &source, at())
            .await
            .unwrap_or_else(|e| panic!("{doc_type}: {e}"));
        assert_eq!(&doc, doc_before, "{doc_type}: the document part moved");
        assert_eq!(
            rp.profile, rp_before.profile,
            "{doc_type}: the header is the one it was issued under"
        );
        assert_eq!(rp.settings, rp_before.settings, "{doc_type}: the paper");
    }
    // Every form, byte for byte, the header and the letters included.
    let after_forms = every_form(&s).await;
    assert_same_forms(
        &before_forms,
        &after_forms,
        "the shop's data and two letters changed",
    );
    let sale_after = form_of(&after_forms, "SALE", false);
    // The register is a VAT payer now: its header carries `ПН`, and the (also changed) tax
    // number is on no form.
    let new_lines = ["ТОВ «НОВА ВИГАДАНА НАЗВА»", "ПН 210987654321"];
    for line in new_lines.into_iter().chain(["ІД 87654321"]) {
        assert!(!has(sale_after, line), "{line}: {:#?}", sale_after.lines);
    }
    for line in ["ІД 12345678", "ПДВ А=20.00%", "АКЦ.ПОД. ГА=5.00%"] {
        assert!(has(sale_after, line), "{line}: {:#?}", sale_after.lines);
    }

    // A document issued after the change carries the new header; the X of its shift and the
    // period report over the earlier Z, printed now, carry today's. (The mode goes back to test
    // first: the stand's register is a test register.)
    sqlx::query("UPDATE fiscal_number_config SET fiscal_mode = 'test' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(s.db())
        .await
        .unwrap();
    let z_before = form_of(&before_forms, "Z_REPORT", false).clone();
    let open = answer(
        &s,
        &command("SHIFT_OPEN", "open-after", Value::Null, totals_only(0, 0)),
    )
    .await;
    let opened_after = forms(&s, id_of(&open))
        .await
        .expect("the new shift's opening");
    let x = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::XReport,
        Some(wide()),
        at(),
    )
    .await
    .expect("the X of the new shift");
    let z_id = documents(&s)
        .await
        .into_iter()
        .find(|(t, _)| t == "Z_REPORT")
        .expect("the Z")
        .1;
    let day = business_day(&s, z_id).await;
    let period = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::Period { from: day, to: day },
        Some(wide()),
        at(),
    )
    .await
    .expect("the period report");
    for (what, form) in [
        ("issued after the change", &opened_after[1]),
        ("the X", &x),
        ("the period report", &period),
    ] {
        for line in new_lines {
            assert!(has(form, line), "{what}: {line}: {:#?}", form.lines);
        }
        assert!(!has(form, "ІД 87654321"), "{what}: {:#?}", form.lines);
    }
    // The period report reads today's letters (the Z's own rows under today's table).
    assert!(
        has(&period, "ПДВ Л=20.00%") && !has(&period, "ПДВ А=20.00%"),
        "{:#?}",
        period.lines
    );
    // ... while the Z issued before it keeps its own.
    let z_now = forms(&s, z_id).await.expect("the Z")[1].clone();
    assert_eq!(z_now, z_before, "the Z reprinted after a new document");
}

// ── across the change: new documents, the period report ─────────────────────

struct AcrossTheChange {
    sale1: [u8; 16],
    z1: [u8; 16],
    sale2: [u8; 16],
    z2: [u8; 16],
    /// The forms of shift 1's sale and Z, taken before the change.
    before: Forms,
    /// The X of shift 2, built while it was open (80 mm).
    x2: PrintBlock,
}

/// Shift 1: a cash sale in group А (20 %), its Z. Then, with the shift closed, group А to 7 % and
/// the cash form renamed. Shift 2: the same sale, its X while open, its Z.
async fn across_the_change(s: &Stand) -> AcrossTheChange {
    answer(
        s,
        &command("SHIFT_OPEN", "open-1", Value::Null, totals_only(0, 0)),
    )
    .await;
    let sale1 = id_of(&answer(s, &command("SELL", "sale-1", Value::Null, apples_cash())).await);
    let z1 = id_of(
        &answer(
            s,
            &command("Z_REPORT", "z-1", Value::Null, totals_only(0, 0)),
        )
        .await,
    );
    let before = vec![
        ("SELL".to_string(), forms(s, sale1).await.expect("sale 1")),
        ("Z_REPORT".to_string(), forms(s, z1).await.expect("Z 1")),
    ];

    change_tax_rate(s, 1, None, Some(7.0)).await;
    rename_payment_form(s, 1, "Готівкові кошти").await;

    answer(
        s,
        &command("SHIFT_OPEN", "open-2", Value::Null, totals_only(0, 0)),
    )
    .await;
    let sale2 = id_of(&answer(s, &command("SELL", "sale-2", Value::Null, apples_cash())).await);
    let x2 = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::XReport,
        Some(wide()),
        at(),
    )
    .await
    .expect("the X of shift 2");
    let z2 = id_of(
        &answer(
            s,
            &command("Z_REPORT", "z-2", Value::Null, totals_only(0, 0)),
        )
        .await,
    );
    AcrossTheChange {
        sale1,
        z1,
        sale2,
        z2,
        before,
        x2,
    }
}

/// A document issued before the change keeps its values; one issued after shows the new ones —
/// the rate, the form's name; the X of the open shift (built live) shows today's.
#[tokio::test]
async fn a_document_issued_after_the_change_shows_the_new_values() {
    let s = stand_with(false).await;
    let t = across_the_change(&s).await;

    let reprinted = vec![
        (
            "SELL".to_string(),
            forms(&s, t.sale1).await.expect("sale 1"),
        ),
        ("Z_REPORT".to_string(), forms(&s, t.z1).await.expect("Z 1")),
    ];
    assert_same_forms(&t.before, &reprinted, "issued before the change");
    let (sale1, z1) = (&t.before[0].1[1], &t.before[1].1[1]);
    assert!(has(sale1, "ПДВ А=20.00%"), "{:#?}", sale1.lines);
    assert!(
        has(z1, "ПДВ А=20.00%") && has(z1, "Готівка"),
        "{:#?}",
        z1.lines
    );

    let sale2 = forms(&s, t.sale2).await.expect("sale 2");
    let z2 = forms(&s, t.z2).await.expect("Z 2");
    for (what, form) in [("sale 2", &sale2[1]), ("Z 2", &z2[1]), ("X 2", &t.x2)] {
        assert!(
            has(form, "ПДВ А=7.00%") && !has(form, "ПДВ А=20.00%"),
            "{what}: {:#?}",
            form.lines
        );
    }
    for (what, form) in [("Z 2", &z2[1]), ("X 2", &t.x2)] {
        assert!(
            has(form, "Готівкові кошти") && !has(form, "Готівка"),
            "{what}: {:#?}",
            form.lines
        );
    }
}

fn sales_of(doc: &Document) -> &ReportSection {
    match doc {
        Document::ZReport {
            report: ShiftReport { sales, .. },
            ..
        } => sales,
        Document::PeriodReport { report, .. } => &report.sales,
        other => panic!("not a report: {other:?}"),
    }
}

type VatRow = (String, TaxRate, i64, i64);

fn vat_rows(section: &ReportSection) -> Vec<VatRow> {
    section
        .taxes
        .iter()
        .filter(|t| t.kind == TaxKind::Vat)
        .map(|t| (t.letter.clone(), t.rate.clone(), t.turnover_kop, t.tax_kop))
        .collect()
}

fn pay_rows(section: &ReportSection) -> Vec<(PayClass, String, i64)> {
    section
        .payments
        .iter()
        .map(|p| (p.class, p.form_name.clone(), p.sum_kop))
        .collect()
}

/// The document view `printable::view` builds for `source`.
async fn view_of(s: &Stand, source: PrintSource) -> Document {
    printable::view(s.db(), s.app.db_secure(), FN, &source, at())
        .await
        .unwrap_or_else(|e| panic!("{source:?}: {e}"))
        .0
}

async fn business_day(s: &Stand, id: [u8; 16]) -> NaiveDate {
    let ts: String =
        sqlx::query_scalar("SELECT business_ts FROM fiscal_documents WHERE document_id = ?")
            .bind(&id[..])
            .fetch_one(s.db())
            .await
            .unwrap();
    ts.parse::<DateTime<Utc>>()
        .expect("business_ts")
        .with_timezone(&Kiev)
        .date_naive()
}

/// The period report over both Z reports sums what each Z issued: group А at 20 % and at 7 % are
/// two rows, the cash form under its old and its new name two rows — each the Z's own, never
/// merged under one rate or one name; on paper too.
#[tokio::test]
async fn the_period_report_across_the_change_keeps_each_rate_and_form_name_as_issued() {
    let s = stand_with(false).await;
    let t = across_the_change(&s).await;
    let z1 = view_of(&s, PrintSource::Stored(Selector::Id(t.z1))).await;
    let z2 = view_of(&s, PrintSource::Stored(Selector::Id(t.z2))).await;
    let (from, to) = (business_day(&s, t.z1).await, business_day(&s, t.z2).await);
    let period = view_of(&s, PrintSource::Period { from, to }).await;
    let Document::PeriodReport { report, .. } = &period else {
        panic!("a period report: {period:?}")
    };
    assert_eq!(report.z_count, 2);

    let (z1_vat, z2_vat) = (vat_rows(sales_of(&z1)), vat_rows(sales_of(&z2)));
    assert_eq!(
        z1_vat
            .iter()
            .chain(&z2_vat)
            .map(|r| (r.0.as_str(), &r.1, r.2))
            .collect::<Vec<_>>(),
        vec![
            ("А", &TaxRate::Percent("20.00".into()), 6000),
            ("А", &TaxRate::Percent("7.00".into()), 6000),
        ],
        "each Z its own rate"
    );
    assert_eq!(
        vat_rows(sales_of(&period)),
        [z1_vat, z2_vat].concat(),
        "the period: each Z's own row, not merged"
    );
    let (z1_pay, z2_pay) = (pay_rows(sales_of(&z1)), pay_rows(sales_of(&z2)));
    assert_eq!(
        z1_pay.iter().chain(&z2_pay).cloned().collect::<Vec<_>>(),
        vec![
            (PayClass::Cash, "Готівка".to_string(), 6000),
            (PayClass::Cash, "Готівкові кошти".to_string(), 6000),
        ],
        "each Z its own form name"
    );
    assert_eq!(
        pay_rows(sales_of(&period)),
        [z1_pay, z2_pay].concat(),
        "the period: each form name as issued, not merged"
    );
    assert_eq!(sales_of(&period).total_kop, 12000);

    let paper = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::Period { from, to },
        Some(wide()),
        at(),
    )
    .await
    .expect("the period form");
    for label in ["ПДВ А=20.00%", "ПДВ А=7.00%", "Готівка", "Готівкові кошти"]
    {
        assert!(has(&paper, label), "{label}: {:#?}", paper.lines);
    }
}
