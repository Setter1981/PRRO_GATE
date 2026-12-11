//! A tax group with excise inside the price (TXAL=2): VAT is taken on the turnover less the
//! UNROUNDED excise, and the Z report carries the group's excise turnover (`DTI` / `DTO`).
//!
//! Found by the corpus differential against WebCheck's own receipts (2026-12-11). On WebCheck's
//! XML the VAT of an excise group equals `g × r/(100+r) × 100/(100+d)` rounded once, the way
//! WebCheck rounds money — 16 021 of 16 022 tax lines on one register, 1 024 of 1 024 on
//! another — while VAT on `g − round(excise)` missed one line in 25 by a kopeck. The Z report's
//! `TXI` / `TXO` follow the same formula on the shift's turnover, and its `DTI` / `DTO` are the
//! excise of that turnover; the protocol lets a Z leave them out only when they are zero.
//!
//! Every number here is SYNTHETIC: a turnover chosen so that the two formulas give different
//! kopecks (`g = 9`: excise 0.43 → 0, VAT on 9 − 0 is 1.5 → 2, VAT on 9 − 0.43 is 1.43 → 1).

use prro::db::models::enums::{DocState, DocType, FiscalMode, NodeMode, ShiftState};
use prro::db::models::ids::{DocumentId, RequestId, ShiftId};
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::db::repositories::payment_methods::{insert as pm_insert, NewPaymentMethod};
use prro::db::repositories::shifts;
use prro::db::repositories::signing_config_snapshots;
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::ingress::convert::{aggregate_z_payload, convert_to_signer_payload};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::services::write_path::stage_sign::{
    check_payload_from_json_for_testing, z_report_xml_from_json_for_testing,
};
use prro::services::write_path::tax_summary::{ResolvedTaxGroupBps, TaxResolutionSnapshot};
use prro::xml::{build_canonical_xml, calc_tax, CanonicalDoc, DocumentHeader};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

/// Group 1: VAT 20 % with 5 % excise inside the price (ГА). Group 2: VAT 20 % alone (А).
const EXCISE_TX: i64 = 1;
const PLAIN_TX: i64 = 2;

// ── the arithmetic ───────────────────────────────────────────────────────────────────────────

/// `(turnover, VAT %, excise %, VAT, excise)` — the VAT on the turnover less the exact excise.
/// The column `rounded-excise VAT` is what the old formula gave, for the record.
const VECTORS: &[(i64, f64, f64, i64, i64)] = &[
    // 20 % + 5 %: the old formula was one kopeck HIGH (the corpus saw only these).
    (9, 20.0, 5.0, 1, 0),   // rounded-excise VAT 2
    (28, 20.0, 5.0, 4, 1),  // 5
    (72, 20.0, 5.0, 11, 3), // 12
    (91, 20.0, 5.0, 14, 4), // 15
    // Other rates: the excise rounded UP made the old VAT one kopeck LOW.
    (136, 7.0, 5.0, 9, 7),  // 8
    (98, 14.0, 5.0, 12, 5), // 11
    // Where both formulas agree, nothing moves.
    (10, 20.0, 5.0, 2, 1),
    (100, 20.0, 5.0, 16, 5),
    (10_500, 20.0, 5.0, 1_667, 500),
    (1_234_567, 20.0, 5.0, 195_963, 58_789),
    // No VAT rate: excise only.
    (100, 0.0, 5.0, 0, 5),
    // A return's negative turnover mirrors the sale.
    (-9, 20.0, 5.0, -1, 0),
    (-28, 20.0, 5.0, -4, -1),
];

#[test]
fn the_vat_of_an_excise_group_is_taken_on_the_turnover_less_the_unrounded_excise() {
    for &(g, txpr, dtpr, vat, excise) in VECTORS {
        assert_eq!(
            calc_tax(g, txpr, dtpr, 2).expect("valid rates"),
            (vat, excise),
            "turnover {g}, VAT {txpr} %, excise {dtpr} %"
        );
    }
}

#[test]
fn a_group_without_excise_is_unchanged() {
    // TXAL 0 and TXAL 2 with a zero excise rate give the plain VAT.
    assert_eq!(calc_tax(9, 20.0, 0.0, 0).unwrap(), (2, 0));
    assert_eq!(calc_tax(9, 20.0, 0.0, 2).unwrap(), (2, 0));
    assert_eq!(calc_tax(500, 20.0, 0.0, 0).unwrap(), (83, 0));
}

// ── a receipt, from the ingress command to the wire ──────────────────────────────────────────

async fn pools() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open secure");
    pm_insert(
        &secure,
        &NewPaymentMethod {
            fn_id: FN.to_string(),
            pay_index: 1,
            name: "Готівка".to_string(),
            iscash: true,
        },
    )
    .await
    .expect("seed cash");
    (dir, main, secure)
}

fn snapshot() -> TaxResolutionSnapshot {
    TaxResolutionSnapshot::new(vec![
        ResolvedTaxGroupBps {
            tx: EXCISE_TX,
            txpr_bps: 2000,
            dtpr_bps: 500,
            txal: 2,
            txty: 0,
        },
        ResolvedTaxGroupBps {
            tx: PLAIN_TX,
            txpr_bps: 2000,
            dtpr_bps: 0,
            txal: 0,
            txty: 0,
        },
    ])
}

/// A cash sale of one line per `(tax group, sum)`.
fn sale(lines: &[(i64, u64)]) -> CanonicalCommand {
    let total: u64 = lines.iter().map(|(_, sum)| sum).sum();
    let goods: Vec<Value> = lines
        .iter()
        .map(|(tx, sum)| {
            json!({"name": "Товар", "quantity_milli": 1000, "price_kopecks": sum,
                   "tax_group_1": tx, "tax_group_2": 0, "article_code": 42})
        })
        .collect();
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SELL",
        "idempotency_key": "k",
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": "SALE",
            "goods": goods,
            "payments": [{"type": "CASH", "amount_kopecks": total}],
            "totals": {"sale_kopecks": total, "return_kopecks": 0},
        }
    }))
    .expect("the command parses")
}

/// cp1251 bytes → text (ASCII, А..я and the Ukrainian letters are all the wire uses here).
fn text(bytes: Vec<u8>) -> String {
    bytes
        .into_iter()
        .map(|byte| match byte {
            0x00..=0x7F => char::from(byte),
            0xC0..=0xFF => char::from_u32(0x0410 + u32::from(byte - 0xC0)).expect("А..я"),
            0xB2 => 'І',
            0xB3 => 'і',
            0xAF => 'Ї',
            0xBF => 'ї',
            0xAA => 'Є',
            0xBA => 'є',
            0xA5 => 'Ґ',
            0xB4 => 'ґ',
            _ => '?',
        })
        .collect()
}

fn header() -> DocumentHeader {
    DocumentHeader::with_defaults(
        FN.to_string(),
        "12345678".to_string(),
        0,
        "20261211120000".to_string(),
        String::new(),
    )
}

/// Every `<tag …>` of a wire XML, up to its closing `>`.
fn rows<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag} ");
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = xml[from..].find(&open) {
        let start = from + at;
        let end = start + xml[start..].find('>').expect("the row closes");
        out.push(&xml[start..end]);
        from = end;
    }
    out
}

fn row_of_group<'a>(xml: &'a str, tag: &str, tx: i64) -> &'a str {
    let marker = format!(" TX=\"{tx}\"");
    rows(xml, tag)
        .into_iter()
        .find(|row| row.contains(&marker))
        .unwrap_or_else(|| panic!("no <{tag}> of group {tx} in {xml}"))
}

#[tokio::test]
async fn a_receipt_reports_the_vat_of_its_excise_group_on_the_unrounded_excise() {
    let (_dir, main, secure) = pools().await;
    let converted = convert_to_signer_payload(&sale(&[(EXCISE_TX, 91)]), FN, &main, &secure)
        .await
        .expect("converts");
    let check = check_payload_from_json_for_testing(
        header(),
        7,
        &converted.payload_json,
        91,
        Some(&snapshot()),
    )
    .expect("the signer accepts the converted receipt");
    let xml = text(build_canonical_xml(&CanonicalDoc::Sell(check)).expect("xml"));

    let tax = row_of_group(&xml, "TX", EXCISE_TX);
    assert!(tax.contains("DTSM=\"4\""), "{tax}"); // 0.91 × 5/105 = 0.0433 → 0.04
    assert!(tax.contains("TXSM=\"14\""), "{tax}"); // (0.91 − 0.0433) × 20/120 = 0.1444 → 0.14, not 0.15
}

// ── the Z report ─────────────────────────────────────────────────────────────────────────────

async fn open_shift(main: &SqlitePool) -> (ShiftId, i64) {
    fn_repo::insert(
        main,
        &NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed fn_config");
    let snapshot_id = signing_config_snapshots::insert_or_get_id(main, FN, "driver-1", &snapshot())
        .await
        .expect("seed tax snapshot");
    let shift = ShiftId::new();
    shifts::insert_created(main, shift, FN, "ONLINE", "cashier-1", 0)
        .await
        .expect("seed shift");
    node_state::upsert_initial(main, FN, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(DbShiftId(shift))
        .bind(FN)
        .execute(main)
        .await
        .unwrap();
    (shift, snapshot_id)
}

/// An issued (ACK) document of the shift with the given stored payload.
async fn issued(
    main: &SqlitePool,
    shift: ShiftId,
    snapshot_id: i64,
    lnd: i64,
    doc_type: DocType,
    payload_json: String,
) {
    let new = fd::NewDocument {
        document_id: DocumentId::new(),
        request_id: RequestId::new(),
        fiscal_number: FN.to_string(),
        shift_id: Some(shift),
        offline_session_id: None,
        lnd,
        doc_type,
        backend_profile_id: "b".into(),
        transport_profile_id: "t".into(),
        fs_mode: "ONLINE",
        business_ts: "2026-12-11T12:00:00Z".into(),
        total_sum_kop: Some(0),
        payload_json,
        payload_sha256_canonical: [0u8; 32],
        source_sha256: [0u8; 32],
        unsigned_xml_sha256: None,
        previous_hash: None,
        signed_by_cashier_id: None,
        signing_config_snapshot_id: Some(snapshot_id),
    };
    let id = new.document_id;
    fd::insert_prepared(main, &new).await.expect("insert");
    sqlx::query("UPDATE fiscal_documents SET state = ? WHERE document_id = ?")
        .bind(DocState::Ack.as_str())
        .bind(DbDocumentId(id))
        .execute(main)
        .await
        .expect("set state");
}

/// A shift whose excise group took 0.63 + 0.28 = 0.91 in sales and 0.72 in a return, and whose
/// plain group took 5.00 in sales. Returns the Z payload JSON.
async fn z_of_a_shift_with_excise() -> String {
    let (_dir, main, secure) = pools().await;
    let (shift, snapshot_id) = open_shift(&main).await;
    let mut lnd = 0;
    for (doc_type, lines) in [
        (DocType::Sell, vec![(EXCISE_TX, 63), (PLAIN_TX, 500)]),
        (DocType::Sell, vec![(EXCISE_TX, 28)]),
        // A return's stored payload has the shape of a sale's; it is seeded directly (the
        // cash-on-hand guard of the ingress is not this test's subject).
        (DocType::Return, vec![(EXCISE_TX, 72)]),
    ] {
        lnd += 1;
        let payload = convert_to_signer_payload(&sale(&lines), FN, &main, &secure)
            .await
            .expect("converts")
            .payload_json;
        issued(&main, shift, snapshot_id, lnd, doc_type, payload).await;
    }
    aggregate_z_payload(&main, FN)
        .await
        .expect("z")
        .payload_json
}

#[tokio::test]
async fn the_z_reports_vat_of_an_excise_group_is_taken_on_the_unrounded_excise() {
    let z: Value = serde_json::from_str(&z_of_a_shift_with_excise().await).unwrap();
    let excise = z["tax_summaries"]
        .as_array()
        .expect("tax_summaries")
        .iter()
        .find(|row| row["tx"] == EXCISE_TX)
        .unwrap_or_else(|| panic!("no excise group in {z}"))
        .clone();
    assert_eq!(excise["smi"], 91, "{excise}");
    assert_eq!(excise["txi"], 14, "{excise}"); // not 15
    assert_eq!(excise["smo"], 72, "{excise}");
    assert_eq!(excise["txo"], 11, "{excise}"); // not 12
}

#[tokio::test]
async fn the_z_report_carries_the_excise_turnover_of_an_excise_group() {
    let payload = z_of_a_shift_with_excise().await;
    let xml = text(z_report_xml_from_json_for_testing(header(), 9, &payload).expect("z xml"));

    let excise = row_of_group(&xml, "TXS", EXCISE_TX);
    assert!(excise.contains(" DTI=\"4\""), "{excise}"); // 0.91 × 5/105 = 0.0433
    assert!(excise.contains(" DTO=\"3\""), "{excise}"); // 0.72 × 5/105 = 0.0343
    assert!(excise.contains(" TXI=\"14\""), "{excise}");
    assert!(excise.contains(" TXO=\"11\""), "{excise}");

    // A group without excise reports none — the protocol lets a zero be left out.
    let plain = row_of_group(&xml, "TXS", PLAIN_TX);
    assert!(!plain.contains("DTI="), "{plain}");
    assert!(!plain.contains("DTO="), "{plain}");
    assert!(plain.contains(" TXI=\"83\""), "{plain}");
}

/// The Z's `<IO>` is one cash row named as WebCheck names it (`ГОТІВКА`), carrying service
/// cash-in as SMI and cash-out as SMO — not a row per kind named `SERVICE_IN` / `SERVICE_OUT`.
#[tokio::test]
async fn the_z_reports_service_cash_in_and_out_as_one_cash_row() {
    let (_dir, main, _secure) = pools().await;
    let (shift, snapshot_id) = open_shift(&main).await;
    let service = |amount: i64, name: &str| {
        format!(r#"{{"schema_version":"1.0","amount_kop":{amount},"name":"{name}"}}"#)
    };
    issued(
        &main,
        shift,
        snapshot_id,
        1,
        DocType::ServiceIn,
        service(5_000, "SERVICE_IN"),
    )
    .await;
    issued(
        &main,
        shift,
        snapshot_id,
        2,
        DocType::ServiceOut,
        service(2_000, "SERVICE_OUT"),
    )
    .await;
    issued(
        &main,
        shift,
        snapshot_id,
        3,
        DocType::ServiceOut,
        service(700, "SERVICE_OUT"),
    )
    .await;

    let payload = aggregate_z_payload(&main, FN)
        .await
        .expect("z")
        .payload_json;
    let xml = text(z_report_xml_from_json_for_testing(header(), 9, &payload).expect("z xml"));

    let io = rows(&xml, "IO");
    assert_eq!(io.len(), 1, "{xml}");
    assert_eq!(
        io[0], "<IO NM=\"ГОТІВКА\" SMI=\"5000\" SMO=\"2700\" T=\"0\"",
        "{xml}"
    );
}

#[tokio::test]
async fn a_shift_without_service_cash_has_no_io_row() {
    let payload = z_of_a_shift_with_excise().await;
    let xml = text(z_report_xml_from_json_for_testing(header(), 9, &payload).expect("z xml"));
    assert!(rows(&xml, "IO").is_empty(), "{xml}");
}

#[test]
fn an_excise_group_with_no_returns_reports_no_excise_out() {
    use prro::xml::{ZReportCheckCount, ZReportPayload, ZReportTaxSummary};
    let doc = CanonicalDoc::ZReport(ZReportPayload {
        header: header(),
        local_number: 9,
        tax_summaries: vec![ZReportTaxSummary {
            tx: EXCISE_TX,
            tx_short_form: false,
            txpr: "20.00".into(),
            txal: 2,
            txty: 0,
            dtpr: "5.00".into(),
            smi: 10_500,
            smo: 0,
            txi: 1_667,
            txo: 0,
            ts_prefix: "20261211".into(),
        }],
        payments: vec![],
        service_sums: vec![],
        check_count: ZReportCheckCount {
            sell_count: 1,
            return_count: 0,
        },
        epz: None,
    });
    let xml = text(build_canonical_xml(&doc).expect("xml"));
    let row = row_of_group(&xml, "TXS", EXCISE_TX);
    // Attributes stay in alphabetical order: DTI before DTPR.
    assert!(
        row.starts_with("<TXS DTI=\"500\" DTPR=\"5.00\" SMI=\"10500\""),
        "{row}"
    );
    assert!(!row.contains("DTO="), "{row}");
}
