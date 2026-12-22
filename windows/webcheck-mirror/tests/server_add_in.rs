//! The equipment-driver add-in of WebCheck's server variant (`AddIn.Server.Call` lines) and 1C's
//! check package, which that entrance takes as it is. The formats are those of the interface of
//! WebCheck's server entrance; no real recording of it has been seen yet.
//!
//! All data is invented.

use prro_webcheck_mirror::server::{check_document, read, AdvanceForms, Read};
use prro_webcheck_mirror::spool::SpoolCall;
use prro_webcheck_mirror::translate::{label, translate, Config, Outcome, Session, Step};
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";

fn config() -> Config {
    let mut config = Config::new();
    config.fn_map.insert(PROD_FN.to_owned(), TEST_FN.to_owned());
    config
}

fn opened() -> Session {
    let mut session = Session::default();
    session
        .cashier_by_fn
        .insert(PROD_FN.to_owned(), CASHIER.to_owned());
    session
}

/// A call as the tee records it: `args` = method number, the name 1C used (`""` = none), the
/// parameters; `out` = the parameters after the call.
fn add_in(method: &str, name: &str, input: &[&str], out: &[&str]) -> SpoolCall {
    let mut args = vec![
        Some(method.to_owned()),
        (!name.is_empty()).then(|| name.to_owned()),
    ];
    args.extend(input.iter().map(|p| Some((*p).to_owned())));
    SpoolCall {
        v: 1,
        ts: "2026-12-07T10:30:15.1230000+02:00".to_owned(),
        pid: 4242,
        n: 7,
        verb: "AddIn.Server.Call".to_owned(),
        args,
        out: Some(out.iter().map(|p| Some((*p).to_owned())).collect()),
        ret: Some("true".to_owned()),
        error: None,
        elapsed_ms: 5,
    }
}

/// What the add-in leaves in parameter 1: everything in lower case, `'` for `"`.
fn converted(attrs: &str) -> String {
    format!("<inputparameters><parameters cashiername='іван' {attrs}/></inputparameters>")
}

const DRIVER_XML: &str = "<InputParameters><Parameters CashierName=\"Іван\" CashierVATIN=\"3123456789\"/></InputParameters>";

/// `ProcessCheck`: the check package before the call and, unchanged, after it.
fn process_check(package: &str) -> SpoolCall {
    let input = [PROD_FN, "false", package, "0", "0", "", ""];
    let out = [PROD_FN, "false", package, "1", "1", "3040412345", ""];
    add_in("14", "ProcessCheck", &input, &out)
}

fn package(payment_type: &str, lines: &str, payments: &str) -> String {
    format!("<?xml version=\"1.0\"?><CheckPackage><Parameters CashierName=\"Іван\" CashierVATIN=\"{CASHIER}\" PaymentType=\"{payment_type}\"/><Positions>{lines}</Positions><Payments {payments}/></CheckPackage>")
}

/// One line of 12.50 with this `Tax`.
fn bread(tax: &str) -> String {
    format!("<FiscalString Name=\"Хліб\" Quantity=\"1\" Price=\"12.50\" SumWithDiscount=\"12.50\" Tax=\"{tax}\"/>")
}

fn go(call: &SpoolCall) -> Outcome {
    translate(call, &config(), &mut opened())
}

fn single_post(outcome: Outcome) -> Value {
    match outcome {
        Outcome::Mirror { mut steps, .. } if steps.len() == 1 => match steps.remove(0) {
            Step::Post(command) => command,
            other @ Step::ServiceOutAllCash { .. } => panic!("not a POST: {other:?}"),
        },
        other => panic!("expected one POST, got {other:?}"),
    }
}

fn not_mirrored(outcome: Outcome) -> (&'static str, String) {
    match outcome {
        Outcome::NotMirrored { code, detail } => (code, detail),
        other => panic!("expected NotMirrored, got {other:?}"),
    }
}

// ── the methods ─────────────────────────────────────────────────────────────────────────────

#[test]
fn a_shift_is_opened_and_closed_by_the_document_the_add_in_left_in_parameter_1() {
    let mut session = Session::default();
    let document = converted(&format!("fn='{PROD_FN}' operatorid='{CASHIER}'"));
    let input = [PROD_FN, DRIVER_XML, "", "0", "0"];
    let out = [PROD_FN, document.as_str(), "", "0", "3040412340"];

    let open = add_in("5", "OpenShift", &input, &out);
    let command = single_post(translate(&open, &config(), &mut session));
    assert_eq!(command["command_type"], "SHIFT_OPEN");
    assert_eq!(command["fiscal_number"], TEST_FN);
    assert_eq!(command["cashier_id"], CASHIER);
    assert_eq!(session, opened());
    assert_eq!(label(&open), "OpenShift (server add-in)");

    // Looked up by the Russian name, or by none: the number decides.
    for name in ["ЗакрытьСмену", "closeshift", ""] {
        let mut session = opened();
        let close = add_in("6", name, &input, &out);
        let command = single_post(translate(&close, &config(), &mut session));
        assert_eq!(command["command_type"], "Z_REPORT", "{name}");
        assert_eq!(command["cashier_id"], CASHIER);
        assert!(session.cashier_by_fn.is_empty());
        assert_eq!(label(&close), "ReportZ (server add-in)");
    }
}

#[test]
fn cash_in_and_out_go_by_the_document_and_an_amount_of_zero_is_not_sent() {
    let cash = |amount: &str, attrs: &str| {
        let document = converted(attrs);
        add_in(
            "7",
            "CashInOutcome",
            &[PROD_FN, DRIVER_XML, amount],
            &[PROD_FN, &document, amount],
        )
    };
    let tail = format!("paymentid='1' fn='{PROD_FN}' operatorid='{CASHIER}'");
    let money_in = single_post(go(&cash("150.5", &format!("sumin='150.5' {tail}"))));
    assert_eq!(money_in["command_type"], "SERVICE_IN");
    assert_eq!(
        money_in["payload"]["totals"],
        json!({"sale_kopecks": 15050, "return_kopecks": 0})
    );
    let money_out = single_post(go(&cash("-20", &format!("sumout='20' {tail}"))));
    assert_eq!(money_out["command_type"], "SERVICE_OUT");
    assert_eq!(
        money_out["payload"]["totals"],
        json!({"sale_kopecks": 0, "return_kopecks": 2000})
    );
    for zero in ["0", "0.00", "-0,0", ""] {
        let (code, detail) = not_mirrored(go(&cash(zero, "cashiervatin='3123456789'")));
        assert_eq!(code, "SERVER_FORMAT_UNKNOWN", "{zero:?}");
        assert!(detail.starts_with("NO_AMOUNT: "), "{detail}");
    }
}

#[test]
fn an_x_report_is_of_the_register_in_parameter_0_and_a_refused_one_is_not_sent() {
    let report = add_in("18", "PrintXReport", &[PROD_FN, ""], &[PROD_FN, ""]);
    let command = single_post(go(&report));
    assert_eq!(command["command_type"], "X_REPORT");
    assert_eq!(command["fiscal_number"], TEST_FN);
    // Another register than the add-in's current one: the add-in answers `false`, does nothing.
    let mut wrong = add_in(
        "18",
        "PrintXReport",
        &["4000000009", ""],
        &["4000000009", ""],
    );
    wrong.ret = Some("false".to_owned());
    assert_eq!(not_mirrored(go(&wrong)).0, "WEBCHECK_REFUSED");
}

#[test]
fn the_other_methods_make_no_document_and_an_unknown_one_is_said_without_its_parameters() {
    for method in [0, 1, 2, 3, 4, 8, 9, 10, 11, 12, 13, 15, 16, 17] {
        let call = add_in(&method.to_string(), "", &["a", "b"], &["a", "b"]);
        assert_eq!(go(&call), Outcome::Ignored, "{method}");
        assert_eq!(label(&call), "AddIn.Server.Call");
    }
    let mut property = add_in("1", "", &["x"], &["x"]);
    property.verb = "AddIn.Server.SetProp".to_owned();
    assert_eq!(go(&property), Outcome::Ignored);

    // A number past the last, none, or one whose recorded name is another method's.
    for (number, name) in [
        ("19", "ProcessCheck"),
        ("-1", ""),
        ("", ""),
        ("0", "ProcessCheck"),
        ("5", "CloseShift"),
        ("14", "SetParameter"),
    ] {
        let call = add_in(
            number,
            name,
            &["keypass", "topsecret"],
            &["keypass", "topsecret"],
        );
        let (code, detail) = not_mirrored(go(&call));
        assert_eq!(code, "SERVER_ADDIN_METHOD_UNKNOWN", "{number} {name}");
        assert!(!detail.contains("topsecret"), "{detail}");
    }
}

// ── the check package ───────────────────────────────────────────────────────────────────────

#[test]
fn a_receipt_is_built_from_the_check_package_1c_gave() {
    let lines = "<FiscalString Name=\"Сир &quot;Гауда&quot; &amp; Ко\" Quantity=\"2\" PriceWithDiscount=\"45\" Price=\"50\" SumWithDiscount=\"90\" DiscountSum=\"10\" Tax=\"none\" UKTZED=\"0406\" Barcode=\"4820000000017\" ExciseStamp=\"ABCD123456\"/><TextString Text=\"x\"/>";
    let call = process_check(&package(
        "1",
        lines,
        "Cash=\"50\" ElectronicPayment=\"40\" Credit=\"0\" AdvancePayment=\"0\"",
    ));

    assert_eq!(label(&call), "FiscalReceipt (server add-in)");
    assert_eq!(
        single_post(go(&call)),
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
                "goods": [{
                    "name": "Сир \"Гауда\" & Ко",
                    "uktzed": "0406",
                    "quantity_milli": 2000,
                    "price_kopecks": 5000,
                    "tax_group_1": 9,
                    "tax_group_2": 0,
                    "article_code": 0,
                    "discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 1000},
                    "excise_stamps": ["ABCD123456"],
                    "barcode": "4820000000017",
                }],
                "payments": [
                    {"type": "CASH", "amount_kopecks": 5000},
                    {"type": "CASHLESS_1", "amount_kopecks": 4000},
                ],
                "totals": {"sale_kopecks": 9000, "return_kopecks": 0},
            },
        })
    );
}

#[test]
fn the_payment_type_is_the_kind_of_receipt() {
    let of = |payment_type: &str| {
        go(&process_check(&package(
            payment_type,
            &bread("none"),
            "Cash=\"12.50\"",
        )))
    };
    for (payment_type, command) in [("0", "SELL"), ("1", "SELL"), ("2", "RETURN")] {
        assert_eq!(
            single_post(of(payment_type))["command_type"],
            command,
            "{payment_type}"
        );
    }
    for (payment_type, stumbled) in [
        ("3", "OPERATION_TYPE_UNKNOWN: 2"),
        ("", "UNEXPECTED_ROOT: a check package without"),
        ("sale", "UNEXPECTED_ROOT: a check package without"),
    ] {
        let (code, detail) = not_mirrored(of(payment_type));
        assert_eq!(code, "SERVER_FORMAT_UNKNOWN", "{payment_type}");
        assert!(detail.starts_with(stumbled), "{detail}");
    }
    let (code, detail) = not_mirrored(go(&process_check("<CheckPackage>")));
    assert_eq!(code, "SERVER_FORMAT_UNKNOWN");
    assert!(detail.starts_with("XML_NOT_WELL_FORMED: "), "{detail}");
}

#[test]
fn a_line_without_a_price_has_its_sum_and_discount_over_its_quantity() {
    let price = |line: &str| go(&process_check(&package("1", line, "Cash=\"1\"")));
    let line = |attrs: &str| format!("<FiscalString Name=\"Хліб\" Tax=\"none\" {attrs}/>");
    for (attrs, kopecks, quantity) in [
        (
            "Quantity=\"2\" SumWithDiscount=\"90\" DiscountSum=\"10\"",
            5000,
            2000,
        ),
        (
            "Quantity=\"2\" Price=\"0\" SumWithDiscount=\"90\"",
            4500,
            2000,
        ),
        ("Price=\"-1\" SumWithDiscount=\"90.05\"", 9005, 1000),
        (
            "Quantity=\"0.5\" SumWithDiscount=\"10\" DiscountSum=\"-1\"",
            1800,
            500,
        ),
    ] {
        let command = single_post(price(&line(attrs)));
        let good = &command["payload"]["goods"][0];
        assert_eq!(good["price_kopecks"], kopecks, "{attrs}");
        assert_eq!(good["quantity_milli"], quantity, "{attrs}");
    }
    // Not whole kopecks: which way it would be rounded is not guessed.
    let thirds = line("Quantity=\"3\" SumWithDiscount=\"10\"");
    assert_eq!(not_mirrored(price(&thirds)).0, "TOO_PRECISE");
    for bad in [
        "Quantity=\"0\" SumWithDiscount=\"10\"",
        "Quantity=\"1\"",
        "SumWithDiscount=\"x\"",
    ] {
        let (code, detail) = not_mirrored(price(&line(bad)));
        assert_eq!(code, "SERVER_FORMAT_UNKNOWN", "{bad}");
        assert!(detail.starts_with("BAD_NUMBER: "), "{bad}: {detail}");
    }
}

#[test]
fn every_spelling_of_the_tax_is_a_letter_and_a_rate_webcheck_does_not_have_is_not_guessed() {
    let of = |tax: &str| go(&process_check(&package("1", &bread(tax), "Cash=\"12.50\"")));
    for (tax, group) in [
        // A VAT rate, by WebCheck's own table — not its group number (7 is not ДБ).
        ("20", 1),
        ("0", 2),
        (" 7 ", 3),
        ("14", 11),
        ("none", 9),
        ("NONE", 9),
        ("20/5", 4),
        ("0/5", 5),
        ("20/75", 6),
        ("а", 1),
        ("Б", 2),
        ("га", 4),
    ] {
        assert_eq!(
            single_post(of(tax))["payload"]["goods"][0]["tax_group_1"],
            group,
            "{tax}"
        );
    }
    // Compared as text; and `5` must not be taken for WebCheck's group number 5.
    for rate in ["5", "20.00", "20,0", "7,5", "1"] {
        assert_eq!(
            not_mirrored(of(rate)).0,
            "SERVER_TAX_RATE_UNMAPPED",
            "{rate}"
        );
    }
    // ДБ, which WebCheck itself refuses; nothing; nonsense.
    for unknown in ["0/75", "", "vat"] {
        let (code, detail) = not_mirrored(of(unknown));
        assert_eq!(code, "SERVER_FORMAT_UNKNOWN", "{unknown}");
        assert!(detail.starts_with("TAX_GROUP_UNKNOWN: "), "{detail}");
    }
}

#[test]
fn numbered_payments_are_taken_alone_and_the_named_ones_only_without_them() {
    let of = |payments: &str| go(&process_check(&package("1", &bread("none"), payments)));
    let rows = |payments: &str| single_post(of(payments))["payload"]["payments"].clone();
    let cash = json!({"type": "CASH", "amount_kopecks": 1000});
    let card = json!({"type": "CASHLESS_1", "amount_kopecks": 250});

    // `payN` is form N; the named ones — an advance included — are then not looked at.
    assert_eq!(
        rows("pay2=\"2.50\" pay0=\"10\" pay3=\"0\" smb=\"20\" cash=\"99\" AdvancePayment=\"5\""),
        json!([cash, card])
    );
    assert_eq!(rows("pay2=\"2.50\" Cash=\"10\""), json!([card]));
    // `pay0` and `pay1` are both form 1: alone, or summed into one payment.
    assert_eq!(rows("pay1=\"10\""), json!([cash]));
    assert_eq!(rows("pay0=\"2.50\" pay1=\"7,5\""), json!([cash]));
    assert_eq!(
        not_mirrored(of("pay0=\"1\" pay1=\"0.005\"")).0,
        "TOO_PRECISE"
    );
    // All numbered ones are zero: the named ones.
    assert_eq!(
        rows("pay0=\"0\" pay1=\"0.00\" Cash=\"10\" ElectronicPayment=\"2.50\" Credit=\"1\""),
        json!([cash, card, {"type": "CASHLESS_2", "amount_kopecks": 100}])
    );
    assert_eq!(
        not_mirrored(of("pay19=\"12.50\"")),
        ("PAYMENT_FORM_NOT_MAPPED", "payment form 19".to_owned())
    );
}

#[test]
fn an_advance_payment_is_form_4_unless_the_register_has_another() {
    let paid = |config: &Config| {
        let payments = "Cash=\"10\" ElectronicPayment=\"0\" AdvancePayment=\"2.50\"";
        let call = process_check(&package("1", &bread("none"), payments));
        let command = single_post(translate(&call, config, &mut opened()));
        command["payload"]["payments"].clone()
    };
    let cash = json!({"type": "CASH", "amount_kopecks": 1000});
    let certificate = json!([cash, {"type": "CASHLESS_3", "amount_kopecks": 250}]);
    assert_eq!(paid(&config()), certificate);

    let mut other = config();
    other.pay_map.insert(5, "FORM:5".to_owned());
    other.advance_forms.insert("4000000009".to_owned(), 5);
    assert_eq!(paid(&other), certificate, "another register's setting");
    other.advance_forms.insert(PROD_FN.to_owned(), 5);
    assert_eq!(
        paid(&other),
        json!([cash, {"type": "FORM", "form_index": 5, "amount_kopecks": 250}])
    );

    // A zero advance is no payment.
    let payments = "Cash=\"12.50\" AdvancePayment=\"0.00\"";
    let none = process_check(&package("1", &bread("none"), payments));
    let command = single_post(go(&none));
    assert_eq!(
        command["payload"]["payments"],
        json!([{"type": "CASH", "amount_kopecks": 1250}])
    );
}

#[test]
fn the_advance_form_is_a_register_and_a_number_from_2() {
    for value in ["=5", "4000000001=", "4000000001=x", "4000000001=1"] {
        let refused = std::process::Command::new(env!("CARGO_BIN_EXE_prro-webcheck-mirror"))
            .args(["run", "--advance-form", value])
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(2));
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            format!("--advance-form {value}: expected PRODFN=ID, the id a number from 2\n")
        );
    }
}

#[test]
fn the_built_document_carries_the_rest_of_the_package() {
    let source = "<CheckPackage><Parameters PaymentType='1' UUID='u-1'/><FiscalString Name='A' SumWithDiscount='1' Price='1' Tax='а' Avans='0' AvansM='z'/><Payments pay0='1' smb='5'/><L PA='M1' rrn='77'/><L PA='M2'/></CheckPackage>";
    assert_eq!(
        check_document(source, Some(PROD_FN), &AdvanceForms::new())
            .unwrap()
            .unwrap(),
        format!("<Check FN=\"{PROD_FN}\" OperationType=\"0\" uuid=\"u-1\"><Goods><Good Code=\"000\" Name=\"A\" Quantity=\"1\" Sum=\"1\" Price=\"1\" TaxRate=\"А\" Avans=\"0\" AvansM=\"z\"/></Goods><Payments><Payment ID=\"1\" Sum=\"1\" SMB=\"5\"/></Payments><l PA='M1' rrn='77'/></Check>")
    );
    // What is no check package is handed on as it is.
    for other in ["<check fn='1'/>", "4000000001", ""] {
        let read = check_document(other, Some(PROD_FN), &AdvanceForms::new());
        assert_eq!(read, Ok(None));
    }
}

#[test]
fn the_terminals_requisites_and_an_advance_line_are_treated_as_in_any_receipt() {
    let with_slip = package("1", &bread("none"), "ElectronicPayment=\"12.50\"").replace(
        "</CheckPackage>",
        "<l pa=\"M1\" pb=\"T1\" pd=\"XXXX1234\" rrn=\"601234567890\"/></CheckPackage>",
    );
    let command = single_post(go(&process_check(&with_slip)));
    let slip = &command["payload"]["payments"][0]["acquirer_slip"];
    assert_eq!(slip["merchant_id"], "M1");
    assert_eq!(slip["transaction_code"], "601234567890");

    let advance = bread("none").replace("/>", " Avans=\"5\"/>");
    let outcome = go(&process_check(&package("1", &advance, "Cash=\"12.50\"")));
    assert_eq!(not_mirrored(outcome).0, "ADVANCE_LINE_NOT_MAPPED");
}

#[test]
fn a_check_package_through_the_com_class_is_converted_under_the_register_it_names() {
    let named = package("1", &bread("none"), "Cash=\"12.50\"");
    let com = |argument: String| SpoolCall {
        verb: "Server.FiscalReceipt".to_owned(),
        args: vec![Some(argument)],
        out: None,
        ..process_check("")
    };
    for (from, to) in [
        ("<CheckPackage>", format!("<CheckPackage FN=\"{PROD_FN}\">")),
        ("<Parameters ", format!("<Parameters fn=\"{PROD_FN}\" ")),
        (
            "<Positions>",
            format!("<Check fn=\"{PROD_FN}\"/><Positions>"),
        ),
    ] {
        let command = single_post(go(&com(named.replace(from, &to))));
        assert_eq!(command["command_type"], "SELL", "{to}");
        assert_eq!(command["fiscal_number"], TEST_FN);
    }
    let (code, detail) = not_mirrored(go(&com(named)));
    assert_eq!(code, "SERVER_FORMAT_UNKNOWN");
    assert!(detail.starts_with("MISSING_FN: "), "{detail}");
}

#[test]
fn refused_and_unmapped_come_before_what_could_not_be_read() {
    let unreadable = package("1", &bread("5"), "Cash=\"12.50\"");
    let mut refused = process_check(&unreadable);
    refused.ret = Some("false".to_owned());
    assert_eq!(not_mirrored(go(&refused)).0, "WEBCHECK_REFUSED");

    let mut other = process_check(&unreadable);
    other.args[2] = Some("4000999999".to_owned());
    assert_eq!(
        not_mirrored(go(&other)),
        ("FN_NOT_MAPPED", "4000999999".to_owned())
    );
    // No register at all.
    other.args[2] = None;
    let (code, detail) = not_mirrored(go(&other));
    assert_eq!(code, "SERVER_FORMAT_UNKNOWN");
    assert!(detail.starts_with("MISSING_FN: "), "{detail}");
}

#[test]
fn a_call_that_is_not_the_second_entrances_is_none_of_its() {
    for verb in ["FiscalReceipt", "AddIn.Call", "StatusBarXML"] {
        let mut call = process_check("");
        call.verb = verb.to_owned();
        assert_eq!(read(&call), Read::NotServer, "{verb}");
    }
}
