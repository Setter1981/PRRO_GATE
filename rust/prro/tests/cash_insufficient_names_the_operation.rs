//! `422 CASH_INSUFFICIENT` names the operation that was asked (bd `PRRO_GATE-k485`): the text used
//! to say "RETURN would drive cash below zero" for a service cash-out and for the cash advance to
//! a card too. The code and the status are unchanged. Through the real ingress over the console
//! stand, the drawer empty.

mod admin_ui_common;
mod common;
mod console_stand;

use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use serde_json::{json, Value};

async fn answer(s: &Stand, command_type: &str, payload: Value) -> (u16, String, String) {
    let cmd = serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": command_type,
        "cashier_id": OPENER,
        "payload": payload,
    }))
    .expect("the wire command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    match resp.body {
        IngressBody::Error(e) => (resp.http_status, e.error_code, e.error_message),
        _ => (resp.http_status, "OK".into(), String::new()),
    }
}

#[tokio::test]
async fn the_text_names_the_operation_that_would_empty_the_drawer() {
    let s = stand_with(false).await;
    let nothing = json!({"sale_kopecks": 0, "return_kopecks": 0});
    let opened = answer(&s, "SHIFT_OPEN", json!({ "totals": nothing })).await;
    assert_eq!((opened.0, opened.1.as_str()), (200, "OK"), "{opened:?}");

    let back = json!({"sale_kopecks": 0, "return_kopecks": 5000});
    let asked = [
        (
            "RETURN",
            json!({"direction": "RETURN",
                   "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 5000,
                              "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
                   "payments": [{"type": "CASH", "amount_kopecks": 5000}],
                   "totals": back}),
        ),
        ("SERVICE_OUT", json!({ "totals": back })),
        (
            "CASH_ADVANCE_EPZ",
            json!({"payments": [{"type": "CASHLESS_1", "amount_kopecks": 5000, "acquirer_slip": {
                       "payment_form_index": 2, "merchant_id": "S0000001",
                       "terminal_id": "T0000001", "operation_type": "Видача готівки",
                       "pan": "XXXXXXXXXXXX1111", "approval_code": "123456",
                       "payment_system": "VISA", "transaction_code": "000000000001",
                       "fee_kopecks": 0, "cashier_signature_placeholder": false,
                       "cardholder_signature_placeholder": false}}],
                   "totals": nothing}),
        ),
    ];
    for (op, payload) in asked {
        let (status, code, text) = answer(&s, op, payload).await;
        assert_eq!((status, code.as_str()), (422, "CASH_INSUFFICIENT"), "{op}");
        assert_eq!(
            text,
            format!(
                "INV-21: {op} would drive cash below zero — cash_on_hand 0 kop < {op} 5000 kop \
                 (fail-closed)"
            )
        );
    }
}
