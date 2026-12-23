//! The answering entrance's pure half: the table of methods, the reply of each one, and the
//! command a call becomes. Every register, person and sum here is invented.

use prro_webcheck_mirror::answer::{
    plan, reply, same_document, Asked, Document, Fault, GatewayAnswer, Reply, Seen, SessionView,
    Status, METHODS,
};
use prro_webcheck_mirror::build_info;
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const FN: &str = "4000000001";
const GW_FN: &str = "4000000002";
const CASHIER: &str = "3123456789";

fn session() -> SessionView {
    SessionView {
        register: Some(FN.to_owned()),
        last_error: None,
    }
}

fn status(shift_state: &str) -> Status {
    Status {
        node_mode: "ONLINE".to_owned(),
        shift_state: shift_state.to_owned(),
        next_local_number: 43,
        next_z_report_number: 7,
        offline_backlog: 3,
    }
}

fn with_status(shift_state: &str) -> Seen {
    Seen {
        status: Some(status(shift_state)),
        ..Seen::default()
    }
}

fn issued(shift_state: &str) -> Seen {
    Seen {
        answer: GatewayAnswer::Issued(Document {
            document_id: "0a1b".to_owned(),
            fiscal_id: "F-1".to_owned(),
            check_link: "https://example.test/c?id=F-1".to_owned(),
            receipts: 5,
            z_number: Some(7),
        }),
        status: Some(status(shift_state)),
        width: None,
    }
}

fn refused() -> Seen {
    Seen {
        answer: GatewayAnswer::Refused(Fault::of_gateway("NO_OPEN_SHIFT", "зміну не відкрито")),
        ..Seen::default()
    }
}

/// As 1C passes them: `count` parameters, marked so an untouched one is seen.
fn came(count: usize) -> Vec<Value> {
    (0..count).map(|i| json!(format!("in{i}"))).collect()
}

fn answered(method: u32, seen: &Seen) -> Reply {
    let params = came(METHODS[method as usize].params);
    let reply = reply(method, &params, &session(), seen);
    assert_eq!(reply.params.len(), params.len());
    reply
}

fn accepted(method: u32, seen: &Seen) -> Vec<Value> {
    let reply = answered(method, seen);
    assert_eq!((&reply.ret, &reply.error), (&json!(true), &None));
    reply.params
}

fn refusal(method: u32, seen: &Seen) -> Fault {
    let reply = answered(method, seen);
    assert_eq!(reply.ret, json!(false));
    reply.error.unwrap()
}

#[test]
fn the_table_of_methods_is_the_fixture_the_add_in_class_is_compared_with_too() {
    let rows: Vec<String> = include_str!("fixtures/addin_methods.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    let ours: Vec<String> = METHODS
        .iter()
        .map(|m| format!("{}\t{}\t{}\t{}", m.number, m.english, m.russian, m.params))
        .collect();
    assert_eq!(ours, rows);
}

#[test]
fn settings_and_descriptions_need_no_gateway() {
    let nothing = Seen::default();
    let set = |name: &str| reply(0, &[json!(name), json!("x")], &session(), &nothing);
    for known in ["fn", "ФН", " Fn ", "KeyPass", "keypath"] {
        assert_eq!(set(known).ret, json!(true), "{known}");
        assert_eq!(set(known).params, [json!(known), json!("x")]);
    }
    assert_eq!(set("Color").ret, json!(false));
    assert_eq!(set("Color").error.unwrap().code, 1);

    assert_eq!(
        accepted(1, &nothing),
        [json!("<Settings><Page Caption='Параметри'><Group Caption='Параметри підключення'><Parameter Name='FN' Caption='ФН' TypeValue='String'/></Group></Page></Settings>")]
    );
    assert_eq!(accepted(4, &nothing), [json!(FN)]);
    let described = accepted(8, &nothing);
    assert_eq!(
        described[2..6],
        [json!("ККТ"), json!(2005), json!(false), json!(false)]
    );
    assert!(described[1].as_str().unwrap().contains(build_info::VERSION));
    assert!(!described.iter().any(|p| p
        .as_str()
        .is_some_and(|p| p.to_lowercase().contains("webcheck"))));
    assert_eq!(
        accepted(9, &nothing),
        [json!(
            "<?xml version='1.0' encoding='UTF-8' ?><Actions></Actions>"
        )]
    );
    assert_eq!(answered(10, &nothing).ret, json!(build_info::VERSION));
    assert_eq!(
        accepted(12, &nothing),
        [json!(FN), json!("<?xml version='1.0' encoding='UTF-8'?><OutputParameters><Parameters KKTSerialNumber='0' Fiscal='True' FNSerialNumber='0' /></OutputParameters>")]
    );
    let no_action = refusal(15, &nothing);
    assert_eq!(
        (no_action.code, no_action.text.as_str()),
        (23, "Такої дії немає")
    );
    assert!(refusal(16, &nothing).text.contains("PRINTING_OFF"));
    assert!(reply(19, &[], &session(), &nothing).error.is_some());
}

#[test]
fn the_last_error_is_told_as_its_number_and_text() {
    let mut session = session();
    let none = reply(3, &came(1), &session, &Seen::default());
    assert_eq!((none.ret, none.params), (json!(0), vec![json!("")]));
    session.last_error = Some(Fault::new(8, "зміну не відкрито (NO_OPEN_SHIFT)"));
    let last = reply(3, &came(1), &session, &Seen::default());
    assert_eq!(last.ret, json!(8));
    assert_eq!(last.params, [json!("зміну не відкрито (NO_OPEN_SHIFT)")]);
    assert_eq!(last.error, None);
}

#[test]
fn the_reads_are_answered_from_the_status() {
    let open = with_status("OPENED");
    assert_eq!(accepted(2, &open), [json!(FN)]);
    assert_eq!(
        accepted(11, &open),
        [
            json!("Ok"),
            json!("ФН 4000000001, режим ONLINE, зміна OPENED")
        ]
    );
    let backlog = "<?xml version='1.0' encoding='UTF-8'?><StatusParameters><Parameters BacklogDocumentsCounter='3' /></StatusParameters>";
    assert_eq!(
        accepted(13, &open),
        [json!(FN), json!(42), json!(7), json!(2), json!(backlog)]
    );
    assert_eq!(
        accepted(13, &with_status("OPENED_LOCAL_PENDING_DRAIN"))[2..4],
        [json!(7), json!(2)]
    );
    for closed in ["CLOSED", "CREATED", "CLOSING_LOCAL_PENDING_DRAIN"] {
        let closed = accepted(13, &with_status(closed));
        assert_eq!(closed[2..4], [json!(0), json!(1)]);
    }

    let silent = Seen {
        answer: GatewayAnswer::Refused(Fault::no_answer()),
        ..Seen::default()
    };
    for method in [2, 11, 13] {
        assert_eq!(refusal(method, &silent).code, 4);
    }
    assert_eq!(answered(11, &silent).params[0], json!("Шлюз не відповідає"));

    let wide = Seen {
        width: Some(48),
        ..Seen::default()
    };
    assert_eq!(accepted(17, &wide), [json!(FN), json!(48)]);
    assert_eq!(accepted(17, &silent), [json!(FN), json!(32)]);
}

#[test]
fn an_issued_document_fills_the_parameters_its_method_hands_back() {
    assert_eq!(
        accepted(5, &issued("OPENED")),
        [
            json!(FN),
            json!("in1"),
            json!("<OutputParameters><Parameters UrgentReplacementFN='false' MemoryOverflowFN='false' ResourcesExhaustionFN='false' OFDtimeout='false' /></OutputParameters>"),
            json!(7),
            json!("F-1"),
        ]
    );
    assert_eq!(
        accepted(6, &issued("CLOSED")),
        [
            json!(FN),
            json!("in1"),
            json!("<?xml version='1.0' encoding='UTF-8'?><OutputParameters><Parameters NumberOfChecks='5' NumberOfDocuments='0' BacklogDocumentsCounter='3' /></OutputParameters>"),
            json!(7),
            json!("F-1"),
        ]
    );
    assert_eq!(accepted(7, &issued("OPENED")), came(3));
    assert_eq!(
        accepted(14, &issued("OPENED")),
        [
            json!(FN),
            json!(false),
            json!("in2"),
            json!(42),
            json!(7),
            json!("F-1"),
            json!("https://example.test/c?id=F-1"),
        ]
    );
    assert_eq!(accepted(18, &issued("OPENED")), came(2));

    // A Z whose figures did not come, a status that did not: the nearest honest numbers.
    let bare = Seen {
        answer: GatewayAnswer::Issued(Document::default()),
        status: Some(Status {
            next_z_report_number: 8,
            ..status("CLOSED")
        }),
        width: None,
    };
    let closed = accepted(6, &bare);
    assert!(closed[2].as_str().unwrap().contains("NumberOfChecks='0'"));
    assert_eq!(closed[3], json!(7));
    let blind = Seen {
        status: None,
        ..issued("OPENED")
    };
    assert_eq!(accepted(14, &blind)[3..5], [json!(0), json!(0)]);
}

#[test]
fn a_refused_document_is_false_with_the_gateways_words_and_the_parameters_as_they_came() {
    for method in [5, 6, 7, 14, 18] {
        let fault = refusal(method, &refused());
        assert_eq!(fault.code, 8);
        assert_eq!(fault.text, "зміну не відкрито (NO_OPEN_SHIFT)");
        let count = METHODS[method as usize].params;
        assert_eq!(answered(method, &refused()).params, came(count));
    }
    let number = |code: &str| Fault::of_gateway(code, "x").code;
    assert_eq!(number("SHIFT_ALREADY_OPEN"), 1006);
    assert_eq!(number("FN_MISMATCH"), 2);
    assert_eq!(number("GATEWAY_UPDATING"), 4);
    assert_eq!(number("CASH_INSUFFICIENT"), 1);
}

#[test]
fn a_caller_that_gives_fewer_parameters_gets_no_more_back() {
    let reply = reply(14, &came(2), &session(), &issued("OPENED"));
    assert_eq!(reply.params, [json!(FN), json!(false)]);
}

// ── a call → the command ────────────────────────────────────────────────────

fn config() -> Config {
    let mut config = Config::new();
    config.fn_map.insert(FN.to_owned(), GW_FN.to_owned());
    config
}

fn planned(method: u32, params: &[Value], shift_cashier: Option<&str>) -> Result<Value, String> {
    plan(
        &Asked {
            method,
            params,
            register: FN,
            shift_cashier,
            key: "wcanswer:s:1",
        },
        &config(),
    )
    .map_err(|fault| fault.text)
}

fn package(attributes: &str, line: &str, payments: &str) -> Vec<Value> {
    let xml = format!(
        "<CheckPackage><Parameters PaymentType=\"1\" {attributes}/><Positions><FiscalString {line}/></Positions><Payments {payments}/></CheckPackage>"
    );
    vec![json!("id"), json!(false), json!(xml)]
}

const LINE: &str =
    "Name=\"Хліб\" Quantity=\"2\" Price=\"12.50\" SumWithDiscount=\"25.00\" Tax=\"20\"";

#[test]
fn each_document_call_becomes_one_command_of_the_gateways_register() {
    let operator =
        format!("<InputParameters><Parameters CashierName=\"Петренко Марія\" CashierVATIN=\"{CASHIER}\"/></InputParameters>");
    let open = planned(5, &[json!("id"), json!(operator)], None).unwrap();
    assert_eq!(open["command_type"], "SHIFT_OPEN");
    assert_eq!(open["fiscal_number"], GW_FN);
    assert_eq!(open["cashier_id"], CASHIER);
    assert_eq!(open["idempotency_key"], "wcanswer:s:1");
    // The gateway knows people by number; a name does not leave this program.
    assert!(!open.to_string().contains("Петренко"));

    let sale = planned(14, &package("", LINE, "Cash=\"25.00\""), Some("77")).unwrap();
    assert_eq!(sale["command_type"], "SELL");
    assert_eq!(sale["cashier_id"], "77");
    assert_eq!(sale["payload"]["totals"]["sale_kopecks"], 2500);
    assert_eq!(sale["payload"]["payments"][0]["type"], "CASH");
    assert_eq!(sale["payload"]["goods"][0]["name"], "Хліб");

    let deposit = planned(7, &[json!("id"), json!(""), json!(100.1)], Some("77")).unwrap();
    assert_eq!(deposit["command_type"], "SERVICE_IN");
    assert_eq!(deposit["payload"]["totals"]["sale_kopecks"], 10_010);
    let withdrawal = planned(7, &[json!("id"), json!(""), json!(-50)], Some("77")).unwrap();
    assert_eq!(withdrawal["command_type"], "SERVICE_OUT");
    assert_eq!(withdrawal["payload"]["totals"]["return_kopecks"], 5000);

    let z = planned(6, &[json!("id"), json!("")], Some("77")).unwrap();
    assert_eq!(
        (z["command_type"].as_str(), z["cashier_id"].as_str()),
        (Some("Z_REPORT"), Some("77"))
    );
    // The closing call names somebody else: that person closes.
    let z = planned(6, &[json!("id"), json!(operator)], Some("77")).unwrap();
    assert_eq!(z["cashier_id"], CASHIER);

    let x = planned(18, &[json!(FN), json!("")], None).unwrap();
    assert_eq!(x["command_type"], "X_REPORT");
    assert_eq!(x["cashier_id"], Value::Null);
}

#[test]
fn a_cash_advance_goes_with_its_terminals_requisites() {
    let xml = "<InputParameters><Parameters paymentid=\"2\" sum=\"200.00\" pa=\"M1\" pb=\"T1\" pc=\"ВИДАЧА КОШТІВ\" pd=\"4111****1111\" pe=\"A1\" psnm=\"VISA\" rrn=\"777\"/></InputParameters>";
    let command = planned(14, &[json!("id"), json!(false), json!(xml)], Some("77")).unwrap();
    assert_eq!(command["command_type"], "CASH_ADVANCE_EPZ");
    let leg = &command["payload"]["payments"][0];
    assert_eq!(leg["amount_kopecks"], 20_000);
    assert_eq!(leg["acquirer_slip"]["terminal_id"], "T1");
}

#[test]
fn what_cannot_be_translated_is_refused_with_its_code() {
    let sale = |line: &str, payments: &str| planned(14, &package("", line, payments), Some("77"));
    let raw = |xml: &str| planned(14, &[json!("id"), json!(false), json!(xml)], Some("77"));
    let refusals = [
        (sale(&format!("{LINE} Avans=\"5.00\""), "Cash=\"25.00\""), "ADVANCE_LINE_NOT_MAPPED"),
        (sale(LINE, "Pay7=\"25.00\""), "PAYMENT_FORM_NOT_MAPPED"),
        (sale(&LINE.replace("\"20\"", "\"0/75\""), "Cash=\"25.00\""), "TAX_GROUP_UNKNOWN"),
        (sale(&LINE.replace("\"20\"", "\"19\""), "Cash=\"25.00\""), "SERVER_TAX_RATE_UNMAPPED"),
        (sale(&LINE.replace("12.50", "12.505"), "Cash=\"25.00\""), "TOO_PRECISE"),
        (sale(&LINE.replace("\"2\"", "\"two\""), "Cash=\"25.00\""), "BAD_NUMBER"),
        (sale(&LINE.replace("Хліб", ""), "Cash=\"25.00\""), "BAD_LINE"),
        (raw("<CheckPackage><Parameters"), "XML_NOT_WELL_FORMED"),
        (raw("<Other/>"), "UNEXPECTED_ROOT"),
        (raw(""), "NO_ARGUMENT"),
        (
            raw("<InputParameters><Parameters paymentid=\"2\" sum=\"1\" pc=\"ВИДАЧА КОШТІВ\"/></InputParameters>"),
            "",
        ),
        (
            raw("<InputParameters><Parameters paymentid=\"1\" sum=\"1\" pc=\"ВИДАЧА КОШТІВ\"/></InputParameters>"),
            "EPZ_ON_CASH_FORM",
        ),
        (planned(14, &package("", LINE, "Cash=\"25.00\""), None), "CASHIER_UNKNOWN"),
        (planned(5, &[json!("id"), json!("<InputParameters><Parameters/></InputParameters>")], None), "MISSING_OPERATOR"),
        (planned(7, &[json!("id"), json!(""), json!(0)], Some("77")), "NO_AMOUNT"),
    ];
    for (refused, code) in refusals {
        if code.is_empty() {
            // `pc` alone counts as the terminal's data (the translation's rule).
            assert!(refused.is_ok());
            continue;
        }
        let text = refused.unwrap_err();
        assert!(text.ends_with(&format!("({code})")), "{text} is not {code}");
    }
    let elsewhere = plan(
        &Asked {
            method: 6,
            params: &[],
            register: "4999999999",
            shift_cashier: Some("77"),
            key: "k",
        },
        &config(),
    );
    assert!(elsewhere.unwrap_err().text.contains("FN_NOT_MAPPED"));
}

#[test]
fn the_same_document_is_the_same_whatever_its_key() {
    let one = planned(14, &package("", LINE, "Cash=\"25.00\""), Some("77")).unwrap();
    let mut other = one.clone();
    other["idempotency_key"] = json!("wcanswer:s:2");
    assert!(same_document(&one, &other));
    other["cashier_id"] = json!("78");
    assert!(!same_document(&one, &other));
}
