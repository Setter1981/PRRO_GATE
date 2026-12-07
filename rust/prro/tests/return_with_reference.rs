//! A RETURN names the receipt it returns, and DPS is told.
//!
//! 1C gives a return the fiscal number of the original sale (`/check/@idcancel`). WebCheck does
//! not put it into the XML: it passes it in the request itself, `client.Check(…, idCancel, …)`
//! (`SubmitPtr.cs:55`) — the `Check.id_cancel` field of the DPS protocol. The gateway used to
//! refuse any command that carried `return_check_number` (422), reasoning from the XML dialect
//! alone; now a RETURN's reference travels: ingress → stored payload → `CheckEnvelope.id_cancel`.
//!
//! It is not part of the signed document, so nothing about the signature or the chain changes.

use prro::db::models::enums::DocType;
use prro::db::models::ids::DocumentId;
use prro::db::repositories::fiscal_documents::{fetch_send_inputs_tx, return_reference_of};
use prro::db::repositories::payment_methods::{insert as pm_insert, NewPaymentMethod};
use prro::db::tx::with_immediate;
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::ingress::convert::{convert_to_signer_payload, ConvertError};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::http_status_for_error_code;
use prro::services::write_path::stage_send::build_send_envelope;
use prro::services::write_path::stage_sign::{
    derive_wire_artifact_kind, validate_signer_payload_shape_for_testing,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";
/// A fiscal number as the test server issues them, and one as production does.
const ORIGINAL: &str = "xNUQTxeF47k";
const ORIGINAL_NUMERIC: &str = "3040412345";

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
            pay_index: 2,
            name: "Картка".to_string(),
            iscash: false,
        },
    )
    .await
    .expect("seed card");
    (dir, main, secure)
}

/// A 100.00 command of the given type, paid by card, with the given `return_check_number`.
fn command(command_type: &str, reference: Value) -> CanonicalCommand {
    let is_return = command_type == "RETURN";
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": "k",
        "cashier_id": null,
        "department": null,
        "return_check_number": reference,
        "payload": {
            "direction": if is_return { "RETURN" } else { "SALE" },
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 10000,
                       "tax_group_1": 0, "tax_group_2": 0, "article_code": 42}],
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": 10000}],
            "totals": if is_return { json!({"sale_kopecks": 0, "return_kopecks": 10000}) }
                      else { json!({"sale_kopecks": 10000, "return_kopecks": 0}) },
        }
    }))
    .expect("the command parses")
}

// ── at the ingress ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_return_keeps_its_reference_in_the_stored_payload() {
    let (_dir, main, secure) = pools().await;
    for original in [ORIGINAL, ORIGINAL_NUMERIC] {
        let converted =
            convert_to_signer_payload(&command("RETURN", json!(original)), FN, &main, &secure)
                .await
                .expect("a return with a reference converts");

        let payload: Value = serde_json::from_str(&converted.payload_json).unwrap();
        assert_eq!(payload["return_check_number"], original);
        assert_eq!(
            return_reference_of(&converted.payload_json).as_deref(),
            Some(original)
        );
        // The signer takes the payload as it is stored.
        let kind = derive_wire_artifact_kind(DocType::Return).unwrap();
        validate_signer_payload_shape_for_testing(kind, &converted.payload_json, Some(10000))
            .expect("the signer accepts a return that carries a reference");
    }
}

#[tokio::test]
async fn a_return_without_a_reference_is_stored_exactly_as_before() {
    let (_dir, main, secure) = pools().await;

    let converted = convert_to_signer_payload(&command("RETURN", Value::Null), FN, &main, &secure)
        .await
        .expect("converts");

    // Not `"return_check_number":null` — the key is absent, so the bytes and the hash that
    // idempotent replay compares are what they were before the field existed.
    assert!(
        !converted.payload_json.contains("return_check_number"),
        "{}",
        converted.payload_json
    );
    assert_eq!(return_reference_of(&converted.payload_json), None);
}

#[tokio::test]
async fn returns_of_different_receipts_are_different_requests() {
    let (_dir, main, secure) = pools().await;
    let hash = |reference: Value| {
        let (main, secure) = (main.clone(), secure.clone());
        async move {
            convert_to_signer_payload(&command("RETURN", reference), FN, &main, &secure)
                .await
                .expect("converts")
                .payload_sha256_canonical
        }
    };

    let (a, b, none) = (
        hash(json!(ORIGINAL)).await,
        hash(json!(ORIGINAL_NUMERIC)).await,
        hash(Value::Null).await,
    );

    assert_ne!(a, b);
    assert_ne!(a, none);
}

#[tokio::test]
async fn only_a_return_may_reference_an_original_receipt() {
    let (_dir, main, secure) = pools().await;
    for command_type in ["SELL", "SHIFT_OPEN", "SERVICE_IN", "X_REPORT"] {
        let err =
            convert_to_signer_payload(&command(command_type, json!(ORIGINAL)), FN, &main, &secure)
                .await
                .expect_err("not a return");
        assert!(
            matches!(err, ConvertError::ReturnCheckNumberNotSupported),
            "{command_type}: got {err:?}"
        );
    }
    assert_eq!(
        http_status_for_error_code("RETURN_CHECK_NUMBER_NOT_SUPPORTED"),
        422
    );
}

#[tokio::test]
async fn a_reference_that_cannot_be_a_fiscal_number_is_refused() {
    let (_dir, main, secure) = pools().await;
    let long = "9".repeat(65);
    for (reference, reason) in [
        ("", "blank"),
        (long.as_str(), "longer than 64 characters"),
        ("30404 12345", "whitespace or control characters"),
        ("3040412345\n", "whitespace or control characters"),
        ("\u{0007}", "whitespace or control characters"),
    ] {
        let err =
            convert_to_signer_payload(&command("RETURN", json!(reference)), FN, &main, &secure)
                .await
                .expect_err("not a fiscal number");
        match err {
            ConvertError::ReturnCheckNumberInvalid { reason: got } => {
                assert_eq!(got, reason, "{reference:?}")
            }
            other => panic!("{reference:?}: got {other:?}"),
        }
    }
    // 64 characters is still an identifier.
    convert_to_signer_payload(
        &command("RETURN", json!("9".repeat(64))),
        FN,
        &main,
        &secure,
    )
    .await
    .expect("64 characters are accepted");
    assert_eq!(
        http_status_for_error_code("RETURN_CHECK_NUMBER_INVALID"),
        422
    );
}

// ── on the way to DPS ────────────────────────────────────────────────────────────────────────

/// A SIGNED online document of the given type with the given stored payload.
async fn signed_doc(
    main: &SqlitePool,
    doc_byte: u8,
    doc_type: &str,
    lnd: i64,
    payload_json: &str,
) -> DocumentId {
    sqlx::query(
        "INSERT OR IGNORE INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(main)
    .await
    .unwrap();
    sqlx::query(
        "INSERT OR IGNORE INTO shifts(shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) \
         VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, 'csh')",
    )
    .bind(vec![0xB1u8; 16])
    .bind(FN)
    .execute(main)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, unsigned_xml_sha256, signed_by_cashier_id) \
         VALUES (?, ?, ?, ?, ?, ?, 'SIGNED', 'b1', 't1', 'ONLINE', \
            '2026-07-08T10:00:00Z', ?, ?, ?, 'csh')",
    )
    .bind(vec![doc_byte; 16])
    .bind(vec![doc_byte ^ 0xFF; 16])
    .bind(FN)
    .bind(vec![0xB1u8; 16])
    .bind(lnd)
    .bind(doc_type)
    .bind(payload_json)
    .bind(vec![0u8; 32])
    .bind(vec![doc_byte; 32])
    .execute(main)
    .await
    .expect("seed document");
    DocumentId::from_bytes([doc_byte; 16])
}

/// What the send stage would put into the request for this document: `id_cancel`.
async fn id_cancel_of(main: &SqlitePool, doc: DocumentId) -> (Option<String>, String) {
    let inputs = with_immediate(main, move |tx| {
        Box::pin(async move {
            fetch_send_inputs_tx(tx, doc)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("read")
    .expect("the document exists");
    let envelope = build_send_envelope(&inputs, vec![1, 2, 3]).expect("envelope");
    (inputs.return_check_number, envelope.id_cancel)
}

#[tokio::test]
async fn the_request_for_a_return_names_the_original_receipt() {
    let (_dir, main, secure) = pools().await;
    let stored = convert_to_signer_payload(&command("RETURN", json!(ORIGINAL)), FN, &main, &secure)
        .await
        .expect("converts")
        .payload_json;
    let doc = signed_doc(&main, 0xA1, "RETURN", 5, &stored).await;

    assert_eq!(
        id_cancel_of(&main, doc).await,
        (Some(ORIGINAL.to_string()), ORIGINAL.to_string())
    );
}

#[tokio::test]
async fn a_return_without_a_reference_and_every_other_document_send_no_reference() {
    let (_dir, main, secure) = pools().await;
    let plain_return =
        convert_to_signer_payload(&command("RETURN", Value::Null), FN, &main, &secure)
            .await
            .expect("converts")
            .payload_json;
    let doc = signed_doc(&main, 0xA1, "RETURN", 5, &plain_return).await;
    assert_eq!(id_cancel_of(&main, doc).await, (None, String::new()));

    // A SELL whose stored payload somehow carried the key (no ingress writes it): the
    // reference is neither read nor sent — only a RETURN refers to an original.
    let odd = r#"{"items":[],"payments":[],"return_check_number":"xNUQTxeF47k"}"#;
    let doc = signed_doc(&main, 0xA2, "SELL", 6, odd).await;
    assert_eq!(id_cancel_of(&main, doc).await, (None, String::new()));
}

#[test]
fn the_reference_is_read_from_a_payload_only_when_it_is_there() {
    assert_eq!(
        return_reference_of(r#"{"items":[],"payments":[],"return_check_number":"3040412345"}"#)
            .as_deref(),
        Some("3040412345")
    );
    assert_eq!(return_reference_of(r#"{"items":[],"payments":[]}"#), None);
    assert_eq!(return_reference_of(r#"{"return_check_number":null}"#), None);
    assert_eq!(return_reference_of("not json"), None);
    assert_eq!(return_reference_of("{}"), None);
}

// ── what the client is told ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_ingress_answers_422_with_a_code_for_each_refusal_and_lets_a_good_return_through() {
    use prro::db::models::enums::Protocol;
    use prro::db::models::ids::DriverId;
    use prro::runtime::ingress::handler::{handle_command, IngressBody};
    use prro::runtime::ingress::seam::UnimplementedWritePath;

    let (_dir, main, secure) = pools().await;
    let post = |cmd: CanonicalCommand| {
        let (main, secure) = (main.clone(), secure.clone());
        async move {
            let reply = handle_command(
                &cmd,
                FN,
                DriverId::new("drv-1").unwrap(),
                Protocol::Rest,
                &main,
                &secure,
                &UnimplementedWritePath,
            )
            .await;
            let code = match reply.body {
                IngressBody::Error(e) => e.error_code,
                other => panic!("expected an error body from the stub write path, got {other:?}"),
            };
            (reply.http_status, code)
        }
    };

    assert_eq!(
        post(command("RETURN", json!("30404 12345"))).await,
        (422, "RETURN_CHECK_NUMBER_INVALID".to_owned())
    );
    assert_eq!(
        post(command("SELL", json!(ORIGINAL))).await,
        (422, "RETURN_CHECK_NUMBER_NOT_SUPPORTED".to_owned())
    );
    // A return with a reference reaches the write path (the stub answers 501).
    assert_eq!(
        post(command("RETURN", json!(ORIGINAL))).await,
        (501, "NOT_IMPLEMENTED".to_owned())
    );
}
