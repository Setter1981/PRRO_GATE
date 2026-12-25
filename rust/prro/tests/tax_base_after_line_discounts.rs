//! bd PRRO_GATE-5xd — tax is charged on what the buyer pays for a line: its sum AFTER its own
//! discounts and surcharges.
//!
//! The base used to be `price × quantity`, so a discounted line reported the VAT of its
//! discount as well (120.00 less 20.00 at 20%: 20.00 instead of 16.67) — on the receipt and,
//! through the turnover, in the Z report. Both references take the post-discount sum: WebCheck
//! (`StringXML.cs:1801`, tax from `good/@sum`) and the tax service's own client
//! (`RateCalculator.cs:142`, `FinalSum`, with `DiscountSum` kept apart).
//!
//! The wire shape of the line does not change: `<P SM>` stays `price × quantity`, the discount
//! stays its own `<D>` row.

use std::collections::HashMap;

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
use prro::services::write_path::stage_sign::check_payload_from_json_for_testing;
use prro::services::write_path::tax_summary::{
    derive_check_tax_summaries, taxable_sum, DriverNumberMapping, ResolvedTaxGroup,
    ResolvedTaxGroupBps, TaxResolutionSnapshot,
};
use prro::xml::{
    build_canonical_xml, AdjustmentMode, CanonicalDoc, CheckItem, DocumentHeader, LineAdjustment,
    LineAdjustmentKind,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

fn adjustment(kind: LineAdjustmentKind, sum: i64) -> LineAdjustment {
    LineAdjustment {
        kind,
        sum,
        mode: AdjustmentMode::Value,
        percent: None,
        name: None,
        privilege: None,
        tax_code: None,
    }
}

/// A line of `sum` kopecks in tax group `tx` with the given adjustments.
fn line(tx: i64, sum: i64, adjustments: Vec<LineAdjustment>) -> CheckItem {
    CheckItem {
        code: "1".into(),
        name: "Товар".into(),
        price: sum,
        quantity: 1000,
        sum,
        barcode: None,
        uktzed: None,
        tax_group_1: Some(tx),
        tax_group_2: None,
        excise_stamps: vec![],
        adjustments,
    }
}

/// Group 1 — 20% VAT, group 2 — 7% VAT.
fn rates() -> HashMap<i64, ResolvedTaxGroup> {
    [(1_i64, 20.0), (2, 7.0)]
        .into_iter()
        .map(|(tx, txpr)| {
            (
                tx,
                ResolvedTaxGroup {
                    tx,
                    txpr,
                    dtpr: 0.0,
                    txal: 0,
                    txty: 0,
                },
            )
        })
        .collect()
}

// ── the base of one line ─────────────────────────────────────────────────────────────────────

#[test]
fn a_line_is_taxed_on_its_sum_less_its_discounts_plus_its_surcharges() {
    use LineAdjustmentKind::{Discount, Surcharge};
    assert_eq!(taxable_sum(&line(1, 12_000, vec![])), Some(12_000));
    assert_eq!(
        taxable_sum(&line(1, 12_000, vec![adjustment(Discount, 2_000)])),
        Some(10_000)
    );
    assert_eq!(
        taxable_sum(&line(1, 12_000, vec![adjustment(Surcharge, 2_000)])),
        Some(14_000)
    );
    assert_eq!(
        taxable_sum(&line(
            1,
            12_000,
            vec![
                adjustment(Discount, 2_000),
                adjustment(Surcharge, 500),
                adjustment(Discount, 300)
            ]
        )),
        Some(10_200)
    );
    // Arithmetic that cannot be represented is reported, not wrapped.
    assert_eq!(
        taxable_sum(&line(1, i64::MAX, vec![adjustment(Surcharge, 1)])),
        None
    );
    assert_eq!(
        taxable_sum(&line(1, i64::MIN, vec![adjustment(Discount, 1)])),
        None
    );
}

// ── the receipt's tax rows ───────────────────────────────────────────────────────────────────

#[test]
fn the_vat_of_a_discounted_line_is_the_vat_of_what_was_paid() {
    // 120.00 less 20.00 at 20%: 100.00 × 20/120 = 16.67 — not the 20.00 of the list price.
    let items = [line(
        1,
        12_000,
        vec![adjustment(LineAdjustmentKind::Discount, 2_000)],
    )];

    let summaries = derive_check_tax_summaries(&items, &rates()).expect("tax rows");

    assert_eq!(summaries.len(), 1);
    assert_eq!((summaries[0].tx, summaries[0].txsm), (1, 1_667));
}

#[test]
fn a_surcharge_is_taxed_and_other_lines_and_groups_are_untouched() {
    let items = [
        // group 1: 100.00 + 20.00 surcharge, and a plain 60.00 line → 180.00 × 20/120 = 30.00
        line(
            1,
            10_000,
            vec![adjustment(LineAdjustmentKind::Surcharge, 2_000)],
        ),
        line(1, 6_000, vec![]),
        // group 2: 10.70 less 1.07 → 9.63 × 7/107 = 0.63
        line(
            2,
            1_070,
            vec![adjustment(LineAdjustmentKind::Discount, 107)],
        ),
    ];

    let summaries = derive_check_tax_summaries(&items, &rates()).expect("tax rows");

    let by_group: HashMap<i64, i64> = summaries.iter().map(|s| (s.tx, s.txsm)).collect();
    assert_eq!(by_group, HashMap::from([(1, 3_000), (2, 63)]));
}

// ── from the ingress command to the wire ─────────────────────────────────────────────────────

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

/// A receipt of one 120.00 line in tax group 1 with a line discount / markup, paid in cash.
fn receipt(command_type: &str, direction: &str, amount: u64, paid: u64) -> CanonicalCommand {
    let totals = if command_type == "RETURN" {
        json!({"sale_kopecks": 0, "return_kopecks": paid})
    } else {
        json!({"sale_kopecks": paid, "return_kopecks": 0})
    };
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": "k",
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": if command_type == "RETURN" { "RETURN" } else { "SALE" },
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 12000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 42,
                       "discount": {"direction": direction, "name": "Знижка", "amount_kopecks": amount}}],
            "payments": [{"type": "CASH", "amount_kopecks": paid}],
            "totals": totals,
        }
    }))
    .expect("the command parses")
}

fn wire_xml(payload_json: &str, total: i64) -> String {
    let header = DocumentHeader::with_defaults(
        FN.to_string(),
        "12345678".to_string(),
        0,
        "2026-05-28T12:00:00".to_string(),
        String::new(),
    );
    let taxes = TaxResolutionSnapshot::with_driver_mapping(
        vec![ResolvedTaxGroupBps {
            tx: 1,
            txpr_bps: 2000,
            dtpr_bps: 0,
            txal: 0,
            txty: 0,
        }],
        vec![DriverNumberMapping {
            driver_number: 1,
            canonical_tx_num: 1,
        }],
    );
    let check = check_payload_from_json_for_testing(header, 7, payload_json, total, Some(&taxes))
        .expect("the signer accepts the converted receipt");
    build_canonical_xml(&CanonicalDoc::Sell(check))
        .expect("xml")
        .into_iter()
        .map(|byte| match byte {
            0x00..=0x7F => char::from(byte),
            0xC0..=0xFF => char::from_u32(0x0410 + u32::from(byte - 0xC0)).expect("А..я"),
            _ => '?',
        })
        .collect()
}

/// The first `<tag …>` of a wire XML.
fn row<'a>(xml: &'a str, tag: &str) -> &'a str {
    let start = xml
        .find(&format!("<{tag} "))
        .unwrap_or_else(|| panic!("no <{tag}> in {xml}"));
    let end = xml[start..].find('>').expect("the row closes");
    &xml[start..start + end]
}

#[tokio::test]
async fn a_discounted_sale_reaches_the_wire_with_the_line_unchanged_and_the_tax_on_the_net() {
    let (_dir, main, secure) = pools().await;
    let converted = convert_to_signer_payload(
        &receipt("SELL", "DISCOUNT", 2000, 10000),
        FN,
        &main,
        &secure,
    )
    .await
    .expect("converts");

    let xml = wire_xml(&converted.payload_json, 10_000);

    // The line and its discount keep their shape …
    assert!(row(&xml, "P").contains("SM=\"12000\""), "{xml}");
    assert!(row(&xml, "D").contains("SM=\"2000\""), "{xml}");
    // … and the tax row carries the VAT of the 100.00 paid.
    let tax = row(&xml, "TX");
    assert!(tax.contains("TXSM=\"1667\""), "{tax}");
    assert!(tax.contains("TXPR=\"20.00\""), "{tax}");
}

#[tokio::test]
async fn a_marked_up_sale_is_taxed_on_the_higher_sum() {
    let (_dir, main, secure) = pools().await;
    let converted =
        convert_to_signer_payload(&receipt("SELL", "MARKUP", 2400, 14400), FN, &main, &secure)
            .await
            .expect("converts");

    let xml = wire_xml(&converted.payload_json, 14_400);

    assert!(row(&xml, "P").contains("SM=\"12000\""), "{xml}");
    assert!(row(&xml, "S").contains("SM=\"2400\""), "{xml}");
    assert!(row(&xml, "TX").contains("TXSM=\"2400\""), "{xml}"); // 144.00 × 20/120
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
    let snapshot = TaxResolutionSnapshot::new(vec![ResolvedTaxGroupBps {
        tx: 1,
        txpr_bps: 2000,
        dtpr_bps: 0,
        txal: 0,
        txty: 0,
    }]);
    let snapshot_id = signing_config_snapshots::insert_or_get_id(main, FN, "driver-1", &snapshot)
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

/// An issued (ACK) receipt of the shift with the given stored payload.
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
        business_ts: "2026-06-05T12:00:00Z".into(),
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

async fn z_tax_row(main: &SqlitePool) -> Value {
    let z: Value =
        serde_json::from_str(&aggregate_z_payload(main, FN).await.expect("z").payload_json)
            .unwrap();
    z["tax_summaries"]
        .as_array()
        .expect("tax_summaries")
        .iter()
        .find(|row| row["tx"] == 1)
        .unwrap_or_else(|| panic!("no group 1 in {z}"))
        .clone()
}

#[tokio::test]
async fn the_z_reports_turnover_and_tax_of_a_group_are_those_of_the_money_charged() {
    let (_dir, main, secure) = pools().await;
    let (shift, snapshot_id) = open_shift(&main).await;
    // Stored exactly as the ingress stores them: a discounted sale, a marked-up sale, and a
    // discounted return.
    let sale = convert_to_signer_payload(
        &receipt("SELL", "DISCOUNT", 2000, 10000),
        FN,
        &main,
        &secure,
    )
    .await
    .expect("sale")
    .payload_json;
    let marked_up =
        convert_to_signer_payload(&receipt("SELL", "MARKUP", 2400, 14400), FN, &main, &secure)
            .await
            .expect("marked-up sale")
            .payload_json;
    issued(&main, shift, snapshot_id, 1, DocType::Sell, sale).await;
    issued(&main, shift, snapshot_id, 2, DocType::Sell, marked_up).await;
    // A return's stored payload has the same shape; cash-on-hand is not this test's subject, so
    // it is seeded directly rather than through the ingress guard.
    issued(
        &main,
        shift,
        snapshot_id,
        3,
        DocType::Return,
        r#"{"items":[{"code":"42","name":"Товар","price_kop":12000,"quantity_thousandths":1000,"sum_kop":12000,"tax_group_1":1,"adjustments":[{"kind":"discount","sum":3000,"mode":"value"}]}],"payments":[]}"#.to_string(),
    )
    .await;

    let row = z_tax_row(&main).await;

    // Sales: 100.00 + 144.00 = 244.00, VAT 244.00 × 20/120 = 40.67.
    assert_eq!(row["smi"], 24_400, "{row}");
    assert_eq!(row["txi"], 4_067, "{row}");
    // Returns: 120.00 − 30.00 = 90.00, VAT 15.00.
    assert_eq!(row["smo"], 9_000, "{row}");
    assert_eq!(row["txo"], 1_500, "{row}");
}

#[tokio::test]
async fn a_stored_receipt_without_adjustments_counts_as_before() {
    let (_dir, main, _secure) = pools().await;
    let (shift, snapshot_id) = open_shift(&main).await;
    issued(
        &main,
        shift,
        snapshot_id,
        1,
        DocType::Sell,
        r#"{"items":[{"code":"1","name":"A","price_kop":12000,"quantity_thousandths":1000,"sum_kop":12000,"tax_group_1":1}],"payments":[]}"#.to_string(),
    )
    .await;

    let row = z_tax_row(&main).await;

    assert_eq!(
        (row["smi"].as_i64(), row["txi"].as_i64()),
        (Some(12_000), Some(2_000))
    );
}

#[tokio::test]
async fn an_adjustment_of_a_kind_this_build_does_not_know_stops_the_z_report() {
    // Its sign cannot be guessed: fail closed rather than report a turnover that may be wrong.
    let (_dir, main, _secure) = pools().await;
    let (shift, snapshot_id) = open_shift(&main).await;
    issued(
        &main,
        shift,
        snapshot_id,
        1,
        DocType::Sell,
        r#"{"items":[{"code":"1","name":"A","price_kop":12000,"quantity_thousandths":1000,"sum_kop":12000,"tax_group_1":1,"adjustments":[{"kind":"rebate","sum":100,"mode":"value"}]}],"payments":[]}"#.to_string(),
    )
    .await;

    assert!(aggregate_z_payload(&main, FN).await.is_err());
}

// ── the underpayment guard (L5 G4) ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_sale_is_underpaid_only_against_what_is_owed_after_the_discount() {
    use prro::runtime::ingress::convert::ConvertError;
    let (_dir, main, secure) = pools().await;

    // 120.00 less 20.00, paid 100.00: paid in full. (Until this fix: refused, 100.00 < 120.00.)
    convert_to_signer_payload(
        &receipt("SELL", "DISCOUNT", 2000, 10000),
        FN,
        &main,
        &secure,
    )
    .await
    .expect("a discounted sale paid at its price is not underpaid");

    // One kopeck short of the discounted price (declared at that price — a declared total
    // must be what is owed): refused, and the refusal names the price owed.
    let mut short = receipt("SELL", "DISCOUNT", 2000, 9999);
    short.payload.totals.sale_kopecks = 10_000;
    let err = convert_to_signer_payload(&short, FN, &main, &secure)
        .await
        .expect_err("underpaid");
    assert!(
        matches!(
            err,
            ConvertError::UnderpaymentRefused {
                goods_kop: 10_000,
                paid_kop: 9_999,
                ..
            }
        ),
        "got {err:?}"
    );

    // 120.00 plus 24.00, paid 120.00: the surcharge is owed too.
    let mut short = receipt("SELL", "MARKUP", 2400, 12000);
    short.payload.totals.sale_kopecks = 14_400;
    let err = convert_to_signer_payload(&short, FN, &main, &secure)
        .await
        .expect_err("the markup is not paid");
    assert!(
        matches!(
            err,
            ConvertError::UnderpaymentRefused {
                goods_kop: 14_400,
                paid_kop: 12_000,
                ..
            }
        ),
        "got {err:?}"
    );
}
