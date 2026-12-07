//! A register's payment forms are an open list, and the wire type is the form's CLASS.
//!
//! Operator ruling 2026-12-07: payment forms as in the reference register software — the first
//! four are always there, more are added as needed (his own register has a fifth, «ГЛОВО»).
//!
//! Two things follow:
//!
//! * **Naming a form.** The four named payment types (`CASH`, `CASHLESS_1..3`) keep meaning
//!   forms 1..4. Any form — a fifth one included — can be named by its number:
//!   `{"type": "FORM", "form_index": 5, …}`.
//! * **`<M T=…>` is the form's class, not its number**: `0` for a cash form, `1` for a non-cash
//!   one. Until this slice the gateway sent `number − 1`, so «Кредит» and «Сертифікат» went out
//!   as types 2 and 3; the reference software sends every non-cash form as 1.
//!
//! "Cash" everywhere downstream (the cash cap, the drawer) is `type_code == "0"`, so a cash-class
//! form beyond the first is cash there too.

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

/// Both pools, with the register's forms: the four every register has, «ГЛОВО» (5, non-cash),
/// a second cash form (6) and a switched-off one (7).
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
        (4, "Сертифікат", false),
        (5, "ГЛОВО", false),
        (6, "Готівка (друга каса)", true),
        (7, "Вимкнена", false),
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
    sqlx::query("UPDATE payment_methods SET is_active = 0 WHERE pay_index = 7")
        .execute(&secure)
        .await
        .expect("switch form 7 off");
    (dir, main, secure)
}

/// One payment of the whole receipt (150.00).
fn pay(payment: Value) -> Value {
    let mut payment = payment;
    payment["amount_kopecks"] = json!(15000);
    json!([payment])
}

async fn refused(cmd: &CanonicalCommand, main: &SqlitePool, secure: &SqlitePool) -> ConvertError {
    convert_to_signer_payload(cmd, FN, main, secure)
        .await
        .expect_err("the receipt is refused")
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

// ── the wire type is the form's class ─────────────────────────────────────

#[tokio::test]
async fn the_four_named_types_go_out_as_cash_0_and_non_cash_1() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "SELL",
        "c1",
        json!([
            {"type": "CASH", "amount_kopecks": 3000},
            {"type": "CASHLESS_1", "amount_kopecks": 4000},
            {"type": "CASHLESS_2", "amount_kopecks": 5000},
            {"type": "CASHLESS_3", "amount_kopecks": 3000},
        ]),
    );

    assert_eq!(
        payments_of(&convert(&cmd, &main, &secure).await),
        json!([
            {"name": "Готівка", "sum_kop": 3000, "type_code": "0"},
            {"name": "Картка", "sum_kop": 4000, "type_code": "1"},
            {"name": "Кредит", "sum_kop": 5000, "type_code": "1"},
            {"name": "Сертифікат", "sum_kop": 3000, "type_code": "1"},
        ])
    );
}

#[tokio::test]
async fn a_fifth_form_is_named_by_its_number_and_goes_out_as_non_cash() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt("SELL", "c2", pay(json!({"type": "FORM", "form_index": 5})));

    let converted = convert(&cmd, &main, &secure).await;

    assert_eq!(
        payments_of(&converted),
        json!([{"name": "ГЛОВО", "sum_kop": 15000, "type_code": "1"}])
    );
    let xml = wire_xml(&converted);
    let rows = payment_rows(&xml);
    assert_eq!(rows.len(), 1, "{xml}");
    assert!(rows[0].contains(r#"T="1""#), "{}", rows[0]);
    assert!(rows[0].contains("ГЛОВО"), "{}", rows[0]);
}

#[tokio::test]
async fn a_cash_form_beyond_the_first_goes_out_as_cash() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt("SELL", "c3", pay(json!({"type": "FORM", "form_index": 6})));

    let converted = convert(&cmd, &main, &secure).await;

    assert_eq!(
        payments_of(&converted),
        json!([{"name": "Готівка (друга каса)", "sum_kop": 15000, "type_code": "0"}])
    );
    assert!(payment_rows(&wire_xml(&converted))[0].contains(r#"T="0""#));
}

#[tokio::test]
async fn a_return_names_a_fifth_form_the_same_way() {
    let (_dir, main, secure) = pools().await;
    let cmd = receipt(
        "RETURN",
        "c4",
        pay(json!({"type": "FORM", "form_index": 5})),
    );

    assert_eq!(
        payments_of(&convert(&cmd, &main, &secure).await),
        json!([{"name": "ГЛОВО", "sum_kop": 15000, "type_code": "1"}])
    );
}

// ── naming a form ──────────────────────────────────────────────────────────

#[tokio::test]
async fn each_of_the_first_four_named_by_number_is_the_same_receipt_as_by_type() {
    let (_dir, main, secure) = pools().await;
    for (index, kind) in [
        (1, "CASH"),
        (2, "CASHLESS_1"),
        (3, "CASHLESS_2"),
        (4, "CASHLESS_3"),
    ] {
        let by_type = convert(
            &receipt("SELL", "n", pay(json!({"type": kind}))),
            &main,
            &secure,
        )
        .await;
        let by_number = convert(
            &receipt(
                "SELL",
                "n",
                pay(json!({"type": "FORM", "form_index": index})),
            ),
            &main,
            &secure,
        )
        .await;
        let with_both = convert(
            &receipt("SELL", "n", pay(json!({"type": kind, "form_index": index}))),
            &main,
            &secure,
        )
        .await;

        assert_eq!(by_number.payload_json, by_type.payload_json, "form {index}");
        assert_eq!(
            by_number.payload_sha256_canonical, by_type.payload_sha256_canonical,
            "form {index}"
        );
        assert_eq!(with_both.payload_json, by_type.payload_json, "form {index}");
    }
}

#[tokio::test]
async fn a_named_type_with_another_forms_number_is_refused() {
    let (_dir, main, secure) = pools().await;
    for (kind, index) in [
        ("CASH", 2),
        ("CASHLESS_1", 1),
        ("CASHLESS_1", 5),
        ("CASHLESS_3", 3),
    ] {
        let cmd = receipt(
            "SELL",
            "n2",
            pay(json!({"type": kind, "form_index": index})),
        );
        match refused(&cmd, &main, &secure).await {
            ConvertError::PaymentFormIndexInvalid { reason } => {
                assert_eq!(
                    reason, "form_index contradicts the payment type",
                    "{kind} {index}"
                )
            }
            other => panic!("{kind} {index}: got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_form_payment_needs_a_number_and_forms_are_numbered_from_one() {
    let (_dir, main, secure) = pools().await;

    match refused(
        &receipt("SELL", "n3", pay(json!({"type": "FORM"}))),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::PaymentFormIndexInvalid { reason } => {
            assert_eq!(reason, "a FORM payment needs form_index")
        }
        other => panic!("got {other:?}"),
    }
    match refused(
        &receipt("SELL", "n4", pay(json!({"type": "FORM", "form_index": 0}))),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::PaymentFormIndexInvalid { reason } => {
            assert_eq!(reason, "payment forms are numbered from 1")
        }
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn a_form_the_register_does_not_have_or_has_switched_off_is_refused() {
    let (_dir, main, secure) = pools().await;

    match refused(
        &receipt("SELL", "n5", pay(json!({"type": "FORM", "form_index": 8}))),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::MissingPaymentMethod { pay_index, .. } => assert_eq!(pay_index, 8),
        other => panic!("got {other:?}"),
    }
    match refused(
        &receipt("SELL", "n6", pay(json!({"type": "FORM", "form_index": 7}))),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::InactivePaymentMethod { pay_index, .. } => assert_eq!(pay_index, 7),
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn a_named_type_still_refuses_a_slot_of_the_wrong_class() {
    // The four named types keep their meaning: CASHLESS_1 is a NON-cash form. A register whose
    // form 2 was made a cash one is refused for it — while the same form named by number simply
    // goes out as what it is.
    let (_dir, main, secure) = pools().await;
    sqlx::query("UPDATE payment_methods SET iscash = 1 WHERE pay_index = 2")
        .execute(&secure)
        .await
        .unwrap();

    match refused(
        &receipt("SELL", "n7", pay(json!({"type": "CASHLESS_1"}))),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::PaymentSlotKindMismatch {
            pay_index,
            slot_iscash,
            kind_is_cash,
            ..
        } => {
            assert_eq!((pay_index, slot_iscash, kind_is_cash), (2, true, false))
        }
        other => panic!("got {other:?}"),
    }
    let by_number = convert(
        &receipt("SELL", "n8", pay(json!({"type": "FORM", "form_index": 2}))),
        &main,
        &secure,
    )
    .await;
    assert_eq!(payments_of(&by_number)[0]["type_code"], "0");
}

// ── what "cash" means downstream ───────────────────────────────────────────

/// A receipt of one good at `price_kopecks`, paid whole by one payment.
fn big_receipt(key: &str, price_kopecks: u64, payment: Value) -> CanonicalCommand {
    let mut payment = payment;
    payment["amount_kopecks"] = json!(price_kopecks);
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SELL",
        "idempotency_key": key,
        "cashier_id": null,
        "department": null,
        "return_check_number": null,
        "payload": {
            "direction": "SALE",
            "goods": [{"name": "Safe", "quantity_milli": 1000, "price_kopecks": price_kopecks,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 43}],
            "payments": [payment],
            "totals": {"sale_kopecks": price_kopecks, "return_kopecks": 0},
        }
    }))
    .expect("the command parses")
}

#[tokio::test]
async fn the_cash_cap_counts_a_second_cash_form_and_not_a_non_cash_fifth_form() {
    let (_dir, main, secure) = pools().await;
    let over_the_cap = 5_000_000; // 50 000.00

    match refused(
        &big_receipt("g1", over_the_cap, json!({"type": "FORM", "form_index": 6})),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::CashCapExceeded { cash_kop, .. } => assert_eq!(cash_kop, 5_000_000),
        other => panic!("got {other:?}"),
    }
    let by_glovo = convert(
        &big_receipt("g2", over_the_cap, json!({"type": "FORM", "form_index": 5})),
        &main,
        &secure,
    )
    .await;
    assert_eq!(payments_of(&by_glovo)[0]["type_code"], "1");
}

// ── the bank terminal's slip on a form beyond the fourth ───────────────────

#[tokio::test]
async fn a_slip_rides_on_a_fifth_form_when_it_names_that_form() {
    let (_dir, main, secure) = pools().await;

    let ok = convert(
        &receipt(
            "SELL",
            "s1",
            pay(json!({"type": "FORM", "form_index": 5, "acquirer_slip": slip(5)})),
        ),
        &main,
        &secure,
    )
    .await;
    assert_eq!(payments_of(&ok)[0]["rrn"], "601234567890");
    assert_eq!(payments_of(&ok)[0]["name"], "ГЛОВО");

    match refused(
        &receipt(
            "SELL",
            "s2",
            pay(json!({"type": "FORM", "form_index": 5, "acquirer_slip": slip(2)})),
        ),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::AcquirerSlipFormMismatch {
            pay_index,
            slip_payment_form_index,
            ..
        } => {
            assert_eq!((pay_index, slip_payment_form_index), (5, 2))
        }
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn a_slip_on_a_cash_form_named_by_number_is_refused() {
    let (_dir, main, secure) = pools().await;

    match refused(
        &receipt(
            "SELL",
            "s3",
            pay(json!({"type": "FORM", "form_index": 6, "acquirer_slip": slip(6)})),
        ),
        &main,
        &secure,
    )
    .await
    {
        ConvertError::AcquirerSlipOnCashPayment { pay_index, .. } => assert_eq!(pay_index, 6),
        other => panic!("got {other:?}"),
    }
}

// ── at the ingress boundary ────────────────────────────────────────────────

#[tokio::test]
async fn ingress_lets_a_fifth_form_through_and_refuses_a_bad_form_number_as_422() {
    let (_dir, main, secure) = pools().await;

    // Reaches the write path (the stub answers 501) instead of being refused at conversion.
    assert_eq!(
        post(
            &receipt("SELL", "i1", pay(json!({"type": "FORM", "form_index": 5}))),
            &main,
            &secure
        )
        .await,
        (501, "NOT_IMPLEMENTED".to_owned())
    );
    assert_eq!(
        post(
            &receipt("SELL", "i2", pay(json!({"type": "FORM"}))),
            &main,
            &secure
        )
        .await,
        (422, "PAYMENT_FORM_INDEX_INVALID".to_owned())
    );
    assert_eq!(
        post(
            &receipt("SELL", "i3", pay(json!({"type": "CASH", "form_index": 2}))),
            &main,
            &secure
        )
        .await,
        (422, "PAYMENT_FORM_INDEX_INVALID".to_owned())
    );
    // A refused receipt leaves nothing behind.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
        .fetch_one(&main)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn a_payment_without_a_form_number_serializes_without_one() {
    // The canonical JSON of a payment that names no number is what it was before the field
    // existed — the idempotency hash of every existing caller's request is unchanged.
    let cmd = receipt(
        "SELL",
        "j1",
        json!([{"type": "CASH", "amount_kopecks": 15000}]),
    );
    let again = serde_json::to_value(&cmd).unwrap();
    assert_eq!(
        again["payload"]["payments"],
        json!([{"type": "CASH", "amount_kopecks": 15000}])
    );
    let by_number = receipt("SELL", "j2", pay(json!({"type": "FORM", "form_index": 5})));
    assert_eq!(
        serde_json::to_value(&by_number).unwrap()["payload"]["payments"],
        json!([{"type": "FORM", "amount_kopecks": 15000, "form_index": 5}])
    );
}

// ── the Z report ───────────────────────────────────────────────────────────

#[tokio::test]
async fn the_z_report_lists_each_form_under_its_name_and_class() {
    let (_dir, main, secure) = pools().await;
    let shift = open_shift(&main).await;
    let sale = receipt(
        "SELL",
        "z1",
        json!([
            {"type": "CASH", "amount_kopecks": 2000},
            {"type": "CASHLESS_2", "amount_kopecks": 3000},
            {"type": "FORM", "form_index": 5, "amount_kopecks": 6000},
            {"type": "FORM", "form_index": 6, "amount_kopecks": 4000},
        ]),
    );
    let stored = convert(&sale, &main, &secure).await.payload_json;
    issued(&main, shift, 1, DocType::Sell, 15000, stored).await;
    let back = receipt(
        "RETURN",
        "z2",
        pay(json!({"type": "FORM", "form_index": 5})),
    );
    let stored = convert(&back, &main, &secure).await.payload_json;
    issued(&main, shift, 2, DocType::Return, 15000, stored).await;

    let z: Value = serde_json::from_str(
        &aggregate_z_payload(&main, FN)
            .await
            .expect("z")
            .payload_json,
    )
    .unwrap();

    let mut rows: Vec<(String, String, i64, i64)> = z["payments"]
        .as_array()
        .expect("payments")
        .iter()
        .map(|row| {
            (
                row["type_code"].as_str().unwrap().to_owned(),
                row["name"].as_str().unwrap().to_owned(),
                row["sum_in_kop"].as_i64().unwrap(),
                row["sum_out_kop"].as_i64().unwrap(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        vec![
            ("0".to_owned(), "Готівка".to_owned(), 2000, 0),
            ("0".to_owned(), "Готівка (друга каса)".to_owned(), 4000, 0),
            ("1".to_owned(), "ГЛОВО".to_owned(), 6000, 15000),
            ("1".to_owned(), "Кредит".to_owned(), 3000, 0),
        ],
        "{z}"
    );
}
