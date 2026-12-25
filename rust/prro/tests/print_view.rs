//! Receipt printing, slice D — the print view builder (`services::print_view`) over a ledger the
//! REAL write path filled.
//!
//! Every document is issued through the ONE production write path (`handle_command` → inline)
//! on the console stand, whose tax service is a stub that accepts everything (nothing contacts
//! a real server): shift open, service cash in, an online card sale (two tax groups, a line
//! discount, an excise line with UKTZED and a stamp, a card slip with a fee), a return naming
//! it, service cash out, an offline sale through the real offline path (which also mints the
//! offline-session begin document), the drain (which mints the end document), and a Z. Then the
//! view of each is built through every selector, laid out and rendered with
//! `prro_print::render_text` at 29 and 40 characters, and compared with the readable golden
//! files in `tests/print_view_golden/`.
//!
//! The business time and the document hash differ on every run, so the goldens are rendered
//! from the view with those two fields replaced by fixed values; both are asserted against the
//! ledger separately. To (re)write the goldens after an intended change:
//! `PRRO_PRINT_VIEW_BLESS=1 cargo nextest run -p prro --features test-support --test print_view`,
//! then read the diff. The shop data are invented.

mod admin_ui_common;
mod common;
mod console_stand;

use std::path::PathBuf;

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use chrono_tz::Europe::Kiev;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::{DriverId, ShiftId};
use prro::db::repositories::tax_groups;
use prro::runtime::ingress::convert::aggregate_z_payload_for_shift;
use prro::runtime::ingress::dto::{CanonicalCommand, CanonicalResponse};
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::offline_sync::return_online_probe;
use prro::services::period_report::z_totals;
use prro::services::print_view::{
    document_view, period_report_view, register_print, x_report_view, Missing, NotPrintable,
    PrintViewError, Selector, PRODUCT_LINE,
};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use prro_print::{
    layout, link_for, render_text, DocNumber, Document, LocalDateTime, PayClass, RegisterProfile,
    ReportSection, Stamp, TaxKind, TaxRate, Width,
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

/// The online sale: bread ×2 at 35.00 in group 1 (А) with a 5.00 line discount, wine at 210.00
/// in group 4 (ГА: VAT 20 % + excise 5 %) with UKTZED and an excise stamp; paid 275.00 by card
/// through a terminal (slip with a 1.25 fee).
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

fn apples_cash() -> Value {
    json!({
        "direction": "SALE",
        "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
        "payments": [{"type": "CASH", "amount_kopecks": 6000}],
        "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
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

// ── the ledger row of an issued document ────────────────────────────────────

struct Issued {
    id: [u8; 16],
    lnd: i64,
    /// The number printed on it: the tax service's (online) or the offline code (offline).
    number: String,
    hash: Option<Vec<u8>>,
    business_ts: String,
    shift_id: Option<Vec<u8>>,
}

type IssuedRow = (
    Vec<u8>,
    i64,
    Option<String>,
    Option<Vec<u8>>,
    String,
    Option<Vec<u8>>,
);

async fn issued(s: &Stand, filter: &str, bind: &str) -> Issued {
    let sql = format!(
        "SELECT document_id, lnd, \
                CASE WHEN offline_fiscal_no IS NOT NULL THEN offline_dps_code \
                     ELSE server_fiscal_no END, \
                unsigned_xml_sha256, business_ts, shift_id \
         FROM fiscal_documents WHERE {filter}"
    );
    let (id, lnd, number, hash, business_ts, shift_id): IssuedRow = sqlx::query_as(&sql)
        .bind(bind)
        .fetch_one(s.db())
        .await
        .unwrap_or_else(|e| panic!("{filter} = {bind}: {e}"));
    Issued {
        id: id.try_into().expect("16-byte id"),
        lnd,
        number: number.expect("an issued document has its printed number"),
        hash,
        business_ts,
        shift_id,
    }
}

async fn by_answer(s: &Stand, r: &CanonicalResponse) -> Issued {
    issued(s, "lower(hex(document_id)) = ?", &r.document_id).await
}

async fn by_type(s: &Stand, doc_type: &str) -> Issued {
    issued(s, "doc_type = ?", doc_type).await
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The stored UTC instant in Kyiv — computed here independently of the builder.
fn kyiv(business_ts: &str) -> LocalDateTime {
    let t: DateTime<Utc> = business_ts.parse().expect("business_ts");
    let k = t.with_timezone(&Kiev);
    LocalDateTime {
        year: k.year() as u16,
        month: k.month() as u8,
        day: k.day() as u8,
        hour: k.hour() as u8,
        minute: k.minute() as u8,
        second: k.second() as u8,
    }
}

fn stamp(doc: &Document) -> Option<&Stamp> {
    match doc {
        Document::Sale { stamp, .. }
        | Document::Return { stamp, .. }
        | Document::ServiceIn { stamp, .. }
        | Document::ServiceOut { stamp, .. }
        | Document::CashAdvance { stamp, .. }
        | Document::ZReport { stamp, .. }
        | Document::ShiftOpen { stamp }
        | Document::OfflineBegin { stamp }
        | Document::OfflineEnd { stamp } => Some(stamp),
        Document::XReport { .. } | Document::PeriodReport { .. } => None,
    }
}

// ── building views ──────────────────────────────────────────────────────────

async fn view(s: &Stand, sel: Selector) -> Result<Document, PrintViewError> {
    document_view(s.db(), s.app.db_secure(), FN, &sel).await
}

/// The view by id; by number and by local number it is the same; its stamp is the ledger's.
async fn view_all(s: &Stand, d: &Issued, what: &str) -> Document {
    let by_id = view(s, Selector::Id(d.id))
        .await
        .unwrap_or_else(|e| panic!("{what}: by id: {e}"));
    assert_eq!(
        view(s, Selector::Number(d.number.clone())).await.as_ref(),
        Ok(&by_id),
        "{what}: by number"
    );
    assert_eq!(
        view(s, Selector::LocalNumber(d.lnd)).await.as_ref(),
        Ok(&by_id),
        "{what}: by local number"
    );
    let st = stamp(&by_id).expect("a stamped document");
    assert_eq!(st.number.as_str(), d.number, "{what}: number");
    assert_eq!(
        st.issued_at,
        kyiv(&d.business_ts),
        "{what}: Kyiv-local time"
    );
    assert_eq!(
        st.doc_hash_hex,
        d.hash.as_deref().map(hex),
        "{what}: own hash"
    );
    assert_eq!(st.cashier, None, "{what}: no cashier name (D5)");
    by_id
}

// ── goldens ─────────────────────────────────────────────────────────────────

const FIXED: LocalDateTime = LocalDateTime {
    year: 2026,
    month: 12,
    day: 13,
    hour: 10,
    minute: 30,
    second: 5,
};
const FIXED_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The view with its run-dependent fields (time, hash, period dates) fixed.
fn normalised(mut doc: Document) -> Document {
    match &mut doc {
        Document::XReport { at, .. } => *at = FIXED,
        Document::PeriodReport { at, report } => {
            *at = FIXED;
            report.first.date = FIXED.date();
            report.last.date = FIXED.date();
            report.period_label = "13.12.2026 - 13.12.2026".to_string();
        }
        _ => {}
    }
    if let Some(st) = stamp_mut(&mut doc) {
        st.issued_at = FIXED;
        if st.doc_hash_hex.is_some() {
            st.doc_hash_hex = Some(FIXED_HASH.to_string());
        }
    }
    doc
}

fn stamp_mut(doc: &mut Document) -> Option<&mut Stamp> {
    match doc {
        Document::Sale { stamp, .. }
        | Document::Return { stamp, .. }
        | Document::ServiceIn { stamp, .. }
        | Document::ServiceOut { stamp, .. }
        | Document::CashAdvance { stamp, .. }
        | Document::ZReport { stamp, .. }
        | Document::ShiftOpen { stamp }
        | Document::OfflineBegin { stamp }
        | Document::OfflineEnd { stamp } => Some(stamp),
        Document::XReport { .. } | Document::PeriodReport { .. } => None,
    }
}

fn rendered(doc: &Document, profile: &RegisterProfile, width: u16) -> Vec<String> {
    let items = layout(doc, profile, &Default::default()).expect("the layout takes the view");
    render_text(&items, Width::new(width).expect("width"))
}

fn golden_text(name: &str, doc: &Document, profile: &RegisterProfile, width: u16) -> String {
    let mut s =
        format!("# {name}: render_text at {width} characters, between bars; time and hash fixed\n");
    for line in rendered(doc, profile, width) {
        s.push_str(&format!("|{line}|\n"));
    }
    if let Some(link) = link_for(doc, &profile.fiscal_number) {
        s.push_str(&format!("# QR {link}\n"));
    }
    s
}

/// Compare (or, with `PRRO_PRINT_VIEW_BLESS`, write) the goldens of one view at 29 and 40.
fn check_golden(name: &str, doc: &Document, profile: &RegisterProfile) {
    let doc = normalised(doc.clone());
    for width in [29u16, 40] {
        let actual = golden_text(name, &doc, profile, width);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("print_view_golden")
            .join(format!("{name}_{width}.txt"));
        if std::env::var_os("PRRO_PRINT_VIEW_BLESS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &actual).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("missing golden {}", path.display()));
        assert_eq!(expected, actual, "golden {name}_{width} differs");
    }
}

// ── the scenario ────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_issued_kind_is_printable_from_the_ledger_through_every_selector() {
    let s = stand_with(false).await;
    // The wine is in an excise group: the register may sell it (migration 054).
    prro::admin_w4_z0::set_excise_sale_by(s.db(), FN, Some(true), None, None)
        .await
        .expect("excise sale allowed");

    // ── issue through the real write path ──
    let open = answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    let svc_in = answer(
        &s,
        &command("SERVICE_IN", "svc-in", Value::Null, totals_only(50000, 0)),
    )
    .await;
    let sale = answer(&s, &command("SELL", "sale", Value::Null, online_sale())).await;
    let sale_number = sale.fiscal_id.clone().expect("online sale number");
    let ret = answer(
        &s,
        &command("RETURN", "return", json!(sale_number), bread_return()),
    )
    .await;
    let svc_out = answer(
        &s,
        &command("SERVICE_OUT", "svc-out", Value::Null, totals_only(0, 10000)),
    )
    .await;
    let x_at = Utc.with_ymd_and_hms(2026, 12, 13, 8, 0, 0).unwrap();
    let x = x_report_view(s.db(), s.app.db_secure(), FN, x_at)
        .await
        .expect("X of the open shift");

    go_offline_with_codes(&s).await;
    let off = answer(&s, &command("SELL", "sale-off", Value::Null, apples_cash())).await;
    let off_row = by_answer(&s, &off).await;
    let off_before_drain = view_all(&s, &off_row, "offline sale before the drain").await;
    link_returns_and_drain(&s).await;
    let z = answer(
        &s,
        &command("Z_REPORT", "z", Value::Null, totals_only(0, 0)),
    )
    .await;

    // The shop data are set after issuing: the header is read at print time.
    sqlx::query(
        "UPDATE fiscal_number_config SET org_name = 'ТОВ «ВИГАДАНА КРАМНИЦЯ»', \
         point_name = 'Магазин «Приклад»', org_address = 'м. Умовне, вул. Вигадана, буд. 1', \
         vat_payer_inn = '123456789012', fiscal_mode = 'prod' WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(s.db())
    .await
    .unwrap();
    let rp = register_print(s.db(), FN).await.expect("register profile");
    let profile = &rp.profile;
    assert_eq!(profile.product_line, PRODUCT_LINE);
    assert_eq!(rp.settings.width(), Width::PAPER_58, "58 mm by default");
    assert!(!profile.test_mode && profile.show_slip && !profile.show_cashier);
    assert_eq!(profile.vat_number.as_deref(), Some("123456789012"));

    // ── every kind, every selector ──
    let shift_open = view_all(&s, &by_answer(&s, &open).await, "shift open").await;
    let service_in = view_all(&s, &by_answer(&s, &svc_in).await, "service in").await;
    let sale_row = by_answer(&s, &sale).await;
    let sale_view = view_all(&s, &sale_row, "online sale").await;
    let return_view = view_all(&s, &by_answer(&s, &ret).await, "return").await;
    let service_out = view_all(&s, &by_answer(&s, &svc_out).await, "service out").await;
    let begin = view_all(
        &s,
        &by_type(&s, "OFFLINE_SESSION_BEGIN").await,
        "offline begin",
    )
    .await;
    let off_view = view_all(&s, &off_row, "offline sale after the drain").await;
    let end = view_all(&s, &by_type(&s, "OFFLINE_SESSION_END").await, "offline end").await;
    let z_row = by_answer(&s, &z).await;
    let z_view = view_all(&s, &z_row, "Z").await;

    assert!(matches!(shift_open, Document::ShiftOpen { .. }));
    assert!(matches!(
        service_in,
        Document::ServiceIn {
            amount_kop: 50000,
            ..
        }
    ));
    assert!(matches!(
        service_out,
        Document::ServiceOut {
            amount_kop: 10000,
            ..
        }
    ));
    assert!(matches!(begin, Document::OfflineBegin { .. }));
    assert!(matches!(end, Document::OfflineEnd { .. }));

    // ── the online sale: numbers, items, payment, taxes as signed ──
    let Document::Sale { stamp: st, receipt } = &sale_view else {
        panic!("a sale: {sale_view:?}")
    };
    assert_eq!(st.number, DocNumber::Online(sale_number.clone()));
    assert_eq!(receipt.total_kop, 27500);
    let bread = &receipt.lines[0];
    assert_eq!(
        (
            bread.qty_milli,
            bread.price_kop,
            bread.sum_kop,
            bread.adjust_kop
        ),
        (2000, 3500, 7000, -500),
        "the line value BEFORE its discount, the discount signed beside it"
    );
    assert_eq!(bread.tax_letters, "А");
    let wine = &receipt.lines[1];
    assert_eq!(wine.tax_letters, "ГА");
    assert_eq!(wine.uktzed.as_deref(), Some("2204219300"));
    assert_eq!(wine.excise_stamps, vec!["ABVG123456".to_string()]);
    assert_eq!(wine.code.as_deref(), Some("202"));
    let card = &receipt.payments[0];
    assert_eq!((card.class, card.sum_kop), (PayClass::Cashless, 27500));
    let slip = card.slip.as_ref().expect("the card slip");
    assert_eq!(slip.fee_kop, Some(125), "the fee is stored in kopecks");
    assert_eq!(slip.card.as_deref(), Some("4111XXXXXXXX1111"));
    assert_eq!(slip.terminal.as_deref(), Some("T0000001"));
    let taxes: Vec<(bool, &str, &TaxRate)> = receipt
        .taxes
        .iter()
        .map(|t| (t.kind == TaxKind::Vat, t.letter.as_str(), &t.rate))
        .collect();
    assert_eq!(
        taxes,
        vec![
            (true, "А", &TaxRate::Percent("20.00".into())),
            (true, "ГА", &TaxRate::Percent("20.00".into())),
            (false, "ГА", &TaxRate::Percent("5.00".into())),
        ]
    );
    let sale_link = link_for(&sale_view, FN).expect("a sale has a QR");
    assert!(
        sale_link.contains(&format!("id={sale_number}&")),
        "{sale_link}"
    );
    assert!(!sale_link.contains("mac="), "online: no mac — {sale_link}");

    let Document::Return { receipt: r, .. } = &return_view else {
        panic!("a return: {return_view:?}")
    };
    assert_eq!((r.payments[0].class, r.total_kop), (PayClass::Cash, 3500));

    // ── the offline sale: offline number, mark, hash, link with mac; unchanged by the drain ──
    assert_eq!(
        off_view, off_before_drain,
        "the drain changes nothing printed"
    );
    let Document::Sale { stamp: ost, .. } = &off_view else {
        panic!("a sale: {off_view:?}")
    };
    assert!(off_row.number.starts_with("cOde-"), "{}", off_row.number);
    assert_eq!(ost.number, DocNumber::Offline(off_row.number.clone()));
    let off_hash = hex(off_row.hash.as_deref().expect("its own hash"));
    let off_link = link_for(&off_view, FN).expect("a sale has a QR");
    assert!(
        off_link.contains(&format!("id={}&", off_row.number))
            && off_link.ends_with(&format!("&mac={off_hash}")),
        "{off_link}"
    );
    let off_text = rendered(&off_view, profile, 40);
    assert!(
        off_text.iter().any(|l| l.trim() == "офлайн"),
        "{off_text:#?}"
    );
    let joined: String = off_text.iter().map(|l| l.trim()).collect();
    assert!(joined.contains(&off_hash), "the control number is printed");
    assert!(
        rendered(&sale_view, profile, 40)
            .iter()
            .any(|l| l.trim() == "онлайн"),
        "the online mark"
    );

    // ── the Z equals the gateway's own aggregate of its shift ──
    let Document::ZReport { report, .. } = &z_view else {
        panic!("a Z: {z_view:?}")
    };
    let shift_id: [u8; 16] = z_row.shift_id.clone().unwrap().try_into().unwrap();
    let agg = aggregate_z_payload_for_shift(s.db(), FN, ShiftId::from_bytes(shift_id))
        .await
        .expect("the aggregate of the Z's shift");
    let agg = z_totals(&agg.payload_json).expect("the aggregate reads");
    let sum_in: i64 = agg.payments.iter().map(|p| p.sum_in_kop).sum();
    let sum_out: i64 = agg.payments.iter().map(|p| p.sum_out_kop).sum();
    assert_eq!(report.sales.total_kop, sum_in);
    assert_eq!(report.sales.receipt_count, Some(agg.sell_count));
    let returns = report.returns.as_ref().expect("the shift had a return");
    assert_eq!(returns.total_kop, sum_out);
    assert_eq!(returns.receipt_count, Some(agg.return_count));
    // The VAT rows, then the excise rows (group ГА: excise 5 %) with the excise the signed Z
    // carries (`DTI`, the aggregate's `dti`); `ПОДАТОК` counts both.
    let sales_tax: Vec<(bool, i64, i64)> = report
        .sales
        .taxes
        .iter()
        .map(|t| (t.kind == TaxKind::Vat, t.turnover_kop, t.tax_kop))
        .collect();
    let sold: Vec<_> = agg
        .tax_summaries
        .iter()
        .filter(|t| t.smi != 0 || t.txi != 0)
        .collect();
    let agg_sales_tax: Vec<(bool, i64, i64)> = sold
        .iter()
        .map(|t| (true, t.smi, t.txi))
        .chain(
            sold.iter()
                .filter(|t| t.dti != Some(0))
                .map(|t| (false, t.smi, t.dti.expect("the excise of the aggregate"))),
        )
        .collect();
    assert_eq!(sales_tax, agg_sales_tax);
    assert_eq!(
        sales_tax.iter().filter(|t| !t.0).count(),
        1,
        "one excise row: ГА"
    );
    assert_eq!(
        report.sales.tax_total_kop,
        agg.tax_summaries
            .iter()
            .map(|t| t.txi + t.dti.expect("the excise of the aggregate"))
            .sum::<i64>()
    );
    // The printed excise is the one the Z signed through the write path carries.
    let z_xml: String = signed_payload_xml(&s, &z_row)
        .await
        .iter()
        .map(|&b| b as char)
        .collect();
    let printed_excise = report
        .sales
        .taxes
        .iter()
        .find(|t| t.kind != TaxKind::Vat)
        .expect("the excise row");
    assert!(
        z_xml.contains(&format!("<TXS DTI=\"{}\" ", printed_excise.tax_kop)),
        "the signed Z's DTI (its first attribute when written): {z_xml}"
    );
    let agg_service: (i64, i64) = agg
        .service_cash
        .iter()
        .fold((0, 0), |a, r| (a.0 + r.sum_in_kop, a.1 + r.sum_out_kop));
    assert_eq!((report.service_in_kop, report.service_out_kop), agg_service);
    assert_eq!(
        (report.service_in_kop, report.service_out_kop),
        (50000, 10000)
    );
    let closing: i64 = sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
        .bind(&shift_id[..])
        .fetch_one(s.db())
        .await
        .unwrap();
    assert_eq!(
        report.cash_in_safe_kop,
        Some(closing),
        "the closed shift's closing cash"
    );

    // ── the X of the open shift (before the offline sale) and the period ──
    let Document::XReport {
        report: xr,
        x_number,
        shift_number,
        ..
    } = &x
    else {
        panic!("an X: {x:?}")
    };
    assert_eq!((*x_number, *shift_number), (None, None));
    assert_eq!(xr.sales.receipt_count, Some(1));
    assert_eq!(xr.sales.total_kop, 27500);
    let z_day = z_row
        .business_ts
        .parse::<DateTime<Utc>>()
        .unwrap()
        .with_timezone(&Kiev)
        .date_naive();
    let period = period_report_view(s.db(), s.app.db_secure(), FN, z_day, z_day, x_at)
        .await
        .expect("the period of the Z");
    let Document::PeriodReport { report: pr, .. } = &period else {
        panic!("a period: {period:?}")
    };
    assert_eq!(
        (pr.z_count, pr.sales.total_kop),
        (1, report.sales.total_kop)
    );

    // ── "last" selectors ──
    assert_eq!(view(&s, Selector::LastReceipt).await, Ok(off_view.clone()));
    assert_eq!(view(&s, Selector::LastZ).await, Ok(z_view.clone()));

    // ── goldens ──
    for (name, doc) in [
        ("shift_open", &shift_open),
        ("service_in", &service_in),
        ("sale_online", &sale_view),
        ("return", &return_view),
        ("service_out", &service_out),
        ("x_report", &x),
        ("offline_begin", &begin),
        ("sale_offline", &off_view),
        ("offline_end", &end),
        ("z_report", &z_view),
        ("period_report", &period),
    ] {
        check_golden(name, doc, profile);
    }

    // ── a reprint after the tax settings changed shows what was signed ──
    tax_groups::update_rates(s.app.db_secure(), FN, 1, 0.0, 7.0, 0, 0)
        .await
        .expect("group А to 7 %");
    tax_groups::soft_delete(s.app.db_secure(), FN, 4)
        .await
        .expect("group ГА deleted");
    assert_eq!(
        view(&s, Selector::Id(sale_row.id)).await,
        Ok(sale_view.clone()),
        "letters and rates of the original"
    );

    // ── refusals ──
    let not_found = Err(PrintViewError::NotFound(Missing::Document));
    assert_eq!(view(&s, Selector::Id([0x5A; 16])).await, not_found);
    assert_eq!(view(&s, Selector::Number("nope".into())).await, not_found);
    assert_eq!(view(&s, Selector::LocalNumber(9999)).await, not_found);
    assert_eq!(
        document_view(
            s.db(),
            s.app.db_secure(),
            "4000000099",
            &Selector::Id(sale_row.id)
        )
        .await,
        not_found,
        "another register's document"
    );
    assert_eq!(
        register_print(s.db(), "4000000099").await,
        Err(PrintViewError::NotFound(Missing::Register))
    );
    assert_eq!(
        x_report_view(s.db(), s.app.db_secure(), FN, x_at).await,
        Err(PrintViewError::NotFound(Missing::OpenShift)),
        "no open shift after the Z"
    );
    let day_before = z_day.pred_opt().unwrap();
    assert_eq!(
        period_report_view(s.db(), s.app.db_secure(), FN, day_before, day_before, x_at).await,
        Err(PrintViewError::NotFound(Missing::ZReportsInPeriod))
    );
    assert_eq!(
        period_report_view(s.db(), s.app.db_secure(), FN, z_day, day_before, x_at).await,
        Err(PrintViewError::InvertedPeriod)
    );
    // Not a receipt in these states, though the row keeps its number. (The builder only reads;
    // the states are set by hand to exercise every refusal.)
    for state in [
        "PREPARED",
        "SIGNED",
        "REJECTED",
        "CANCELLED",
        "ABORTED",
        "REQUIRES_MANUAL_RECONCILIATION",
    ] {
        set_state(&s, &sale_row, state).await;
        assert_eq!(
            view(&s, Selector::Id(sale_row.id)).await,
            Err(PrintViewError::NotPrintable(NotPrintable::NotIssued {
                state: state.to_string()
            })),
            "{state}"
        );
    }
    set_state(&s, &sale_row, "ACK").await;
    // The latest receipt is skipped by "last" once it is not printable.
    set_state(&s, &off_row, "CANCELLED").await;
    assert_eq!(
        view(&s, Selector::LastReceipt).await,
        Ok(return_view.clone())
    );
}

async fn set_state(s: &Stand, d: &Issued, state: &str) {
    sqlx::query("UPDATE fiscal_documents SET state = ? WHERE document_id = ?")
        .bind(state)
        .bind(&d.id[..])
        .execute(s.db())
        .await
        .unwrap();
}

/// A cash advance to a cardholder is printable through every selector: the sum paid out and
/// the card slip as they were stored at issue (no fee is stored for a cash advance).
#[tokio::test]
async fn a_cash_advance_is_printable_with_its_sum_and_card_slip() {
    let s = stand_with(false).await;
    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_IN", "svc-in", Value::Null, totals_only(50000, 0)),
    )
    .await;
    let advance_payload = json!({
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
    });
    let issued = answer(
        &s,
        &command("CASH_ADVANCE_EPZ", "advance", Value::Null, advance_payload),
    )
    .await;
    let row = by_answer(&s, &issued).await;
    let doc = view_all(&s, &row, "cash advance").await;
    let Document::CashAdvance { stamp, advance } = &doc else {
        panic!("a cash advance: {doc:?}")
    };
    assert!(matches!(stamp.number, DocNumber::Online(_)));
    assert_eq!(advance.sum_kop, 20000);
    let slip = advance.slip.as_ref().expect("the card slip");
    assert_eq!(slip.merchant.as_deref(), Some("M0000001"));
    assert_eq!(slip.terminal.as_deref(), Some("T0000001"));
    assert_eq!(slip.operation.as_deref(), Some("ВИДАЧА ГОТІВКИ"));
    assert_eq!(slip.card.as_deref(), Some("4111XXXXXXXX1111"));
    assert_eq!(slip.payment_system.as_deref(), Some("ПС-ПРИКЛАД"));
    assert_eq!(slip.auth_code.as_deref(), Some("123456"));
    assert_eq!(slip.rrn.as_deref(), Some("000000000002"));
    assert_eq!(slip.fee_kop, None);
}

/// `(letter, turnover, tax)` of every tax row of a report section.
fn tax_rows(section: &ReportSection) -> Vec<(&str, i64, i64)> {
    section
        .taxes
        .iter()
        .map(|t| (t.letter.as_str(), t.turnover_kop, t.tax_kop))
        .collect()
}

fn card_advance() -> Value {
    json!({
        "direction": "SALE",
        "goods": [],
        "payments": [{"type": "CASHLESS_1", "amount_kopecks": 20000, "acquirer_slip": {
            "payment_form_index": 2, "merchant_id": "M0000001", "terminal_id": "T0000001",
            "operation_type": "ВИДАЧА ГОТІВКИ", "pan": "4111XXXXXXXX1111",
            "approval_code": "123456", "payment_system": "ПС-ПРИКЛАД",
            "transaction_code": "000000000003", "fee_kopecks": 0,
            "cashier_signature_placeholder": false,
            "cardholder_signature_placeholder": false}}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 0},
    })
}

/// The report bodies (X, Z) print a section and a tax row only where there was turnover, each
/// group with its own turnover. Shift 1: sales in two tax groups (А 20 % with a line discount,
/// Б 0 %) — its X, before any return, has no returns section and keeps the Б row although its
/// tax is zero; then a return in group А only, a cash advance and service cash — its Z has the
/// returns section with the А row alone and the advances block. Shift 2: a return only — its Z
/// has an empty sales side and the returns section, and no advances block.
#[tokio::test]
async fn a_report_prints_a_section_and_a_tax_row_only_where_there_was_turnover() {
    let s = stand_with(false).await;
    // Migration 052: shift 2's cash return is paid from the drawer CARRIED from shift 1 — a
    // register setting whose default (RESET) would open shift 2 with 0.
    prro::admin_w4_z0::set_cash_carry_by(
        s.db(),
        FN,
        prro::db::repositories::cash_carry_settings::CashCarryMode::Carry,
        None,
    )
    .await
    .expect("the register carries its drawer");
    answer(
        &s,
        &command("SHIFT_OPEN", "open-1", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_IN", "svc-in", Value::Null, totals_only(50000, 0)),
    )
    .await;
    let two_groups = json!({
        "direction": "SALE",
        "goods": [
            {"name": "Хліб житній", "quantity_milli": 2000, "price_kopecks": 3500,
             "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
             "discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 500}},
            {"name": "Молоко", "quantity_milli": 1000, "price_kopecks": 5000,
             "tax_group_1": 2, "tax_group_2": 0, "article_code": 102}
        ],
        "payments": [{"type": "CASH", "amount_kopecks": 11500}],
        "totals": {"sale_kopecks": 11500, "return_kopecks": 0},
    });
    let sale = answer(&s, &command("SELL", "sale", Value::Null, two_groups)).await;
    let sale_number = sale.fiscal_id.clone().expect("online sale number");

    // The receipt's own tax rows: each group's turnover after the line discount.
    let sale_row = by_answer(&s, &sale).await;
    let Ok(Document::Sale { receipt, .. }) = view(&s, Selector::Id(sale_row.id)).await else {
        panic!("the sale is printable")
    };
    assert_eq!(
        receipt
            .taxes
            .iter()
            .map(|t| (t.letter.as_str(), t.turnover_kop, t.tax_kop))
            .collect::<Vec<_>>(),
        vec![("А", 6500, 1083), ("Б", 5000, 0)]
    );

    // X before any return: the sales side only; the 0 % row is kept.
    let x_at = Utc.with_ymd_and_hms(2026, 12, 13, 8, 0, 0).unwrap();
    let Ok(Document::XReport { report: x, .. }) =
        x_report_view(s.db(), s.app.db_secure(), FN, x_at).await
    else {
        panic!("the X of the open shift")
    };
    assert_eq!(tax_rows(&x.sales), vec![("А", 6500, 1083), ("Б", 5000, 0)]);
    assert_eq!((x.sales.receipt_count, x.sales.total_kop), (Some(1), 11500));
    assert_eq!(x.sales.not_subject_to_vat_kop, 5000, "no VAT on «Б»");
    assert_eq!(x.returns, None, "no return yet: no returns section");
    assert_eq!(x.advances, None, "no cash advance yet");

    let ret = json!({
        "direction": "RETURN",
        "goods": [{"name": "Хліб житній", "quantity_milli": 1000, "price_kopecks": 3500,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
        "payments": [{"type": "CASH", "amount_kopecks": 3500}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 3500},
    });
    answer(
        &s,
        &command("RETURN", "return-1", json!(sale_number), ret.clone()),
    )
    .await;
    answer(
        &s,
        &command("CASH_ADVANCE_EPZ", "advance", Value::Null, card_advance()),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_OUT", "svc-out", Value::Null, totals_only(0, 5000)),
    )
    .await;
    let z1 = answer(
        &s,
        &command("Z_REPORT", "z-1", Value::Null, totals_only(0, 0)),
    )
    .await;
    let z1_row = by_answer(&s, &z1).await;
    let Ok(Document::ZReport { report: z, .. }) = view(&s, Selector::Id(z1_row.id)).await else {
        panic!("the first Z is printable")
    };
    assert_eq!(tax_rows(&z.sales), vec![("А", 6500, 1083), ("Б", 5000, 0)]);
    let returns = z.returns.as_ref().expect("the shift had a return");
    assert_eq!(
        tax_rows(returns),
        vec![("А", 3500, 583)],
        "group Б had no returns: no row"
    );
    assert_eq!((returns.receipt_count, returns.total_kop), (Some(1), 3500));
    assert_eq!(
        z.advances.map(|a| (a.count, a.sum_kop)),
        Some((1, 20000)),
        "the advances block"
    );
    assert_eq!((z.service_in_kop, z.service_out_kop), (50000, 5000));

    // Shift 2: a return only.
    answer(
        &s,
        &command("SHIFT_OPEN", "open-2", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(&s, &command("RETURN", "return-2", json!(sale_number), ret)).await;
    let z2 = answer(
        &s,
        &command("Z_REPORT", "z-2", Value::Null, totals_only(0, 0)),
    )
    .await;
    let z2_row = by_answer(&s, &z2).await;
    let Ok(Document::ZReport { report: z, .. }) = view(&s, Selector::Id(z2_row.id)).await else {
        panic!("the second Z is printable")
    };
    assert_eq!(z.sales.receipt_count, Some(0));
    assert!(z.sales.payments.is_empty() && z.sales.taxes.is_empty());
    assert_eq!((z.sales.total_kop, z.sales.tax_total_kop), (0, 0));
    let returns = z.returns.as_ref().expect("the shift had a return");
    assert_eq!(tax_rows(returns), vec![("А", 3500, 583)]);
    assert_eq!(z.advances, None);
}

// ── row 8: the barcode ──────────────────────────────────────────────────────

/// A cash sale, one item per combination: wine (UKTZED, barcode, article code 202, excise
/// stamp), bread (barcode, article code 101, no UKTZED), apples (article code 303 only), juice
/// (UKTZED, article code 404, no barcode). 355.00 cash.
fn barcode_sale() -> Value {
    json!({
        "direction": "SALE",
        "goods": [
            {"name": "Вино столове біле сухе 0,75 л", "quantity_milli": 1000,
             "price_kopecks": 21000, "tax_group_1": 4, "tax_group_2": 0, "article_code": 202,
             "uktzed": "2204219300", "excise_stamps": ["ABVG123456"],
             "barcode": "4820000000017"},
            {"name": "Хліб житній", "quantity_milli": 1000, "price_kopecks": 3500,
             "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
             "barcode": "4820000000024"},
            {"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
             "tax_group_1": 1, "tax_group_2": 0, "article_code": 303},
            {"name": "Сік яблучний 1 л", "quantity_milli": 1000, "price_kopecks": 5000,
             "tax_group_1": 1, "tax_group_2": 0, "article_code": 404,
             "uktzed": "2009799000"}
        ],
        "payments": [{"type": "CASH", "amount_kopecks": 35500}],
        "totals": {"sale_kopecks": 35500, "return_kopecks": 0},
    })
}

/// The bread back, with its barcode. 35.00 cash.
fn bread_return_with_barcode() -> Value {
    json!({
        "direction": "RETURN",
        "goods": [{"name": "Хліб житній", "quantity_milli": 1000, "price_kopecks": 3500,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 101,
                   "barcode": "4820000000024"}],
        "payments": [{"type": "CASH", "amount_kopecks": 3500}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 3500},
    })
}

/// Apples with a barcode, sold offline. 60.00 cash.
fn apples_with_barcode() -> Value {
    json!({
        "direction": "SALE",
        "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303,
                   "barcode": "4820000000031"}],
        "payments": [{"type": "CASH", "amount_kopecks": 6000}],
        "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
    })
}

/// The stored signed XML (`document_files`, `PAYLOAD_XML`) of a document, as bytes.
async fn signed_payload_xml(s: &Stand, d: &Issued) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT content FROM document_files WHERE document_id = ? AND kind = 'PAYLOAD_XML'",
    )
    .bind(&d.id[..])
    .fetch_one(s.db())
    .await
    .expect("the signed payload XML")
}

/// The rendered lines at `width` that start with the barcode label, trimmed.
fn barcode_lines(doc: &Document, profile: &RegisterProfile, width: u16) -> Vec<String> {
    rendered(doc, profile, width)
        .iter()
        .map(|l| l.trim_end().to_string())
        .filter(|l| l.starts_with("ШК"))
        .collect()
}

/// Row 8 (operator, 2026-12-13): an item's barcode is printed, labelled `ШК`, when one was
/// passed — read from the STORED document (the same signer parse the UKTZED code and the stamps
/// come from; the very value signed as `<P CD>`), on an online sale, a return and an offline
/// sale, at 29 and at 40 characters; an item without one prints no such line. Nothing is
/// migrated: a document stored earlier holds its barcode in the same stored field.
#[tokio::test]
async fn an_items_barcode_is_printed_from_the_stored_document_on_every_receipt_kind() {
    let s = stand_with(false).await;
    // The wine is in an excise group: the register may sell it (migration 054).
    prro::admin_w4_z0::set_excise_sale_by(s.db(), FN, Some(true), None, None)
        .await
        .expect("excise sale allowed");
    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    let sale = answer(&s, &command("SELL", "sale", Value::Null, barcode_sale())).await;
    let sale_number = sale.fiscal_id.clone().expect("online sale number");
    let ret = answer(
        &s,
        &command(
            "RETURN",
            "return",
            json!(sale_number),
            bread_return_with_barcode(),
        ),
    )
    .await;
    go_offline_with_codes(&s).await;
    let off = answer(
        &s,
        &command("SELL", "sale-off", Value::Null, apples_with_barcode()),
    )
    .await;
    let rp = register_print(s.db(), FN).await.expect("register profile");
    let profile = &rp.profile;

    // The online sale: the view carries each item's barcode, the very value signed as `CD`.
    let sale_row = by_answer(&s, &sale).await;
    let sale_view = view_all(&s, &sale_row, "online sale with barcodes").await;
    let Document::Sale { receipt, .. } = &sale_view else {
        panic!("a sale: {sale_view:?}")
    };
    let barcodes: Vec<Option<&str>> = receipt.lines.iter().map(|l| l.barcode.as_deref()).collect();
    assert_eq!(
        barcodes,
        vec![Some("4820000000017"), Some("4820000000024"), None, None]
    );
    let xml = signed_payload_xml(&s, &sale_row).await;
    for code in ["4820000000017", "4820000000024"] {
        let attr = format!("CD=\"{code}\"");
        assert!(
            xml.windows(attr.len()).any(|w| w == attr.as_bytes()),
            "the signed XML carries {attr}"
        );
    }
    for width in [29u16, 40] {
        assert_eq!(
            barcode_lines(&sale_view, profile, width),
            vec!["ШК 4820000000017", "ШК 4820000000024"],
            "{width}: one line per item with a barcode, none for the apples and the juice"
        );
        // Between quantity and name: UKTZED, barcode (in the UKTZED code's place when there
        // is none), article code, stamp — every combination.
        let lines: Vec<String> = rendered(&sale_view, profile, width)
            .iter()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let after_qty = |qty: &str, n: usize| {
            let at = lines
                .iter()
                .position(|l| l == qty)
                .unwrap_or_else(|| panic!("{width}: `{qty}` not in {lines:#?}"));
            lines[at + 1..at + 1 + n].to_vec()
        };
        assert_eq!(
            after_qty("1.000 x 210.00", 4),
            ["2204219300", "ШК 4820000000017", "202", "А.М. ABVG123456"],
            "{width}: UKTZED + barcode + article code"
        );
        assert_eq!(
            after_qty("1.000 x 35.00", 2),
            ["ШК 4820000000024", "101"],
            "{width}: barcode + article code, no UKTZED"
        );
        assert_eq!(
            after_qty("1.000 x 50.00", 2),
            ["2009799000", "404"],
            "{width}: UKTZED + article code, no barcode"
        );
        assert_eq!(
            after_qty("1.500 x 40.00", 2),
            ["303", "Яблука 60.00 А"],
            "{width}: article code only"
        );
    }

    // The return: its item's barcode.
    let ret_view = view_all(&s, &by_answer(&s, &ret).await, "return with a barcode").await;
    assert!(matches!(ret_view, Document::Return { .. }));
    for width in [29u16, 40] {
        assert_eq!(
            barcode_lines(&ret_view, profile, width),
            vec!["ШК 4820000000024"],
            "{width}"
        );
    }

    // The offline sale: its item's barcode, under the offline mark.
    let off_view = view_all(
        &s,
        &by_answer(&s, &off).await,
        "offline sale with a barcode",
    )
    .await;
    let Document::Sale { stamp: ost, .. } = &off_view else {
        panic!("a sale: {off_view:?}")
    };
    assert!(ost.number.is_offline());
    for width in [29u16, 40] {
        assert_eq!(
            barcode_lines(&off_view, profile, width),
            vec!["ШК 4820000000031"],
            "{width}"
        );
    }
}

/// A test register prints the test title; organisation, point and address unset → empty.
#[tokio::test]
async fn a_test_register_without_shop_data_has_an_empty_header_and_the_test_flag() {
    let s = stand_with(false).await;
    let rp = register_print(s.db(), FN).await.expect("profile");
    assert!(rp.profile.test_mode);
    assert_eq!(
        (
            rp.profile.org_name.as_str(),
            rp.profile.point_name.as_str(),
            rp.profile.address.as_str()
        ),
        ("", "", "")
    );
    assert_eq!(rp.profile.tax_number, "12345678");
    assert_eq!(rp.profile.vat_number, None);
    assert!(rp.profile.footer_lines.is_empty());
    assert!(!rp.settings.layout.copy, "no copy mark (D4)");
    assert_eq!(rp.settings.chars_per_line, None);
}
