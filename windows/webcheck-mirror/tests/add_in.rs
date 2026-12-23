//! Calls recorded through WebCheck's equipment-driver add-in (`AddIn.Call` lines): each is
//! restated as the `ClassFiscal` call the add-in itself made, taken from the parameters the
//! add-in wrote back, and then translated like any other.
//!
//! All data here is invented.

use prro_webcheck_mirror::spool::{parse_line, SpoolCall};
use prro_webcheck_mirror::translate::{
    add_in_equivalent, translate, Config, Outcome, Session, Step,
};
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";

fn config() -> Config {
    let mut config = Config::new();
    config.fn_map.insert(PROD_FN.to_owned(), TEST_FN.to_owned());
    config
}

/// An add-in call as the tee records it: `args` = method number, the name 1C used, then the
/// parameters; `out` = the parameters after the call.
fn add_in(n: u64, method: u32, input: &[&str], out: &[&str]) -> SpoolCall {
    let mut args = vec![Some(method.to_string()), None];
    args.extend(input.iter().map(|p| Some((*p).to_owned())));
    SpoolCall {
        v: 1,
        ts: "2026-12-07T10:30:15.1230000+02:00".to_owned(),
        pid: 4242,
        n,
        verb: "AddIn.Call".to_owned(),
        args,
        out: Some(out.iter().map(|p| Some((*p).to_owned())).collect()),
        ret: Some("true".to_owned()),
        error: None,
        elapsed_ms: 5,
    }
}

fn converted(attrs: &str) -> String {
    format!("<inputparameters><parameters cashiername='іван' fn='{PROD_FN}' operatorid='{CASHIER}'{attrs}/></inputparameters>")
}

fn open(session: &mut Session) -> Outcome {
    let call = add_in(
        1,
        5,
        &["dev-1", "<InputParameters><Parameters CashierName=\"Іван\" CashierVATIN=\"3123456789\"/></InputParameters>", "", "0", "0"],
        &[PROD_FN, &converted(""), "<OutputParameters/>", "0", "0"],
    );
    translate(&call, &config(), session)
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

fn code(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::NotMirrored { code, .. } => code,
        other => panic!("expected NotMirrored, got {other:?}"),
    }
}

#[test]
fn open_shift_through_the_add_in_becomes_shift_open_under_the_cashiers_tax_number() {
    let mut session = Session::default();

    let command = single_post(open(&mut session));

    assert_eq!(
        command,
        json!({
            "schema_version": "1.0",
            "fiscal_number": TEST_FN,
            "command_type": "SHIFT_OPEN",
            "idempotency_key": "wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:1",
            "cashier_id": CASHIER,
            "department": null,
            "return_check_number": null,
            "payload": {"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}},
        })
    );
    assert_eq!(
        session.cashier_by_fn.get(PROD_FN).map(String::as_str),
        Some(CASHIER)
    );
}

#[test]
fn a_receipt_through_the_add_in_is_the_check_the_add_in_built_not_what_1c_sent() {
    let mut session = Session::default();
    open(&mut session);
    let built = format!(
        "<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"Хліб\" quantity=\"1\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\"/><payments><payment id=\"1\" sum=\"12.50\"/></payments></check>"
    );
    // What 1C sent (parameter 2 before the call) is the driver-format package — never parsed.
    let call = add_in(
        2,
        14,
        &[
            "dev-1",
            "false",
            "<CheckPackage>driver format, not WebCheck's</CheckPackage>",
            "0",
            "0",
            "",
            "",
        ],
        &[
            PROD_FN,
            "false",
            &built,
            "17",
            "3",
            "",
            "https://www.webchek.com.ua/",
        ],
    );

    let command = single_post(translate(&call, &config(), &mut session));

    assert_eq!(command["command_type"], "SELL");
    assert_eq!(command["cashier_id"], CASHIER);
    assert_eq!(
        command["idempotency_key"],
        "wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:2"
    );
    assert_eq!(command["payload"]["goods"][0]["name"], "Хліб");
    assert_eq!(
        command["payload"]["totals"],
        json!({"sale_kopecks": 1250, "return_kopecks": 0})
    );
}

#[test]
fn close_shift_cash_and_x_report_through_the_add_in() {
    let mut session = Session::default();
    open(&mut session);

    // 7 CashInOutcome: the add-in turns the signed amount into sumin / sumout itself.
    let cash_in = add_in(
        3,
        7,
        &["dev-1", "<x/>", "500"],
        &["dev-1", &converted(" sumin='500' paymentid='1'"), "500"],
    );
    let command = single_post(translate(&cash_in, &config(), &mut session));
    assert_eq!(command["command_type"], "SERVICE_IN");
    assert_eq!(command["payload"]["totals"]["sale_kopecks"], 50000);

    // …and on a PC with a comma as the decimal separator it writes "120,5".
    let cash_out = add_in(
        4,
        7,
        &["dev-1", "<x/>", "-120.5"],
        &[
            "dev-1",
            &converted(" sumout='120,5' paymentid='1'"),
            "-120.5",
        ],
    );
    let command = single_post(translate(&cash_out, &config(), &mut session));
    assert_eq!(command["command_type"], "SERVICE_OUT");
    assert_eq!(command["payload"]["totals"]["return_kopecks"], 12050);

    // 18 PrintXReport: no XML at all — the fiscal number is parameter 0.
    let x = add_in(5, 18, &[PROD_FN, ""], &[PROD_FN, ""]);
    let command = single_post(translate(&x, &config(), &mut session));
    assert_eq!(command["command_type"], "X_REPORT");
    assert_eq!(command["fiscal_number"], TEST_FN);
    assert_eq!(command["cashier_id"], CASHIER);

    // 6 CloseShift → Z report; the shift is closed afterwards.
    let z = add_in(
        6,
        6,
        &["dev-1", "<x/>", "", "0", "0"],
        &[PROD_FN, &converted(""), "<OutputParameters/>", "3", "0"],
    );
    let command = single_post(translate(&z, &config(), &mut session));
    assert_eq!(command["command_type"], "Z_REPORT");
    assert_eq!(command["cashier_id"], CASHIER);
    assert_eq!(session, Session::default());
}

#[test]
fn a_cash_advance_through_process_check_is_recognised_and_mirrored_as_one() {
    let mut session = Session::default();
    open(&mut session);
    let advance = format!("<InputParameters><Parameters fn='{PROD_FN}' sum='100' paymentid='2' pc='Видача коштів' pa='1' pb='2'/></InputParameters>");
    let call = add_in(
        2,
        14,
        &["dev-1", "false", "<x/>", "0", "0", "", ""],
        &[PROD_FN, "false", &advance, "1", "1", "", ""],
    );

    assert_eq!(add_in_equivalent(&call).unwrap().verb, "EPZtoCash");

    // The marker is read from `Parameters` only: the same words on another element, or in
    // another attribute, do not make a receipt a cash advance.
    for xml in [
        format!("<InputParameters><Other pc='Видача коштів'/><Parameters fn='{PROD_FN}'/></InputParameters>"),
        format!("<InputParameters><Parameters fn='{PROD_FN}' pa='Видача коштів'/></InputParameters>"),
        "not xml at all".to_owned(),
    ] {
        let call = add_in(3, 14, &["dev-1"], &[PROD_FN, "false", &xml]);
        assert_eq!(add_in_equivalent(&call).unwrap().verb, "FiscalReceipt", "{xml}");
    }
    match translate(&call, &config(), &mut session) {
        Outcome::Mirror { steps, .. } => {
            let [Step::Post(command)] = steps.as_slice() else {
                panic!("one step expected, got {steps:?}")
            };
            assert_eq!(command["command_type"], "CASH_ADVANCE_EPZ");
            let leg = &command["payload"]["payments"][0];
            assert_eq!(leg["type"], "CASHLESS_1");
            assert_eq!(leg["amount_kopecks"], 10000);
            assert_eq!(leg["acquirer_slip"]["payment_form_index"], 2);
            assert_eq!(leg["acquirer_slip"]["operation_type"], "Видача коштів");
        }
        other => panic!("expected a mirrored cash advance, got {other:?}"),
    }
}

#[test]
fn add_in_methods_that_make_no_document_are_ignored() {
    let mut session = Session::default();
    // 0 SetP, 1 GetP, 2 Open, 3 LastErr, 4 Close, 8…13 descriptions and status, 15…17, and a
    // number this version does not have.
    for method in [0, 1, 2, 3, 4, 8, 9, 10, 11, 12, 13, 15, 16, 17, 19, 99] {
        let call = add_in(1, method, &["fn", PROD_FN], &["fn", PROD_FN]);
        assert!(add_in_equivalent(&call).is_none(), "method {method}");
        assert_eq!(
            translate(&call, &config(), &mut session),
            Outcome::Ignored,
            "method {method}"
        );
    }
    let mut set_prop = add_in(1, 5, &[], &[]);
    set_prop.verb = "AddIn.SetProp".to_owned();
    assert_eq!(
        translate(&set_prop, &config(), &mut session),
        Outcome::Ignored
    );
    assert_eq!(session, Session::default());
}

#[test]
fn an_add_in_call_webcheck_refused_or_one_without_its_results_is_not_mirrored() {
    let mut session = Session::default();
    let mut refused = add_in(1, 5, &["dev-1", "<x/>"], &[PROD_FN, &converted("")]);
    refused.ret = Some("false".to_owned());
    assert_eq!(
        code(&translate(&refused, &config(), &mut session)),
        "WEBCHECK_REFUSED"
    );
    assert_eq!(session, Session::default());

    // The add-in threw: the tee records no `out` at all.
    let mut threw = add_in(2, 14, &["dev-1"], &[]);
    threw.out = None;
    threw.ret = None;
    threw.error = Some("System.Runtime.InteropServices.COMException: x".to_owned());
    assert_eq!(
        code(&translate(&threw, &config(), &mut session)),
        "WEBCHECK_REFUSED"
    );

    // Accepted, but the parameter that should carry the XML is not there.
    let short = add_in(3, 5, &["dev-1"], &[PROD_FN]);
    assert_eq!(
        code(&translate(&short, &config(), &mut session)),
        "NO_ARGUMENT"
    );
    // A method number that is not a number is not an add-in call this program knows.
    let mut odd = add_in(4, 5, &[], &[]);
    odd.args[0] = Some("five".to_owned());
    assert_eq!(translate(&odd, &config(), &mut session), Outcome::Ignored);
}

#[test]
fn an_add_in_line_written_by_the_tee_is_read_back_with_its_out_parameters() {
    let line = r#"{"v":1,"ts":"t","pid":1,"n":8,"verb":"AddIn.Call","args":["5","OpenShift","dev-1","<x/>"],"out":["4000000001","<inputparameters><parameters fn='4000000001' operatorid='3123456789'/></inputparameters>",null],"ret":"true","error":null,"elapsed_ms":95}"#;

    let call = parse_line(line).unwrap();

    assert_eq!(call.out.as_ref().unwrap().len(), 3);
    assert_eq!(call.out.as_ref().unwrap()[2], None);
    let equivalent = add_in_equivalent(&call).unwrap();
    assert_eq!(equivalent.verb, "OpenShift");
    assert_eq!(equivalent.identity(), call.identity());
    // A line of the plain COM path has no `out`, and is not an add-in call.
    let plain = parse_line(r#"{"v":1,"ts":"t","pid":1,"n":1,"verb":"OpenShift","args":["<x/>"],"ret":"true","error":null,"elapsed_ms":0}"#).unwrap();
    assert_eq!(plain.out, None);
    assert!(add_in_equivalent(&plain).is_none());
}

/// The add-in class records what it answered from the GATEWAY too (`AddInMode` = `answer`): the
/// same line, the parameters 1C passed left as they came. Those documents exist already - a
/// mirror pointed at such a spool must not make them again.
#[test]
fn a_document_the_gateway_answered_itself_is_not_mirrored_a_second_time() {
    let mut session = Session::default();
    open(&mut session);
    let cashier = "<InputParameters><Parameters CashierName=\"Іван\" CashierVATIN=\"3123456789\"/></InputParameters>";
    let package = "<CheckPackage><Parameters PaymentType=\"1\"/><Positions><FiscalString Name=\"Хліб\" Quantity=\"1\" Price=\"12.50\" Sum=\"12.50\" Tax=\"20\"/></Positions><Payments Cash=\"12.50\"/></CheckPackage>";
    let answered = [
        add_in(
            2,
            5,
            &["d", cashier, "", "0", "0"],
            &[PROD_FN, cashier, "<OutputParameters/>", "7", "Ab"],
        ),
        add_in(3, 7, &["d", cashier, "100"], &["d", cashier, "100"]),
        add_in(
            4,
            14,
            &["d", "false", package, "0", "0", "", ""],
            &[PROD_FN, "false", package, "12", "7", "Cd", ""],
        ),
        add_in(
            5,
            6,
            &["d", cashier, "", "0", "0"],
            &[PROD_FN, cashier, "<OutputParameters/>", "7", "Ef"],
        ),
    ];
    for call in answered {
        match translate(&call, &config(), &mut session) {
            Outcome::Mirror { .. } => panic!("call {} would be sent again", call.n),
            Outcome::NotMirrored { .. } | Outcome::Ignored => {}
        }
    }
}

#[test]
fn a_line_with_the_windows_session_of_1c_is_read_as_the_one_without_it() {
    let line = r#"{"v":1,"ts":"t","pid":1,"n":1,"verb":"OpenShift","args":["<x/>"],"ret":"true","error":null,"elapsed_ms":0"#;
    let with = parse_line(&format!("{line},\"ts_session\":3}}")).unwrap();
    assert_eq!(with, parse_line(&format!("{line}}}")).unwrap());
}

// ── a return through the add-in names its original by the gateway's number ───────────────────

/// A receipt through the add-in, as recorded: WebCheck's fiscal number of it in parameter 5.
fn receipt_call(n: u64, check_attrs: &str, webcheck_number: &str) -> SpoolCall {
    let built = format!(
        "<check fn=\"{PROD_FN}\" {check_attrs}><good code=\"42\" name=\"Хліб\" quantity=\"1\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\"/><payments><payment id=\"1\" sum=\"12.50\"/></payments></check>"
    );
    add_in(
        n,
        14,
        &["dev-1", "false", "<CheckPackage/>", "0", "0", "", ""],
        &[
            PROD_FN,
            "false",
            &built,
            "17",
            "3",
            webcheck_number,
            "https://www.webchek.com.ua/",
        ],
    )
}

#[test]
fn the_add_in_hands_webchecks_number_back_in_the_call_so_the_pair_is_made_at_once() {
    let mut session = Session::default();
    open(&mut session);
    let sale = receipt_call(2, "operationtype=\"0\"", "3040412345");
    single_post(translate(&sale, &config(), &mut session));

    // What the runner does once the gateway has issued the sale as GW-1.
    session.receipt_issued(&sale, "GW-1");
    assert_eq!(
        session.fiscal_ids,
        [("3040412345".to_owned(), "GW-1".to_owned())]
    );
    assert!(
        session.awaiting_check_id.is_empty(),
        "nothing waits for a status answer"
    );

    let refund = receipt_call(
        3,
        "operationtype=\"1\" idcancel=\"3040412345\"",
        "3040412399",
    );
    let command = single_post(translate(&refund, &config(), &mut session));

    assert_eq!(command["command_type"], "RETURN");
    assert_eq!(command["return_check_number"], "GW-1");
}

#[test]
fn an_add_in_receipt_without_a_number_or_another_add_in_method_pairs_nothing() {
    let mut session = Session::default();
    open(&mut session);

    // WebCheck left parameter 5 empty.
    session.receipt_issued(&receipt_call(2, "operationtype=\"0\"", " "), "GW-1");
    // A shift open (method 5) is not a receipt, whatever its parameter 5 holds.
    let shift = add_in(
        3,
        5,
        &["dev-1", "", "", "0", "0", ""],
        &[
            PROD_FN,
            &converted(""),
            "<OutputParameters/>",
            "0",
            "0",
            "3040412345",
        ],
    );
    session.receipt_issued(&shift, "GW-2");

    assert!(session.fiscal_ids.is_empty());
    assert!(session.awaiting_check_id.is_empty());
}

#[test]
fn a_receipt_through_the_com_object_waits_for_the_status_answer_instead() {
    let mut session = Session::default();
    let direct = SpoolCall {
        verb: "FiscalReceipt".to_owned(),
        ..receipt_call(2, "operationtype=\"0\"", "3040412345")
    };

    session.receipt_issued(&direct, "GW-1");

    assert!(session.fiscal_ids.is_empty());
    assert_eq!(
        session.awaiting_check_id.get(&4242).map(String::as_str),
        Some("GW-1")
    );
}
