//! What each recorded WebCheck call becomes — pinned as the exact JSON the gateway would get.
//!
//! All data here is invented; no line of a real spool is in this repository.

use prro_webcheck_mirror::spool::{parse_line, SpoolCall, SpoolError};
use prro_webcheck_mirror::translate::{translate, Config, Outcome, Session, Step};
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";

fn config() -> Config {
    let mut config = Config::new();
    config.fn_map.insert(PROD_FN.to_owned(), TEST_FN.to_owned());
    config
}

fn call(n: u64, verb: &str, xml: &str) -> SpoolCall {
    SpoolCall {
        v: 1,
        ts: "2026-12-07T10:30:15.1230000+02:00".to_owned(),
        pid: 4242,
        n,
        verb: verb.to_owned(),
        args: vec![Some(xml.to_owned())],
        out: None,
        ret: Some("true".to_owned()),
        error: None,
        elapsed_ms: 5,
    }
}

fn open_shift(session: &mut Session) {
    let xml = format!(
        "<InputParameters><Parameters FN='{PROD_FN}' OperatorID='{CASHIER}'/></InputParameters>"
    );
    let outcome = translate(&call(1, "OpenShift", &xml), &config(), session);
    assert!(matches!(outcome, Outcome::Mirror { .. }), "{outcome:?}");
}

/// A session with the shift already open.
fn opened() -> Session {
    let mut session = Session::default();
    open_shift(&mut session);
    session
}

fn receipt(session: &mut Session, xml: &str) -> Outcome {
    translate(&call(7, "FiscalReceipt", xml), &config(), session)
}

fn single_post(outcome: Outcome) -> (Value, Vec<String>) {
    match outcome {
        Outcome::Mirror { mut steps, notes } if steps.len() == 1 => match steps.remove(0) {
            Step::Post(command) => (command, notes),
            other @ Step::ServiceOutAllCash { .. } => panic!("not a POST: {other:?}"),
        },
        other => panic!("expected one POST, got {other:?}"),
    }
}

fn code(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::NotMirrored { code, .. } => code,
        other => panic!("expected NotMirrored, got {other:?}"),
    }
}

fn check(body: &str) -> String {
    format!("<check fn=\"{PROD_FN}\" operationtype=\"0\" uuid=\"u-1\">{body}</check>")
}

const BREAD: &str =
    "<good code=\"42\" name=\"Хліб\" quantity=\"1\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\"/>";
const CASH_12_50: &str = "<payments><payment id=\"1\" sum=\"12.50\"/></payments>";

// ---------------------------------------------------------------------------------------------

#[test]
fn calls_that_make_no_fiscal_document_are_ignored() {
    let mut session = Session::default();
    for verb in [
        "StatusBarXML",
        "Initialization",
        "Finalization",
        "GetCurrentStatus",
        "SetSignSettings",
        "ShowSettings",
        "AddOperator",
    ] {
        let xml = format!("<InputParameters><Parameters fn='{PROD_FN}'/></InputParameters>");
        assert_eq!(
            translate(&call(1, verb, &xml), &config(), &mut session),
            Outcome::Ignored,
            "{verb}"
        );
    }
    assert_eq!(session, Session::default());
}

/// The tee records 1C's calls through WebCheck's SERVER variant under their own verbs:
/// `Server.<method>` for `WebCheckServer.ClassFiscal`, `AddIn.Server.Call` for the add-in
/// `AddIn.vk_WebCheckServer` (whose method numbers are not known to be `vk_WebCheck`'s). The
/// mirror does not translate them yet: each is ignored and the session is left as it was — in
/// particular a server `StatusBarXML` naming a receipt must not complete a pair.
#[test]
fn calls_through_webchecks_server_entries_are_ignored_and_leave_the_session_as_it_was() {
    let mut session = opened();
    // A receipt of process 4242 waits for WebCheck's number of it.
    session.receipt_mirrored(4242, "GW-1");
    let before = session.clone();

    let receipt = call(
        7,
        "Server.FiscalReceipt",
        &check(&format!("{BREAD}{CASH_12_50}")),
    );
    let mut status = call(8, "Server.StatusBarXML", PROD_FN);
    status.ret = Some(format!(
        "<OutputParameters><Parameters Err='0' FN='{PROD_FN}' CheckID='3040412345' Offline='0'/></OutputParameters>"
    ));
    let converted = check(&format!("{BREAD}{CASH_12_50}"));
    let process_check = SpoolCall {
        verb: "AddIn.Server.Call".to_owned(),
        args: vec![
            Some("14".to_owned()),
            None,
            Some("dev-1".to_owned()),
            Some(String::new()),
            Some(converted.clone()),
        ],
        out: Some(vec![
            Some("dev-1".to_owned()),
            Some(String::new()),
            Some(converted),
            Some(String::new()),
            Some(String::new()),
            Some("3040412345".to_owned()),
        ]),
        ..call(9, "AddIn.Server.Call", "")
    };

    for recorded in [&receipt, &status, &process_check] {
        assert_eq!(
            translate(recorded, &config(), &mut session),
            Outcome::Ignored,
            "{}",
            recorded.verb
        );
    }
    assert_eq!(session, before);
}

#[test]
fn open_shift_becomes_shift_open_for_the_test_fiscal_number_and_the_named_cashier() {
    let mut session = Session::default();
    let xml = format!(
        "<InputParameters><Parameters FN='{PROD_FN}' OperatorID=' {CASHIER} '/></InputParameters>"
    );

    let (command, notes) = single_post(translate(
        &call(3, "OpenShift", &xml),
        &config(),
        &mut session,
    ));

    assert_eq!(
        command,
        json!({
            "schema_version": "1.0",
            "fiscal_number": TEST_FN,
            "command_type": "SHIFT_OPEN",
            "idempotency_key": "wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:3",
            "cashier_id": CASHIER,
            "department": null,
            "return_check_number": null,
            "payload": {"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}},
        })
    );
    assert!(notes.is_empty());
    assert_eq!(
        session.cashier_by_fn.get(PROD_FN).map(String::as_str),
        Some(CASHIER)
    );
}

#[test]
fn a_call_webcheck_refused_is_not_mirrored_and_does_not_open_a_shift() {
    let mut session = Session::default();
    let xml = format!(
        "<InputParameters><Parameters FN='{PROD_FN}' OperatorID='{CASHIER}'/></InputParameters>"
    );

    let mut refused = call(1, "OpenShift", &xml);
    refused.ret = Some("false".to_owned());
    assert_eq!(
        code(&translate(&refused, &config(), &mut session)),
        "WEBCHECK_REFUSED"
    );

    let mut threw = call(2, "OpenShift", &xml);
    threw.ret = None;
    threw.error = Some("System.TimeoutException: dps".to_owned());
    let outcome = translate(&threw, &config(), &mut session);
    assert_eq!(
        outcome,
        Outcome::NotMirrored {
            code: "WEBCHECK_REFUSED",
            detail: "System.TimeoutException: dps".to_owned()
        }
    );

    // No shift was opened on the production side, so the receipt has no cashier to go under.
    assert_eq!(session, Session::default());
    assert_eq!(
        code(&receipt(
            &mut session,
            &check(&format!("{BREAD}{CASH_12_50}"))
        )),
        "NO_SHIFT_SEEN"
    );
}

#[test]
fn a_fiscal_number_that_is_not_mapped_is_never_mirrored() {
    let mut session = Session::default();
    let xml = "<InputParameters><Parameters FN='4000999999' OperatorID='1'/></InputParameters>";

    let outcome = translate(&call(1, "OpenShift", xml), &config(), &mut session);

    assert_eq!(
        outcome,
        Outcome::NotMirrored {
            code: "FN_NOT_MAPPED",
            detail: "4000999999".to_owned()
        }
    );
    assert_eq!(session, Session::default());
    // An empty configuration mirrors nothing at all.
    let xml =
        format!("<InputParameters><Parameters FN='{PROD_FN}' OperatorID='1'/></InputParameters>");
    assert_eq!(
        code(&translate(
            &call(1, "OpenShift", &xml),
            &Config::new(),
            &mut session
        )),
        "FN_NOT_MAPPED"
    );
}

#[test]
fn a_sale_becomes_sell_with_lines_discount_payment_and_total() {
    let mut session = opened();
    // Line 1: plain. Line 2: weighted, 0.500 × 80.00 = 40.00, sold for 35.00 → 5.00 discount.
    // Line 3: 2 × 10.00 = 20.00, sold for 21.00 → 1.00 markup. Payment form 2 is unused (0).
    let xml = check(
        "<l up1=\"Дякуємо\"/>\
         <good code=\"42\" name=\" Хліб \" quantity=\"1\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\"/>\
         <good code=\"0007\" name=\"Сир\" quantity=\"0,5\" price=\"80\" sum=\"35.00\" taxrate=\"b\" uktzed=\"0406\" barcode=\"4820000000017\" excisestamp=\"\"/>\
         <good code=\"9\" name=\"Вода\" quantity=\"2\" price=\"10.00\" sum=\"21\" taxrate=\"8\" excisestamp=\"ABCD123456\"/>\
         <payments><payment id=\"1\" sum=\"68.50\" smb=\"100\"/><payment id=\"2\" sum=\"0\"/></payments>",
    );

    let (command, notes) = single_post(receipt(&mut session, &xml));

    assert_eq!(
        command,
        json!({
            "schema_version": "1.0",
            "fiscal_number": TEST_FN,
            "command_type": "SELL",
            "idempotency_key": "wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:7",
            "cashier_id": CASHIER,
            "department": null,
            "return_check_number": null,
            "payload": {
                "direction": "SALE",
                "goods": [
                    {"name": "Хліб", "uktzed": null, "quantity_milli": 1000, "price_kopecks": 1250,
                     "tax_group_1": 1, "tax_group_2": 0, "article_code": 42, "discount": null,
                     "excise_stamps": [], "barcode": null},
                    {"name": "Сир", "uktzed": "0406", "quantity_milli": 500, "price_kopecks": 8000,
                     "tax_group_1": 2, "tax_group_2": 0, "article_code": 7,
                     "discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 500},
                     "excise_stamps": [], "barcode": "4820000000017"},
                    {"name": "Вода", "uktzed": null, "quantity_milli": 2000, "price_kopecks": 1000,
                     "tax_group_1": 8, "tax_group_2": 0, "article_code": 9,
                     "discount": {"direction": "MARKUP", "name": "Надбавка", "amount_kopecks": 100},
                     "excise_stamps": ["ABCD123456"], "barcode": null},
                ],
                "payments": [{"type": "CASH", "amount_kopecks": 6850}],
                "totals": {"sale_kopecks": 6850, "return_kopecks": 0},
            },
        })
    );
    assert!(notes.is_empty());
}

#[test]
fn a_return_becomes_return_and_says_its_reference_was_left_out() {
    let mut session = opened();
    let xml = format!(
        "<check fn=\"{PROD_FN}\" operationtype=\"1\" idcancel=\"123456789\">{BREAD}{CASH_12_50}</check>"
    );

    let (command, notes) = single_post(receipt(&mut session, &xml));

    assert_eq!(command["command_type"], "RETURN");
    assert_eq!(command["return_check_number"], Value::Null);
    assert_eq!(command["payload"]["direction"], "RETURN");
    assert_eq!(
        command["payload"]["totals"],
        json!({"sale_kopecks": 0, "return_kopecks": 1250})
    );
    assert_eq!(
        command["payload"]["payments"],
        json!([{"type": "CASH", "amount_kopecks": 1250}])
    );
    assert_eq!(
        notes,
        ["the returned receipt was not mirrored: the return is sent without its reference"]
    );

    // A return without a reference has nothing to note.
    let xml = format!("<check fn=\"{PROD_FN}\" operationtype=\"1\">{BREAD}{CASH_12_50}</check>");
    assert!(single_post(receipt(&mut session, &xml)).1.is_empty());
}

#[test]
fn names_are_matched_in_any_case_and_a_closing_tag_in_another_case_is_tolerated() {
    let mut session = opened();
    let xml = format!(
        "<Check FN=\"{PROD_FN}\" OperationType=\"0\">\
         <Good CODE=\"42\" Name=\"Хліб\" Quantity=\"1\" PRICE=\"12.50\" Sum=\"12.50\" TaxRate=\"а\"/>\
         <Payments><Payment ID=\"1\" SUM=\"12.50\"/></PAYMENTS></CHECK>"
    );

    let (command, _) = single_post(receipt(&mut session, &xml));

    assert_eq!(command["command_type"], "SELL");
    assert_eq!(command["payload"]["goods"][0]["tax_group_1"], 1);
    assert_eq!(command["payload"]["payments"][0]["amount_kopecks"], 1250);
}

#[test]
fn the_default_quantity_is_one() {
    let mut session = opened();
    let xml = check(&format!(
        "<good code=\"42\" name=\"Хліб\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\"/>{CASH_12_50}"
    ));

    let (command, _) = single_post(receipt(&mut session, &xml));

    assert_eq!(command["payload"]["goods"][0]["quantity_milli"], 1000);
    assert_eq!(command["payload"]["goods"][0]["discount"], Value::Null);
}

#[test]
fn tax_letters_cyrillic_latin_and_numbers_map_to_webchecks_group_numbers() {
    let mut session = opened();
    let cases = [
        ("А", 1),
        ("a", 1),
        ("1", 1),
        ("Б", 2),
        ("B", 2),
        ("В", 3),
        ("v", 3),
        ("W", 3),
        ("Е", 8),
        ("ё", 8),
        ("e", 8),
        ("Ж", 9),
        ("j", 9),
        ("З", 10),
        ("z", 10),
        ("К", 11),
        ("k", 11),
        ("Л", 12),
        // VAT + excise: one group number each, as the gateway's tax table has them.
        ("ГА", 4),
        ("ga", 4),
        ("4", 4),
        ("ГБ", 5),
        ("gb", 5),
        ("ДА", 6),
        ("da", 6),
        ("l", 12),
        (" 12 ", 12),
    ];
    for (letter, group) in cases {
        let xml = check(&format!(
            "<good code=\"1\" name=\"x\" price=\"1\" sum=\"1\" taxrate=\"{letter}\"/><payments><payment id=\"1\" sum=\"1\"/></payments>"
        ));
        let (command, _) = single_post(receipt(&mut session, &xml));
        assert_eq!(
            command["payload"]["goods"][0]["tax_group_1"], group,
            "taxrate {letter:?}"
        );
    }
    for (letter, expected) in [
        ("ДБ", "TAX_GROUP_UNKNOWN"),
        ("db", "TAX_GROUP_UNKNOWN"),
        ("7", "TAX_GROUP_UNKNOWN"),
        ("", "TAX_GROUP_UNKNOWN"),
        ("Я", "TAX_GROUP_UNKNOWN"),
        ("0", "TAX_GROUP_UNKNOWN"),
        ("13", "TAX_GROUP_UNKNOWN"),
    ] {
        let xml = check(&format!(
            "<good code=\"1\" name=\"x\" price=\"1\" sum=\"1\" taxrate=\"{letter}\"/><payments><payment id=\"1\" sum=\"1\"/></payments>"
        ));
        assert_eq!(
            code(&receipt(&mut session, &xml)),
            expected,
            "taxrate {letter:?}"
        );
    }
}

#[test]
fn what_cannot_be_translated_faithfully_is_reported_not_guessed() {
    let mut session = opened();
    let pay = "<payments><payment id=\"1\" sum=\"16.39\"/></payments>";
    let cases: [(&str, String); 11] = [
        ("NON_NUMERIC_ITEM_CODE", check(&format!("<good code=\"НФ-000123\" name=\"x\" price=\"1\" sum=\"1\" taxrate=\"А\"/>{pay}"))),
        ("NON_NUMERIC_ITEM_CODE", check(&format!("<good name=\"x\" price=\"1\" sum=\"1\" taxrate=\"А\"/>{pay}"))),
        ("TOO_PRECISE", check(&format!("<good code=\"1\" name=\"x\" price=\"1.005\" sum=\"1\" taxrate=\"А\"/>{pay}"))),
        ("BAD_NUMBER", check(&format!("<good code=\"1\" name=\"x\" price=\"abc\" sum=\"1\" taxrate=\"А\"/>{pay}"))),
        ("BAD_NUMBER", check(&format!("<good code=\"1\" name=\"x\" price=\"1\" taxrate=\"А\"/>{pay}"))),
        ("BAD_LINE", check(&format!("<good code=\"1\" name=\" \" price=\"1\" sum=\"1\" taxrate=\"А\"/>{pay}"))),
        ("BAD_LINE", check(pay)),
        ("ADVANCE_LINE_NOT_MAPPED", check(&format!("<good code=\"1\" name=\"x\" price=\"1\" sum=\"1\" taxrate=\"А\" avans=\"0.50\"/>{pay}"))),
        ("PAYMENT_FORM_NOT_MAPPED", check(&format!("{BREAD}<payments><payment id=\"5\" sum=\"12.50\"/></payments>"))),
        ("BAD_PAYMENT", check(&format!("{BREAD}<payments><payment id=\"card\" sum=\"12.50\"/></payments>"))),
        ("XML_NOT_WELL_FORMED", format!("<check fn=\"{PROD_FN}\" operationtype=\"0\">{BREAD}")),
    ];
    for (expected, xml) in cases {
        assert_eq!(code(&receipt(&mut session, &xml)), expected, "{xml}");
    }
    for (expected, operation) in [
        ("SERVICE_RECEIPT_NOT_MAPPED", "8"),
        ("SERVICE_RECEIPT_NOT_MAPPED", "+8"),
        ("OPERATION_TYPE_UNKNOWN", "2"),
        ("OPERATION_TYPE_UNKNOWN", ""),
    ] {
        let xml = format!(
            "<check fn=\"{PROD_FN}\" operationtype=\"{operation}\">{BREAD}{CASH_12_50}</check>"
        );
        assert_eq!(
            code(&receipt(&mut session, &xml)),
            expected,
            "operationtype {operation:?}"
        );
    }
    // An advance of zero is not an advance.
    let xml = check(&format!("<good code=\"1\" name=\"x\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\" avans=\"0\"/>{CASH_12_50}"));
    assert!(matches!(
        receipt(&mut session, &xml),
        Outcome::Mirror { .. }
    ));
}

#[test]
fn the_four_default_payment_forms_map_to_the_gateways_four_slots() {
    let mut session = opened();
    let xml = check(&format!(
        "{BREAD}<payments><payment id=\"1\" sum=\"1.50\"/><payment id=\"2\" sum=\"2.00\"/><payment id=\"3\" sum=\"4.00\"/><payment id=\"4\" sum=\"5.00\"/></payments>"
    ));

    let (command, _) = single_post(translate(
        &call(7, "FiscalReceipt", &xml),
        &config(),
        &mut session,
    ));

    assert_eq!(
        command["payload"]["payments"],
        json!([
            {"type": "CASH", "amount_kopecks": 150},
            {"type": "CASHLESS_1", "amount_kopecks": 200},
            {"type": "CASHLESS_2", "amount_kopecks": 400},
            {"type": "CASHLESS_3", "amount_kopecks": 500},
        ])
    );
    // A fifth form has no slot on the gateway: unmapped unless the operator says where it goes.
    let xml = check(&format!(
        "{BREAD}<payments><payment id=\"5\" sum=\"12.50\"/></payments>"
    ));
    assert_eq!(
        code(&translate(
            &call(8, "FiscalReceipt", &xml),
            &config(),
            &mut session
        )),
        "PAYMENT_FORM_NOT_MAPPED"
    );
}

#[test]
fn a_configured_payment_form_is_sent_as_its_gateway_type() {
    let mut session = opened();
    let mut config = config();
    // Overriding a default: on this register form 2 is not a card.
    config.pay_map.insert(2, "CASHLESS_3".to_owned());
    let xml = check(&format!(
        "{BREAD}<payments><payment id=\"1\" sum=\"2.50\"/><payment id=\"2\" sum=\"10.00\"/></payments>"
    ));

    let (command, _) = single_post(translate(
        &call(7, "FiscalReceipt", &xml),
        &config,
        &mut session,
    ));

    assert_eq!(
        command["payload"]["payments"],
        json!([{"type": "CASH", "amount_kopecks": 250}, {"type": "CASHLESS_3", "amount_kopecks": 1000}])
    );
}

#[test]
fn cash_in_and_cash_out_carry_the_amount_in_the_field_the_gateway_reads() {
    let mut session = opened();
    let cash = |attrs: &str| {
        format!("<InputParameters><Parameters FN='{PROD_FN}' {attrs}/></InputParameters>")
    };

    let (command, _) = single_post(translate(
        &call(8, "CashInOut", &cash("SumIn='500.00'")),
        &config(),
        &mut session,
    ));
    assert_eq!(command["command_type"], "SERVICE_IN");
    assert_eq!(command["cashier_id"], CASHIER);
    assert_eq!(
        command["payload"],
        json!({"direction": "SALE", "totals": {"sale_kopecks": 50000, "return_kopecks": 0}})
    );

    let (command, _) = single_post(translate(
        &call(9, "CashInOut", &cash("SumOut='120,50'")),
        &config(),
        &mut session,
    ));
    assert_eq!(command["command_type"], "SERVICE_OUT");
    assert_eq!(
        command["payload"],
        json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 12050}})
    );

    // WebCheck tests SumIn first.
    let (command, _) = single_post(translate(
        &call(10, "CashInOut", &cash("SumIn='1' SumOut='2'")),
        &config(),
        &mut session,
    ));
    assert_eq!(command["command_type"], "SERVICE_IN");

    assert_eq!(
        code(&translate(
            &call(11, "CashInOut", &cash("SumIn='0' SumOut=''")),
            &config(),
            &mut session
        )),
        "NO_AMOUNT"
    );
    assert_eq!(
        code(&translate(
            &call(12, "CashInOut", &cash("SumIn='x'")),
            &config(),
            &mut session
        )),
        "BAD_NUMBER"
    );
    assert_eq!(
        code(&translate(
            &call(13, "CashInOut", &cash("SumIn='5'")),
            &config(),
            &mut Session::default()
        )),
        "NO_SHIFT_SEEN"
    );
}

#[test]
fn the_x_report_is_sent_under_the_shifts_cashier() {
    let mut session = opened();
    let xml = format!("<InputParameters><Parameters FN='{PROD_FN}'/></InputParameters>");

    let (command, _) = single_post(translate(
        &call(5, "ReportX", &xml),
        &config(),
        &mut session,
    ));

    assert_eq!(command["command_type"], "X_REPORT");
    assert_eq!(command["cashier_id"], CASHIER);
    // The shift stays open.
    assert!(session.cashier_by_fn.contains_key(PROD_FN));
    assert_eq!(
        code(&translate(
            &call(5, "ReportX", &xml),
            &config(),
            &mut Session::default()
        )),
        "NO_SHIFT_SEEN"
    );
}

#[test]
fn the_z_report_closes_the_shift_and_takes_the_cash_out_first_when_1c_asks() {
    let mut session = opened();
    let xml = format!(
        "<InputParameters><Parameters FN='{PROD_FN}' OperatorID='{CASHIER}' shiftCashInOut='1'/></InputParameters>"
    );

    let outcome = translate(&call(20, "ReportZ", &xml), &config(), &mut session);

    let Outcome::Mirror { steps, notes } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(steps.len(), 2);
    assert_eq!(
        steps[0],
        Step::ServiceOutAllCash {
            fiscal_number: TEST_FN.to_owned(),
            cashier_id: CASHIER.to_owned(),
            idempotency_key: "wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:20:cashout"
                .to_owned(),
        }
    );
    let Step::Post(z) = &steps[1] else {
        panic!("{:?}", steps[1])
    };
    assert_eq!(z["command_type"], "Z_REPORT");
    assert_eq!(z["cashier_id"], CASHIER);
    assert_eq!(
        z["idempotency_key"],
        "wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:20"
    );
    assert!(notes.is_empty());

    // The shift is closed: the next receipt has no shift to go under.
    assert_eq!(session, Session::default());
    assert_eq!(
        code(&receipt(
            &mut session,
            &check(&format!("{BREAD}{CASH_12_50}"))
        )),
        "NO_SHIFT_SEEN"
    );
}

#[test]
fn a_z_report_without_the_cash_flag_is_one_step_and_names_who_closed() {
    let mut session = opened();
    let other = "3987654321";
    let xml = format!("<InputParameters><Parameters FN='{PROD_FN}' OperatorID='{other}' shiftCashInOut='0'/></InputParameters>");

    let (z, notes) = single_post(translate(
        &call(21, "ReportZ", &xml),
        &config(),
        &mut session,
    ));

    assert_eq!(z["command_type"], "Z_REPORT");
    // 1C named another person: the gateway is told who actually closed.
    assert_eq!(z["cashier_id"], other);
    assert_eq!(
        notes,
        ["the Z report is closed by a different cashier than opened the shift"]
    );

    // Without an OperatorID the shift's own cashier closes; without a shift nothing is sent.
    let mut session = opened();
    let xml = format!("<InputParameters><Parameters FN='{PROD_FN}'/></InputParameters>");
    let (z, notes) = single_post(translate(
        &call(22, "ReportZ", &xml),
        &config(),
        &mut session,
    ));
    assert_eq!(z["cashier_id"], CASHIER);
    assert!(notes.is_empty());
    assert_eq!(
        code(&translate(
            &call(23, "ReportZ", &xml),
            &config(),
            &mut session
        )),
        "NO_SHIFT_SEEN"
    );
}

#[test]
fn a_mode_switch_is_not_mirrored() {
    let mut session = opened();
    let xml = format!("<InputParameters><Parameters FN='{PROD_FN}'/></InputParameters>");
    assert_eq!(
        code(&translate(
            &call(2, "OnlineToOffline", &xml),
            &config(),
            &mut session
        )),
        "MODE_SWITCH_NOT_MIRRORED"
    );
    assert_eq!(
        code(&translate(
            &call(3, "OfflineToOnline", &xml),
            &config(),
            &mut session
        )),
        "MODE_SWITCH_NOT_MIRRORED"
    );
    // …and a malformed envelope or a missing fiscal number is not mirrored either.
    assert_eq!(
        code(&translate(
            &call(4, "OpenShift", "<Other><Parameters FN='1'/></Other>"),
            &config(),
            &mut session
        )),
        "UNEXPECTED_ROOT"
    );
    // The attributes are read from `Parameters` only — not from whatever element comes first.
    let stray =
        format!("<InputParameters><Other FN='{PROD_FN}' OperatorID='1'/></InputParameters>");
    assert_eq!(
        code(&translate(
            &call(4, "OpenShift", &stray),
            &config(),
            &mut session
        )),
        "UNEXPECTED_ROOT"
    );
    let second = format!(
        "<InputParameters>\n  <Note/>\n  <Parameters FN='{PROD_FN}' OperatorID='77'/>\n</InputParameters>"
    );
    let (command, _) = single_post(translate(
        &call(4, "OpenShift", &second),
        &config(),
        &mut Session::default(),
    ));
    assert_eq!(command["cashier_id"], "77");
    assert_eq!(
        code(&translate(
            &call(
                5,
                "OpenShift",
                "<InputParameters><Parameters OperatorID='1'/></InputParameters>"
            ),
            &config(),
            &mut session
        )),
        "MISSING_FN"
    );
    let xml = format!("<InputParameters><Parameters FN='{PROD_FN}'/></InputParameters>");
    assert_eq!(
        code(&translate(
            &call(6, "OpenShift", &xml),
            &config(),
            &mut session
        )),
        "MISSING_OPERATOR"
    );
    let mut no_argument = call(7, "OpenShift", "");
    no_argument.args.clear();
    assert_eq!(
        code(&translate(&no_argument, &config(), &mut session)),
        "NO_ARGUMENT"
    );
}

// ---------------------------------------------------------------------------------------------

#[test]
fn a_spool_line_written_by_the_tee_is_read_back() {
    let line = r#"{"v":1,"ts":"2026-12-07T10:30:15.1230000+02:00","pid":4242,"n":7,"verb":"FiscalReceipt","args":["<check fn=\"4000000001\"/>",null],"ret":"true","error":null,"elapsed_ms":412}"#;

    let call = parse_line(line).unwrap();

    assert_eq!(call.verb, "FiscalReceipt");
    assert_eq!(
        call.args,
        vec![Some("<check fn=\"4000000001\"/>".to_owned()), None]
    );
    assert_eq!(call.identity(), "2026-12-07T10:30:15.1230000+02:00:4242:7");
    assert!(call.accepted());

    let threw = r#"{"v":1,"ts":"t","pid":1,"n":1,"verb":"OpenShift","args":[],"ret":null,"error":"System.Exception: x","elapsed_ms":0}"#;
    assert!(!parse_line(threw).unwrap().accepted());
    let refused = r#"{"v":1,"ts":"t","pid":1,"n":1,"verb":"OpenShift","args":[],"ret":"false","error":null,"elapsed_ms":0}"#;
    assert!(!parse_line(refused).unwrap().accepted());
}

#[test]
fn a_newer_spool_format_is_refused_by_name_and_a_torn_line_is_malformed() {
    let newer = r#"{"v":2,"ts":"t","pid":1,"n":1,"verb":"X","something":"new"}"#;
    assert_eq!(parse_line(newer), Err(SpoolError::UnknownVersion(2)));
    assert!(matches!(
        parse_line(r#"{"v":1,"ts":"t","pid":1,"n":1,"verb":"Fisc"#),
        Err(SpoolError::Malformed(_))
    ));
    assert!(matches!(
        parse_line("not json"),
        Err(SpoolError::Malformed(_))
    ));
    assert!(matches!(
        parse_line(r#"{"v":1}"#),
        Err(SpoolError::Malformed(_))
    ));
}

// ── the bank terminal's requisites ───────────────────────────────────────────────────────────

const TERMINAL: &str = "<l up1=\"Дякуємо\" pa=\"M1234567\" pb=\" S1K80ABC \" pc=\"Оплата\" pd=\"XXXXXXXXXXXX1234\" pe=\"123456\" psnm=\"MasterCard\" rrn=\"601234567890\" pf=\"1,50\"/>";

#[test]
fn a_card_payment_carries_the_terminals_requisites_and_a_cash_one_does_not() {
    let mut session = opened();
    let xml = check(&format!(
        "{TERMINAL}{BREAD}<payments><payment id=\"1\" sum=\"2.50\"/><payment id=\"2\" sum=\"10.00\"/></payments>"
    ));

    let (command, notes) = single_post(receipt(&mut session, &xml));

    assert_eq!(
        command["payload"]["payments"],
        json!([
            {"type": "CASH", "amount_kopecks": 250},
            {"type": "CASHLESS_1", "amount_kopecks": 1000, "acquirer_slip": {
                "payment_form_index": 2,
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
            }},
        ])
    );
    assert!(notes.is_empty());
}

#[test]
fn every_non_cash_payment_of_the_receipt_gets_the_requisites_under_its_own_form() {
    // WebCheck writes the one set of requisites onto every non-cash row (DopTegE).
    let mut session = opened();
    let xml = check(&format!(
        "{TERMINAL}{BREAD}<payments><payment id=\"2\" sum=\"10.00\"/><payment id=\"4\" sum=\"2.50\"/></payments>"
    ));

    let (command, _) = single_post(receipt(&mut session, &xml));

    let payments = command["payload"]["payments"].as_array().unwrap();
    assert_eq!(payments[0]["acquirer_slip"]["payment_form_index"], 2);
    assert_eq!(payments[1]["acquirer_slip"]["payment_form_index"], 4);
    assert_eq!(
        payments[1]["acquirer_slip"]["transaction_code"],
        "601234567890"
    );
}

#[test]
fn the_slip_names_the_gateways_payment_form_not_webchecks() {
    // WebCheck form 5 mapped onto the gateway's third non-cash form (its form 4), form 2 onto
    // the second (its form 3), form 3 onto the first (its form 2).
    let mut session = opened();
    let mut config = config();
    config.pay_map.insert(5, "CASHLESS_3".to_owned());
    config.pay_map.insert(2, "CASHLESS_2".to_owned());
    config.pay_map.insert(3, "CASHLESS_1".to_owned());
    let xml = check(&format!(
        "{TERMINAL}{BREAD}<payments><payment id=\"5\" sum=\"10.00\"/><payment id=\"2\" sum=\"1.50\"/><payment id=\"3\" sum=\"1.00\"/></payments>"
    ));

    let (command, _) = single_post(translate(
        &call(7, "FiscalReceipt", &xml),
        &config,
        &mut session,
    ));

    let payments = command["payload"]["payments"].as_array().unwrap();
    assert_eq!(payments[0]["type"], "CASHLESS_3");
    assert_eq!(payments[0]["acquirer_slip"]["payment_form_index"], 4);
    assert_eq!(payments[1]["type"], "CASHLESS_2");
    assert_eq!(payments[1]["acquirer_slip"]["payment_form_index"], 3);
    assert_eq!(payments[2]["type"], "CASHLESS_1");
    assert_eq!(payments[2]["acquirer_slip"]["payment_form_index"], 2);
}

#[test]
fn a_fifth_form_is_sent_by_the_gateways_form_number_and_its_slip_names_that_number() {
    // The register's own fifth form mapped onto the gateway's form 5; WebCheck form 2 onto the
    // gateway's form 9 — the numbers on the two sides need not match.
    let mut session = opened();
    let mut config = config();
    config.pay_map.insert(5, "FORM:5".to_owned());
    config.pay_map.insert(2, "FORM:9".to_owned());
    let xml = check(&format!(
        "{TERMINAL}{BREAD}<payments><payment id=\"5\" sum=\"10.00\"/><payment id=\"2\" sum=\"1.50\"/><payment id=\"1\" sum=\"1.00\"/></payments>"
    ));

    let (command, _) = single_post(translate(
        &call(7, "FiscalReceipt", &xml),
        &config,
        &mut session,
    ));

    let payments = command["payload"]["payments"].as_array().unwrap();
    assert_eq!(payments[0]["type"], "FORM");
    assert_eq!(payments[0]["form_index"], 5);
    assert_eq!(payments[0]["amount_kopecks"], 1000);
    assert_eq!(payments[0]["acquirer_slip"]["payment_form_index"], 5);
    assert_eq!(payments[1]["type"], "FORM");
    assert_eq!(payments[1]["form_index"], 9);
    assert_eq!(payments[1]["acquirer_slip"]["payment_form_index"], 9);
    // A named type carries no number, as before.
    assert_eq!(
        payments[2],
        serde_json::json!({"type": "CASH", "amount_kopecks": 100})
    );
}

#[test]
fn a_form_target_is_form_colon_a_number_from_1_to_99() {
    use prro_webcheck_mirror::translate::form_target;
    assert_eq!(form_target("FORM:1"), Some(1));
    assert_eq!(form_target("FORM:5"), Some(5));
    assert_eq!(form_target("FORM:99"), Some(99));
    for not_one in [
        "FORM:0",
        "FORM:100",
        "FORM:",
        "FORM",
        "FORM:+5",
        "FORM:5x",
        "form:5",
        "CASHLESS_1",
        "CASH",
        "",
    ] {
        assert_eq!(form_target(not_one), None, "{not_one:?}");
    }
}

#[test]
fn a_receipt_without_terminal_data_has_no_slip_even_when_it_has_text_lines() {
    let mut session = opened();
    // `<l>` with header lines only, and one with every terminal attribute blank.
    for text_only in [
        "<l up1=\"Дякуємо\" dn1=\"До побачення\"/>",
        "<l pa=\"\" pb=\" \" rrn=\"\" pf=\"\"/>",
        "",
    ] {
        let xml = check(&format!(
            "{text_only}{BREAD}<payments><payment id=\"2\" sum=\"12.50\"/></payments>"
        ));
        let (command, notes) = single_post(receipt(&mut session, &xml));
        assert_eq!(
            command["payload"]["payments"],
            json!([{"type": "CASHLESS_1", "amount_kopecks": 1250}]),
            "{text_only}"
        );
        assert!(notes.is_empty());
    }
}

#[test]
fn a_partial_slip_is_sent_as_it_is_and_a_commission_that_is_not_a_number_is_refused() {
    let mut session = opened();
    let xml = check(&format!(
        "<l rrn=\"601234567890\"/>{BREAD}<payments><payment id=\"2\" sum=\"12.50\"/></payments>"
    ));
    let (command, _) = single_post(receipt(&mut session, &xml));
    let slip = &command["payload"]["payments"][0]["acquirer_slip"];
    assert_eq!(slip["transaction_code"], "601234567890");
    assert_eq!(slip["merchant_id"], "");
    assert_eq!(slip["fee_kopecks"], 0);

    let xml = check(&format!(
        "<l rrn=\"1\" pf=\"abc\"/>{BREAD}<payments><payment id=\"2\" sum=\"12.50\"/></payments>"
    ));
    assert_eq!(code(&receipt(&mut session, &xml)), "BAD_NUMBER");
}

#[test]
fn dropping_the_slip_is_explicit_and_noted() {
    let mut session = opened();
    let mut config = config();
    config.drop_acquirer_slip = true;
    let xml = check(&format!(
        "{TERMINAL}{BREAD}<payments><payment id=\"2\" sum=\"12.50\"/></payments>"
    ));

    let (command, notes) = single_post(translate(
        &call(7, "FiscalReceipt", &xml),
        &config,
        &mut session,
    ));

    assert_eq!(
        command["payload"]["payments"],
        json!([{"type": "CASHLESS_1", "amount_kopecks": 1250}])
    );
    assert_eq!(
        notes,
        ["the card terminal's requisites are not sent (--drop-acquirer-slip)"]
    );

    // Nothing to drop on a cash receipt: no note.
    let xml = check(&format!("{TERMINAL}{BREAD}{CASH_12_50}"));
    let (_, notes) = single_post(translate(
        &call(8, "FiscalReceipt", &xml),
        &config,
        &mut session,
    ));
    assert!(notes.is_empty());
}

// ── weighed goods ────────────────────────────────────────────────────────────────────────────

fn weighed(quantity: &str, price: &str, sum: &str) -> Value {
    let mut session = opened();
    let xml = check(&format!(
        "<good code=\"1\" name=\"Сир\" quantity=\"{quantity}\" price=\"{price}\" sum=\"{sum}\" taxrate=\"А\"/>\
         <payments><payment id=\"1\" sum=\"{sum}\"/></payments>"
    ));
    let (command, notes) = single_post(receipt(&mut session, &xml));
    assert!(notes.is_empty(), "{notes:?}");
    command["payload"]["goods"][0].clone()
}

#[test]
fn a_weighed_line_is_sent_with_its_quantity_and_price_and_no_invented_discount() {
    // 0.357 × 45.90 = 16.3863 → 16.39, which is what 1C charged.
    let line = weighed("0.357", "45.90", "16.39");
    assert_eq!(line["quantity_milli"], 357);
    assert_eq!(line["price_kopecks"], 4590);
    assert_eq!(line["discount"], Value::Null);

    // Exactly half a kopeck rounds up: 0.5 × 0.01 = 0.005 → 0.01.
    assert_eq!(weighed("0.5", "0.01", "0.01")["discount"], Value::Null);
    // Just under half stays down: 0.345 × 89.90 = 31.0155 → 31.02; 0.449 × 0.01 → 0.00.
    assert_eq!(weighed("0.345", "89.90", "31.02")["discount"], Value::Null);
}

#[test]
fn what_1c_charged_less_or_more_than_the_rounded_product_is_a_discount_or_a_markup() {
    // Full price 16.39; charged 15.00 → discount 1.39; charged 17.00 → markup 0.61.
    assert_eq!(
        weighed("0.357", "45.90", "15.00")["discount"],
        json!({"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 139})
    );
    assert_eq!(
        weighed("0.357", "45.90", "17.00")["discount"],
        json!({"direction": "MARKUP", "name": "Надбавка", "amount_kopecks": 61})
    );
    // 1C rounded down where half-up rounds up (16.3863 charged as 16.38): one kopeck of
    // discount, so that full price − discount is exactly what was charged.
    assert_eq!(
        weighed("0.357", "45.90", "16.38")["discount"],
        json!({"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 1})
    );
}

// ── a return names its original by the gateway's number ──────────────────────────────────────

/// WebCheck's status answer after a receipt it issued as `check_id`.
fn status(pid: u32, check_id: Option<&str>) -> SpoolCall {
    let id = check_id.map_or_else(String::new, |id| format!(" CheckID='{id}'"));
    let mut call = call(8, "StatusBarXML", "");
    call.pid = pid;
    call.args = vec![];
    call.ret = Some(format!(
        "<OutputParameters><Parameters Err='0' FN='{PROD_FN}'{id} Offline='0'/></OutputParameters>"
    ));
    call
}

fn return_of(original: &str) -> String {
    format!(
        "<check fn=\"{PROD_FN}\" operationtype=\"1\" idcancel=\"{original}\">{BREAD}{CASH_12_50}</check>"
    )
}

#[test]
fn a_return_of_a_mirrored_receipt_names_it_by_the_gateways_number() {
    let mut session = opened();
    // The gateway issued GW-1 for a sale of process 4242; then WebCheck told 1C its own number.
    session.receipt_mirrored(4242, "GW-1");
    assert_eq!(
        translate(&status(4242, Some("3040412345")), &config(), &mut session),
        Outcome::Ignored
    );

    let (command, notes) = single_post(receipt(&mut session, &return_of("3040412345")));

    assert_eq!(command["command_type"], "RETURN");
    assert_eq!(command["return_check_number"], "GW-1");
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_return_of_a_receipt_that_was_not_mirrored_goes_without_a_reference_and_says_so() {
    let mut session = opened();
    session.receipt_mirrored(4242, "GW-1");
    translate(&status(4242, Some("3040412345")), &config(), &mut session);

    let (command, notes) = single_post(receipt(&mut session, &return_of("3040499999")));

    assert_eq!(command["return_check_number"], Value::Null);
    assert_eq!(
        notes,
        ["the returned receipt was not mirrored: the return is sent without its reference"]
    );
}

#[test]
fn only_a_return_refers_to_an_original() {
    let mut session = opened();
    session.receipt_mirrored(4242, "GW-1");
    translate(&status(4242, Some("3040412345")), &config(), &mut session);
    // A SALE that happens to carry the attribute: WebCheck reads it for returns only.
    let xml = format!(
        "<check fn=\"{PROD_FN}\" operationtype=\"0\" idcancel=\"3040412345\">{BREAD}{CASH_12_50}</check>"
    );

    let (command, notes) = single_post(receipt(&mut session, &xml));

    assert_eq!(command["return_check_number"], Value::Null);
    assert!(notes.is_empty());
}

#[test]
fn the_two_numbers_are_paired_by_process_and_only_once() {
    let mut session = opened();
    session.receipt_mirrored(4242, "GW-1");

    // Another process's status answer does not pair; nor does an answer without a number.
    translate(&status(9999, Some("WC-OTHER")), &config(), &mut session);
    translate(&status(4242, None), &config(), &mut session);
    assert!(session.fiscal_ids.is_empty());
    assert_eq!(
        session.awaiting_check_id.get(&4242).map(String::as_str),
        Some("GW-1")
    );

    // The right one does — once: a later status answer repeats the number and changes nothing.
    translate(&status(4242, Some("WC-1")), &config(), &mut session);
    translate(&status(4242, Some("WC-1")), &config(), &mut session);
    assert_eq!(session.fiscal_ids, [("WC-1".to_owned(), "GW-1".to_owned())]);
    assert!(session.awaiting_check_id.is_empty());
}

#[test]
fn a_new_receipt_of_the_process_drops_a_number_still_awaited() {
    // GW-1 was issued, but 1C never asked for the status; the process makes another receipt.
    let mut session = opened();
    session.receipt_mirrored(4242, "GW-1");
    let _ = receipt(&mut session, &check(&format!("{BREAD}{CASH_12_50}")));
    assert!(session.awaiting_check_id.is_empty());

    // A status answer now belongs to the NEW receipt — which the runner has not reported as
    // issued — so nothing is paired with the old number.
    translate(&status(4242, Some("WC-2")), &config(), &mut session);
    assert!(session.fiscal_ids.is_empty());
}

#[test]
fn a_test_servers_number_with_an_underscore_is_matched_as_1c_holds_it() {
    // Inside WebCheck's status string an underscore of a fiscal number is written as a
    // backtick (the underscore separates the fields), but the XML 1C receives has it back
    // (`GetParametrToXML`, StringXML.cs:2058) — so 1C holds, and returns, the real number.
    let mut session = opened();
    session.receipt_mirrored(4242, "GW-1");
    translate(&status(4242, Some("Sd_WQQpElRCg")), &config(), &mut session);

    let (command, _) = single_post(receipt(&mut session, &return_of("Sd_WQQpElRCg")));

    assert_eq!(command["return_check_number"], "GW-1");
}

#[test]
fn only_the_latest_pairs_are_kept_and_a_reused_number_means_the_latest_receipt() {
    use prro_webcheck_mirror::translate::FISCAL_IDS_KEPT;
    let mut session = opened();
    for n in 0..=FISCAL_IDS_KEPT {
        session.receipt_mirrored(4242, &format!("GW-{n}"));
        translate(
            &status(4242, Some(&format!("WC-{n}"))),
            &config(),
            &mut session,
        );
    }
    assert_eq!(session.fiscal_ids.len(), FISCAL_IDS_KEPT);
    // The oldest pair is gone, the newest is there.
    let (command, notes) = single_post(receipt(&mut session, &return_of("WC-0")));
    assert_eq!(command["return_check_number"], Value::Null);
    assert_eq!(notes.len(), 1);
    let last = format!("WC-{FISCAL_IDS_KEPT}");
    let (command, _) = single_post(receipt(&mut session, &return_of(&last)));
    assert_eq!(
        command["return_check_number"],
        format!("GW-{FISCAL_IDS_KEPT}")
    );

    // The same WebCheck number seen again (a database restored, a test server reset).
    session.receipt_mirrored(4242, "GW-AGAIN");
    translate(&status(4242, Some(&last)), &config(), &mut session);
    let (command, _) = single_post(receipt(&mut session, &return_of(&last)));
    assert_eq!(command["return_check_number"], "GW-AGAIN");
}

// ---------------------------------------------------------------------------------------------
// A cash advance against a card (видача готівки за ЕПЗ).

const TERMINAL_ATTRS: &str = "pa='M1234567' pb='S1K80ABC' pc='Видача готівки' pd='XXXXXXXXXXXX1234' pe='123456' pf='1.50' psnm='MasterCard' rrn='601234567890'";

fn epz_call(attrs: &str) -> String {
    format!("<InputParameters><Parameters FN='{PROD_FN}' {attrs}/></InputParameters>")
}

/// The receipt WebCheck itself builds from an `EPZtoCash` call — what 1C sends when it makes
/// the document directly.
fn epz_receipt(payments: &str, terminal: &str) -> String {
    format!(
        "<check fn=\"{PROD_FN}\" operationtype=\"-8\"><checkhead><ver>1</ver></checkhead>{terminal}<payments>{payments}</payments><goods><good code='0' name='ОПЕРАЦІЯ З ВИДАЧІ ГОТІВКОВИХ КОШТІВ' sum='500.00' quantity='1' price='500.00' taxrate='2'/></goods></check>"
    )
}

#[test]
fn a_cash_advance_becomes_the_gateways_cash_advance_with_the_card_form_and_the_requisites() {
    let mut session = opened();
    let xml = epz_call(&format!("sum='500.00' paymentid='2' {TERMINAL_ATTRS}"));

    let (command, notes) = single_post(translate(
        &call(7, "EPZtoCash", &xml),
        &config(),
        &mut session,
    ));

    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(command["command_type"], "CASH_ADVANCE_EPZ");
    assert_eq!(command["fiscal_number"], TEST_FN);
    assert_eq!(command["cashier_id"], CASHIER);
    assert_eq!(
        command["payload"],
        serde_json::json!({
            "direction": "SALE",
            "payments": [{
                "type": "CASHLESS_1",
                "amount_kopecks": 50000,
                "acquirer_slip": {
                    "payment_form_index": 2,
                    "merchant_id": "M1234567",
                    "terminal_id": "S1K80ABC",
                    "operation_type": "Видача готівки",
                    "pan": "XXXXXXXXXXXX1234",
                    "approval_code": "123456",
                    "payment_system": "MasterCard",
                    "transaction_code": "601234567890",
                    "fee_kopecks": 150,
                    "cashier_signature_placeholder": false,
                    "cardholder_signature_placeholder": false,
                },
            }],
            "totals": {"sale_kopecks": 0, "return_kopecks": 0},
        })
    );
}

#[test]
fn the_receipt_form_of_a_cash_advance_is_the_same_document() {
    let mut session = opened();
    let by_call = single_post(translate(
        &call(
            7,
            "EPZtoCash",
            &epz_call(&format!("sum='500.00' paymentid='2' {TERMINAL_ATTRS}")),
        ),
        &config(),
        &mut session,
    ))
    .0;
    // The unused payment forms 1C lists at zero are not payments.
    let xml = epz_receipt(
        "<payment id='1' sum='0'/><payment id='2' sum='500.00'/><payment id='3' sum='0.00'/>",
        &format!("<L paymentid='2' sum='500.00' {TERMINAL_ATTRS}/>"),
    );

    let by_receipt = single_post(receipt(&mut session, &xml)).0;

    assert_eq!(by_receipt["command_type"], "CASH_ADVANCE_EPZ");
    assert_eq!(by_receipt["payload"], by_call["payload"]);
}

#[test]
fn a_cash_advance_from_a_form_mapped_by_number_names_that_number() {
    let mut session = opened();
    let mut config = config();
    config.pay_map.insert(5, "FORM:5".to_owned());
    config.pay_map.insert(3, "CASHLESS_3".to_owned());

    let by_number = single_post(translate(
        &call(
            7,
            "EPZtoCash",
            &epz_call(&format!("sum='10' paymentid='5' {TERMINAL_ATTRS}")),
        ),
        &config,
        &mut session,
    ))
    .0;
    let leg = &by_number["payload"]["payments"][0];
    assert_eq!(leg["type"], "FORM");
    assert_eq!(leg["form_index"], 5);
    assert_eq!(leg["amount_kopecks"], 1000);
    assert_eq!(leg["acquirer_slip"]["payment_form_index"], 5);

    // WebCheck's form 3 on the gateway's form 4.
    let remapped = single_post(translate(
        &call(
            8,
            "EPZtoCash",
            &epz_call(&format!("sum='10' paymentid='3' {TERMINAL_ATTRS}")),
        ),
        &config,
        &mut session,
    ))
    .0;
    let leg = &remapped["payload"]["payments"][0];
    assert_eq!(leg["type"], "CASHLESS_3");
    assert!(leg.get("form_index").is_none(), "{leg}");
    assert_eq!(leg["acquirer_slip"]["payment_form_index"], 4);
}

#[test]
fn a_cash_advance_that_cannot_be_made_on_the_gateway_says_why() {
    let mut session = opened();
    let ok = format!("sum='500.00' paymentid='2' {TERMINAL_ATTRS}");
    let cases = [
        (
            "EPZ_ON_CASH_FORM",
            format!("sum='500.00' paymentid='1' {TERMINAL_ATTRS}"),
        ),
        (
            "PAYMENT_FORM_NOT_MAPPED",
            format!("sum='500.00' paymentid='5' {TERMINAL_ATTRS}"),
        ),
        (
            "BAD_PAYMENT",
            format!("sum='500.00' paymentid='card' {TERMINAL_ATTRS}"),
        ),
        ("BAD_PAYMENT", format!("sum='500.00' {TERMINAL_ATTRS}")),
        (
            "NO_AMOUNT",
            format!("sum='0.00' paymentid='2' {TERMINAL_ATTRS}"),
        ),
        (
            "BAD_NUMBER",
            format!("sum='many' paymentid='2' {TERMINAL_ATTRS}"),
        ),
        ("BAD_NUMBER", format!("paymentid='2' {TERMINAL_ATTRS}")),
        (
            "EPZ_NO_TERMINAL_DATA",
            "sum='500.00' paymentid='2'".to_owned(),
        ),
        (
            "EPZ_NO_TERMINAL_DATA",
            "sum='500.00' paymentid='2' pa='' rrn=' ' pf='1.50'".to_owned(),
        ),
        (
            "BAD_NUMBER",
            "sum='500.00' paymentid='2' rrn='601234567890' pf='x'".to_owned(),
        ),
    ];
    for (expected, attrs) in cases {
        assert_eq!(
            code(&translate(
                &call(7, "EPZtoCash", &epz_call(&attrs)),
                &config(),
                &mut session
            )),
            expected,
            "{attrs}"
        );
    }

    // A gateway that is not sent the terminal's requisites cannot make the document at all.
    let mut without_slip = config();
    without_slip.drop_acquirer_slip = true;
    assert_eq!(
        code(&translate(
            &call(8, "EPZtoCash", &epz_call(&ok)),
            &without_slip,
            &mut session
        )),
        "EPZ_NO_TERMINAL_DATA"
    );

    // No shift was seen for the register.
    let mut closed = Session::default();
    assert_eq!(
        code(&translate(
            &call(9, "EPZtoCash", &epz_call(&ok)),
            &config(),
            &mut closed
        )),
        "NO_SHIFT_SEEN"
    );
}

#[test]
fn the_receipt_form_wants_exactly_one_payment_and_the_terminals_requisites() {
    let mut session = opened();
    let terminal = format!("<l {TERMINAL_ATTRS}/>");
    let cases = [
        (
            "EPZ_MALFORMED",
            epz_receipt(
                "<payment id='2' sum='300.00'/><payment id='3' sum='200.00'/>",
                &terminal,
            ),
        ),
        (
            "EPZ_MALFORMED",
            epz_receipt("<payment id='2' sum='0'/>", &terminal),
        ),
        ("EPZ_MALFORMED", epz_receipt("", &terminal)),
        (
            "EPZ_NO_TERMINAL_DATA",
            epz_receipt("<payment id='2' sum='500.00'/>", ""),
        ),
        (
            "EPZ_ON_CASH_FORM",
            epz_receipt("<payment id='1' sum='500.00'/>", &terminal),
        ),
        (
            "BAD_NUMBER",
            epz_receipt("<payment id='2' sum='x'/>", &terminal),
        ),
    ];
    for (expected, xml) in cases {
        assert_eq!(code(&receipt(&mut session, &xml)), expected, "{xml}");
    }
}
