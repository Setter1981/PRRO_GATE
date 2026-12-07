//! The bank terminal's requisites on an ordinary receipt.
//!
//! A card payment's `acquirer_slip` (what the terminal answered: acquirer, terminal, kind of
//! operation, masked card number, authorisation code, payment system, RRN, commission) rides
//! on its payment row to DPS as `<M … PA PB PC PD PE PF PSNM RRN>` — the attributes WebCheck
//! writes on every non-cash row (`StringXML.cs`, `DopTegE`). The correspondence is the one the
//! cash-advance path already uses (`convert.rs`, `CashAdvanceEpz`).
//!
//! Until this slice a slip on a SELL/RETURN was refused whole (`ACQUIRER_SLIP_DEFERRED`), and
//! that refusal was tied to the Z report (STOP-S2). What the Z report owes a card sale is its
//! payment-form sum (`<M>`), which was already aggregated; `<EPZ>` counts cash advances ONLY
//! (WebCheck `Reports.cs:281`: `… from CHECKHEAD where … DOCTYPE = '-8'`). Both halves are
//! pinned at the bottom of this file.

use prro::db::models::enums::{DocState, DocType, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DocumentId, DriverId, RequestId, ShiftId};
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::db::repositories::payment_methods::{insert as pm_insert, NewPaymentMethod};
use prro::db::repositories::shifts;
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::ingress::convert::{
    aggregate_z_payload, convert_to_signer_payload, ConvertError, ConvertedPayload,
};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::seam::UnimplementedWritePath;
use prro::services::write_path::stage_sign::check_payload_from_json_for_testing;
use prro::services::write_path::tax_summary::{
    DriverNumberMapping, ResolvedTaxGroupBps, TaxResolutionSnapshot,
};
use prro::xml::{build_canonical_xml, CanonicalDoc, DocumentHeader};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

/// Both pools, with the cash form (1) and two non-cash forms (2, 3) of the register.
async fn pools() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open secure");
    for (pay_index, name, iscash) in [
        (1, "Готівка", true),
        (2, "Картка", false),
        (3, "Кредит", false),
    ] {
        pm_insert(
            &secure,
            &NewPaymentMethod {
                fn_id: FN.to_string(),
                pay_index,
                name: name.to_string(),
                iscash,
            },
        )
        .await
        .expect("seed payment form");
    }
    (dir, main, secure)
}

/// What a terminal answered, as the ingress DTO carries it.
fn slip(payment_form_index: u8) -> Value {
    json!({
        "payment_form_index": payment_form_index,
        "merchant_id": "M1234567",
        "terminal_id": "S1K80ABC",
        "operation_type": "Оплата",
        "pan": "XXXXXXXXXXXX1234",
        "approval_code": "123456",
        "payment_system": "MasterCard",
        "transaction_code": "601234567890",
        "fee_kopecks": 150,
        "cashier_signature_placeholder": false,
        "cardholder_signature_placeholder": false,
    })
}

/// A 150.00 receipt of one good (tax group 1) with the given payments.
fn receipt(command_type: &str, key: &str, payments: Value) -> CanonicalCommand {
    let (direction, totals) = if command_type == "RETURN" {
        (
            "RETURN",
            json!({"sale_kopecks": 0, "return_kopecks": 15000}),
        )
    } else {
        ("SALE", json!({"sale_kopecks": 15000, "return_kopecks": 0}))
    };
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": key,
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": direction,
            "goods": [{"name": "Bread", "quantity_milli": 1000, "price_kopecks": 15000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 42}],
            "payments": payments,
            "totals": totals,
        }
    }))
    .expect("the command parses")
}

fn card(slip: Value) -> Value {
    json!([{"type": "CASHLESS_1", "amount_kopecks": 15000, "acquirer_slip": slip}])
}

async fn convert(
    cmd: &CanonicalCommand,
    main: &SqlitePool,
    secure: &SqlitePool,
) -> ConvertedPayload {
    convert_to_signer_payload(cmd, FN, main, secure)
        .await
        .expect("the receipt converts")
}

fn payments_of(converted: &ConvertedPayload) -> Value {
    let payload: Value = serde_json::from_str(&converted.payload_json).expect("payload is JSON");
    payload["payments"].clone()
}

/// The unsigned wire XML the signer builds from a converted receipt.
fn wire_xml(converted: &ConvertedPayload) -> String {
    let header = DocumentHeader::with_defaults(
        FN.to_string(),
        "12345678".to_string(),
        0,
        "2026-05-28T12:00:00".to_string(),
        String::new(),
    );
    // The register's tax table: the driver's group 1 is 20% VAT.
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
    let check = check_payload_from_json_for_testing(
        header,
        7,
        &converted.payload_json,
        15000,
        Some(&taxes),
    )
    .expect("the signer accepts the converted receipt");
    // The wire is Windows-1251: ASCII as it is, А..я at 0xC0..0xFF.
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

/// The `<M …>` rows of a wire XML, one string each.
fn payment_rows(xml: &str) -> Vec<&str> {
    xml.match_indices("<M ")
        .map(|(start, _)| {
            let end = xml[start..].find('>').expect("the row closes");
            &xml[start..start + end]
        })
        .collect()
}

// ── the requisites reach the payment row ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_card_payment_carries_the_terminals_requisites() {
    let (_dir, main, secure) = pools().await;

    let converted = convert(&receipt("SELL", "k1", card(slip(2))), &main, &secure).await;

    assert_eq!(
        payments_of(&converted),
        json!([{
            "name": "Картка", "sum_kop": 15000, "type_code": "1",
            "pa": "M1234567", "pb": "S1K80ABC", "pc": "Оплата", "pd": "XXXXXXXXXXXX1234",
            "pe": "123456", "pf": 150, "psnm": "MasterCard", "rrn": "601234567890",
        }])
    );
}

#[tokio::test]
async fn the_wire_row_of_the_card_payment_has_the_attributes_and_the_cash_row_does_not() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        "k2",
        json!([
            {"type": "CASH", "amount_kopecks": 5000},
            {"type": "CASHLESS_1", "amount_kopecks": 10000, "acquirer_slip": slip(2)},
        ]),
    );

    let xml = wire_xml(&convert(&cmd, &main, &secure).await);

    let rows = payment_rows(&xml);
    assert_eq!(rows.len(), 2, "{xml}");
    let (cash, card) = (rows[0], rows[1]);
    for attribute in [
        "PA=\"M1234567\"",
        "PB=\"S1K80ABC\"",
        "PC=\"Оплата\"",
        "PD=\"XXXXXXXXXXXX1234\"",
        "PE=\"123456\"",
        "PF=\"150\"",
        "PSNM=\"MasterCard\"",
        "RRN=\"601234567890\"",
    ] {
        assert!(card.contains(attribute), "{attribute} missing from {card}");
    }
    assert!(
        card.contains("SM=\"10000\"") && card.contains("T=\"1\""),
        "{card}"
    );
    for name in [
        " PA=", " PB=", " PC=", " PD=", " PE=", " PF=", " PSNM=", " RRN=",
    ] {
        assert!(
            !cash.contains(name),
            "the cash row must not carry{name}: {cash}"
        );
    }
}

#[tokio::test]
async fn a_return_carries_them_too() {
    let (_dir, main, secure) = pools().await;

    let converted = convert(&receipt("RETURN", "k3", card(slip(2))), &main, &secure).await;

    assert_eq!(payments_of(&converted)[0]["rrn"], "601234567890");
    assert_eq!(payments_of(&converted)[0]["pa"], "M1234567");
}

#[tokio::test]
async fn each_non_cash_form_carries_its_own_slip() {
    let (_dir, main, secure) = pools().await;
    let mut second = slip(3);
    second["transaction_code"] = json!("602222222222");
    let cmd = receipt(
        "SELL",
        "k4",
        json!([
            {"type": "CASHLESS_1", "amount_kopecks": 10000, "acquirer_slip": slip(2)},
            {"type": "CASHLESS_2", "amount_kopecks": 5000, "acquirer_slip": second},
        ]),
    );

    let payments = payments_of(&convert(&cmd, &main, &secure).await);

    // Both are non-cash forms: the same wire type, told apart by name.
    assert_eq!(payments[0]["name"], "Картка");
    assert_eq!(payments[0]["type_code"], "1");
    assert_eq!(payments[0]["rrn"], "601234567890");
    assert_eq!(payments[1]["name"], "Кредит");
    assert_eq!(payments[1]["type_code"], "1");
    assert_eq!(payments[1]["rrn"], "602222222222");
}

// ── what is left out ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn blank_requisites_and_a_zero_commission_are_left_out() {
    let (_dir, main, secure) = pools().await;
    let mut partial = slip(2);
    for blank in [
        "merchant_id",
        "terminal_id",
        "operation_type",
        "pan",
        "approval_code",
        "payment_system",
    ] {
        partial[blank] = json!("");
    }
    partial["fee_kopecks"] = json!(0);

    let converted = convert(&receipt("SELL", "k5", card(partial)), &main, &secure).await;

    assert_eq!(
        payments_of(&converted),
        json!([{"name": "Картка", "sum_kop": 15000, "type_code": "1", "rrn": "601234567890"}])
    );
}

#[tokio::test]
async fn each_requisite_is_left_out_on_its_own_and_a_commission_of_one_kopeck_is_kept() {
    let (_dir, main, secure) = pools().await;
    for (field, attribute) in [
        ("merchant_id", "pa"),
        ("terminal_id", "pb"),
        ("operation_type", "pc"),
        ("pan", "pd"),
        ("approval_code", "pe"),
        ("payment_system", "psnm"),
        ("transaction_code", "rrn"),
    ] {
        let mut one_blank = slip(2);
        one_blank[field] = json!("");
        one_blank["fee_kopecks"] = json!(1);
        let key = format!("k6-{field}");

        let payment =
            payments_of(&convert(&receipt("SELL", &key, card(one_blank)), &main, &secure).await)[0]
                .clone();

        let object = payment.as_object().expect("a payment is an object");
        assert!(
            !object.contains_key(attribute),
            "{attribute} must be absent: {payment}"
        );
        assert_eq!(object.len(), 3 + 7, "everything else stays: {payment}");
        assert_eq!(payment["pf"], 1);
    }
}

#[tokio::test]
async fn a_payment_without_a_slip_converts_to_the_same_bytes_as_before() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        "k7",
        json!([{"type": "CASHLESS_1", "amount_kopecks": 15000}]),
    );

    let converted = convert(&cmd, &main, &secure).await;

    // The stored payload and its hash are what idempotent replay compares: a receipt with no
    // slip must not gain a single byte.
    assert!(
        converted
            .payload_json
            .contains(r#""payments":[{"name":"Картка","sum_kop":15000,"type_code":"1"}]"#),
        "{}",
        converted.payload_json
    );
}

#[tokio::test]
async fn receipts_that_differ_only_in_the_slip_have_different_hashes() {
    let (_dir, main, secure) = pools().await;
    let mut other = slip(2);
    other["transaction_code"] = json!("609999999999");

    let first = convert(&receipt("SELL", "k8", card(slip(2))), &main, &secure).await;
    let second = convert(&receipt("SELL", "k8", card(other)), &main, &secure).await;
    let none = convert(
        &receipt(
            "SELL",
            "k8",
            json!([{"type": "CASHLESS_1", "amount_kopecks": 15000}]),
        ),
        &main,
        &secure,
    )
    .await;

    assert_ne!(
        first.payload_sha256_canonical,
        second.payload_sha256_canonical
    );
    assert_ne!(
        first.payload_sha256_canonical,
        none.payload_sha256_canonical
    );
}

// ── a slip that does not belong where it is ──────────────────────────────────────────────────

#[tokio::test]
async fn a_slip_on_a_cash_payment_is_refused() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        "k9",
        json!([{"type": "CASH", "amount_kopecks": 15000, "acquirer_slip": slip(1)}]),
    );

    let err = convert_to_signer_payload(&cmd, FN, &main, &secure)
        .await
        .expect_err("cash has no terminal");

    assert!(
        matches!(
            err,
            ConvertError::AcquirerSlipOnCashPayment { pay_index: 1, .. }
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_slip_that_names_another_payment_form_is_refused() {
    let (_dir, main, secure) = pools().await;
    // CASHLESS_1 is form 2; CASHLESS_2 is form 3.
    for (kind, pay_index, named) in [
        ("CASHLESS_1", 2_i64, 3_u8),
        ("CASHLESS_1", 2, 1),
        ("CASHLESS_2", 3, 2),
    ] {
        let cmd = receipt(
            "SELL",
            "k10",
            json!([{"type": kind, "amount_kopecks": 15000, "acquirer_slip": slip(named)}]),
        );

        let err = convert_to_signer_payload(&cmd, FN, &main, &secure)
            .await
            .expect_err("the slip names another form");

        match err {
            ConvertError::AcquirerSlipFormMismatch {
                pay_index: got_index,
                slip_payment_form_index,
                ..
            } => {
                assert_eq!(got_index, pay_index);
                assert_eq!(slip_payment_form_index, named);
            }
            other => panic!("got {other:?}"),
        }
    }
}

// ── at the ingress boundary ──────────────────────────────────────────────────────────────────

async fn post(cmd: &CanonicalCommand, main: &SqlitePool, secure: &SqlitePool) -> (u16, String) {
    let reply = handle_command(
        cmd,
        FN,
        DriverId::new("drv-1").unwrap(),
        Protocol::Rest,
        main,
        secure,
        &UnimplementedWritePath,
    )
    .await;
    let code = match reply.body {
        IngressBody::Error(e) => e.error_code,
        other => panic!("expected an error body from the stub write path, got {other:?}"),
    };
    (reply.http_status, code)
}

#[tokio::test]
async fn ingress_lets_a_card_receipt_with_a_slip_through_and_refuses_a_misplaced_slip_as_422() {
    let (_dir, main, secure) = pools().await;

    // Reaches the write path (the stub answers 501) instead of being refused at conversion.
    assert_eq!(
        post(&receipt("SELL", "i1", card(slip(2))), &main, &secure).await,
        (501, "NOT_IMPLEMENTED".to_owned())
    );
    assert_eq!(
        post(
            &receipt(
                "SELL",
                "i2",
                json!([{"type": "CASH", "amount_kopecks": 15000, "acquirer_slip": slip(1)}])
            ),
            &main,
            &secure
        )
        .await,
        (422, "ACQUIRER_SLIP_ON_CASH".to_owned())
    );
    assert_eq!(
        post(&receipt("SELL", "i3", card(slip(3))), &main, &secure).await,
        (422, "ACQUIRER_SLIP_FORM_MISMATCH".to_owned())
    );
    // A refused receipt leaves nothing behind.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
        .fetch_one(&main)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

// ── the Z report's half (STOP-S2) ────────────────────────────────────────────────────────────

async fn open_shift(main: &SqlitePool) -> ShiftId {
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
    let shift = ShiftId::new();
    use prro::db::tx::with_immediate;
    with_immediate(main, move |tx| {
        Box::pin(async move {
            shifts::insert_created_tx(tx, shift, FN, "ONLINE", "cashier-1", 0)
                .await
                .map_err(Into::into)
        })
    })
    .await
    .expect("insert shift");
    for (from, to) in [
        (ShiftState::Created, ShiftState::Opening),
        (ShiftState::Opening, ShiftState::Opened),
    ] {
        with_immediate(main, move |tx| {
            Box::pin(async move {
                shifts::transition(tx, shift, from, to)
                    .await
                    .map(|_| ())
                    .map_err(Into::into)
            })
        })
        .await
        .expect("shift transition");
    }
    node_state::upsert_initial(main, FN, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(DbShiftId(shift))
        .bind(FN)
        .execute(main)
        .await
        .unwrap();
    shift
}

/// An issued (ACK) document of the shift with the given stored payload.
async fn issued(
    main: &SqlitePool,
    shift: ShiftId,
    lnd: i64,
    doc_type: DocType,
    sum_kop: i64,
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
        business_ts: "2026-07-11T10:00:00Z".into(),
        total_sum_kop: Some(sum_kop),
        payload_json,
        payload_sha256_canonical: [0u8; 32],
        source_sha256: [0u8; 32],
        unsigned_xml_sha256: None,
        previous_hash: None,
        signed_by_cashier_id: None,
        signing_config_snapshot_id: None,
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

#[tokio::test]
async fn the_z_report_counts_a_card_sale_with_a_slip_under_its_payment_form_and_not_under_epz() {
    let (_dir, main, secure) = pools().await;
    let shift = open_shift(&main).await;
    let cmd = receipt(
        "SELL",
        "z1",
        json!([
            {"type": "CASH", "amount_kopecks": 5000},
            {"type": "CASHLESS_1", "amount_kopecks": 10000, "acquirer_slip": slip(2)},
        ]),
    );
    let stored = convert(&cmd, &main, &secure).await.payload_json;
    issued(&main, shift, 1, DocType::Sell, 15000, stored).await;

    let z: Value = serde_json::from_str(
        &aggregate_z_payload(&main, FN)
            .await
            .expect("z")
            .payload_json,
    )
    .unwrap();

    // The card turnover is in the Z report — under its payment form.
    let card_row = z["payments"]
        .as_array()
        .expect("payments")
        .iter()
        .find(|row| row["type_code"] == "1")
        .unwrap_or_else(|| panic!("no card row in {z}"));
    assert_eq!(card_row["sum_in_kop"], 10000, "{z}");
    assert_eq!(card_row["sum_out_kop"], 0);
    // `<EPZ>` is the count and sum of cash advances; a card SALE is not one.
    assert!(z.get("epz").is_none_or(Value::is_null), "{z}");
}

#[tokio::test]
async fn the_z_reports_epz_section_still_counts_cash_advances_only() {
    let (_dir, main, secure) = pools().await;
    let shift = open_shift(&main).await;
    let stored = convert(&receipt("SELL", "z2", card(slip(2))), &main, &secure)
        .await
        .payload_json;
    issued(&main, shift, 1, DocType::Sell, 15000, stored).await;
    issued(
        &main,
        shift,
        2,
        DocType::CashAdvanceEpz,
        2000,
        r#"{"sum_kop":2000}"#.to_string(),
    )
    .await;

    let z: Value = serde_json::from_str(
        &aggregate_z_payload(&main, FN)
            .await
            .expect("z")
            .payload_json,
    )
    .unwrap();

    assert_eq!(z["epz"]["epc"], 1, "{z}");
    assert_eq!(z["epz"]["epsm"], 2000, "{z}");
}
