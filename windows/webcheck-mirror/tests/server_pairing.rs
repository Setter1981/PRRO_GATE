//! Which gateway number belongs to which WebCheck number, for receipts made through WebCheck's
//! server variant: there one 1C process works several registers, and the reply that names the
//! receipt is kept per register and handed out once.
//!
//! All data is invented.

use std::path::Path;
use std::time::Duration;

use prro_webcheck_mirror::run::{Counts, Gateway, Reply, Retry, Runner, State};
use prro_webcheck_mirror::spool::parse_line;
use prro_webcheck_mirror::translate::{translate, AwaitedNumber, Config, Outcome, Session, Step};
use serde_json::{json, Value};

const FIRST: &str = "4000000001";
const SECOND: &str = "4000000003";
const CASHIER: &str = "3123456789";
const PID: u32 = 4242;

fn config() -> Config {
    let mut config = Config::new();
    config
        .fn_map
        .insert(FIRST.to_owned(), "4000000002".to_owned());
    config
        .fn_map
        .insert(SECOND.to_owned(), "4000000004".to_owned());
    config
}

fn line(pid: u32, n: u64, verb: &str, arg: &str, ret: &str) -> String {
    json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": pid, "n": n, "verb": verb,
        "args": [arg], "ret": ret, "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn params(register: &str, attrs: &str) -> String {
    format!("<InputParameters><Parameters FN='{register}' {attrs}/></InputParameters>")
}

fn open(n: u64, register: &str) -> String {
    let xml = params(register, &format!("OperatorID='{CASHIER}'"));
    line(PID, n, "Server.OpenShift", &xml, "true")
}

fn receipt(register: &str, operation: &str) -> String {
    format!("<check fn=\"{register}\" {operation}><good code=\"42\" name=\"Хліб\" price=\"12.50\" sum=\"12.50\" taxrate=\"А\"/><payments><payment id=\"1\" sum=\"12.50\"/></payments></check>")
}

fn sale(n: u64, register: &str) -> String {
    let xml = receipt(register, "operationtype=\"0\"");
    line(PID, n, "Server.FiscalReceipt", &xml, "true")
}

fn reply(register: &str, check_id: &str) -> String {
    format!("<OutputParameters><Parameters Err='0' FN='{register}' CheckID='{check_id}'/></OutputParameters>")
}

/// Process `pid` reads the reply kept for `register`.
fn read(pid: u32, n: u64, register: &str, answer: &str) -> String {
    line(pid, n, "Server.StatusBarXML", &params(register, ""), answer)
}

/// Issues everything as `F-<k>`.
#[derive(Default)]
struct Accepts {
    sent: Vec<Value>,
}

impl Gateway for Accepts {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        self.sent.push(command.clone());
        let fiscal_id = format!("F-{}", self.sent.len());
        Ok(Reply {
            status: 200,
            body: json!({"ok": true, "document_state": "ACK", "fiscal_id": fiscal_id}),
            retry_after: None,
        })
    }
}

fn pass(dir: &Path, lines: &[String], gateway: &mut Accepts) -> (Counts, State) {
    let spool = dir.join("calls-20261207.jsonl");
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(&spool, text).unwrap();
    let state_path = dir.join("state.json");
    let counts = Runner {
        gateway,
        config: &config(),
        retry: Retry {
            attempts: 1,
            pause: Duration::ZERO,
        },
        state_path: &state_path,
        journal_path: &dir.join("journal.jsonl"),
        heartbeat: None,
    }
    .pass(&[spool])
    .expect("pass");
    let state = serde_json::from_str(&std::fs::read_to_string(state_path).unwrap()).unwrap();
    (counts, state)
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(webcheck, gateway)| ((*webcheck).to_owned(), (*gateway).to_owned()))
        .collect()
}

#[test]
fn two_registers_of_one_process_do_not_swap_their_receipt_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Accepts::default();
    let mut lines = vec![
        open(1, FIRST),
        open(2, SECOND),
        sale(3, FIRST),
        sale(4, SECOND),
    ];

    // Stopped between the sales and the reads: what is awaited is in the state file.
    let (_, state) = pass(dir.path(), &lines, &mut gateway);
    let awaited = |gateway: &str| AwaitedNumber {
        pid: PID,
        gateway: gateway.to_owned(),
    };
    assert_eq!(
        state.awaiting_by_register,
        [
            (FIRST.to_owned(), awaited("F-3")),
            (SECOND.to_owned(), awaited("F-4"))
        ]
        .into()
    );
    assert!(state.awaiting_check_id.is_empty());

    // Read in the other order than they were sold.
    lines.push(read(PID, 5, SECOND, &reply(SECOND, "WC-B")));
    lines.push(read(PID, 6, FIRST, &reply(FIRST, "WC-A")));
    let back = receipt(FIRST, "operationtype=\"1\" idcancel=\"WC-A\"");
    lines.push(line(PID, 7, "Server.FiscalReceipt", &back, "true"));
    let (counts, state) = pass(dir.path(), &lines, &mut gateway);

    assert_eq!(counts.ignored, 2);
    assert_eq!(
        state.fiscal_ids,
        pairs(&[("WC-B", "F-4"), ("WC-A", "F-3")])
    );
    let returned = gateway.sent.last().unwrap();
    assert_eq!(returned["command_type"], "RETURN");
    assert_eq!(returned["return_check_number"], "F-3");
}

/// A session in which the first register's receipt `GW-1` of process 4242 awaits its number.
fn awaiting() -> Session {
    let mut session = Session::default();
    let sold = parse_line(&sale(1, FIRST)).unwrap();
    session.receipt_issued(&sold, "GW-1");
    assert_eq!(session.awaiting_by_register.len(), 1);
    session
}

fn see(session: &mut Session, raw: &str) -> Outcome {
    translate(&parse_line(raw).unwrap(), &config(), session)
}

#[test]
fn a_reply_that_may_be_another_receipts_pairs_nothing() {
    // Another process's read, and one of another register: the number is still to come.
    let mut session = awaiting();
    see(&mut session, &read(7, 2, FIRST, &reply(FIRST, "WC-X")));
    see(&mut session, &read(PID, 3, SECOND, &reply(SECOND, "WC-Y")));
    // Nothing was kept yet (or it was read before): empty.
    see(&mut session, &read(PID, 4, FIRST, ""));
    assert_eq!(session, awaiting());
    // The first entrance's status read is another object's.
    let status = line(PID, 5, "StatusBarXML", "", &reply(FIRST, "WC-Z"));
    see(&mut session, &status);
    assert_eq!(session, awaiting());
    see(&mut session, &read(PID, 6, FIRST, &reply(FIRST, "WC-1")));
    assert_eq!(session.fiscal_ids, pairs(&[("WC-1", "GW-1")]));
    assert!(session.awaiting_by_register.is_empty());
    // Handed out once: a second read is of nothing awaited.
    see(&mut session, &read(PID, 7, FIRST, &reply(FIRST, "WC-2")));
    assert_eq!(session.fiscal_ids.len(), 1);

    // A reply that names another register, or no receipt: read, and nothing paired.
    for text in [reply(SECOND, "WC-1"), "<StatusBar Err='0'/>".to_owned()] {
        let mut session = awaiting();
        see(&mut session, &read(PID, 2, FIRST, &text));
        assert_eq!(session, Session::default(), "{text}");
    }
}

#[test]
fn a_later_operation_of_the_register_replaces_the_reply_and_one_of_another_does_not() {
    let x_report = |register: &str, ret: &str| {
        line(7, 2, "Server.ReportX", &params(register, ""), ret)
    };
    for ret in ["true", "false"] {
        let mut session = awaiting();
        see(&mut session, &x_report(SECOND, ret));
        assert_eq!(session, awaiting());
        see(&mut session, &x_report(FIRST, ret));
        assert_eq!(session, Session::default());
    }
}

#[test]
fn through_the_server_add_in_the_number_is_in_the_call_itself() {
    let package = "<CheckPackage><Parameters PaymentType='1'/><FiscalString Name='A' Price='1' SumWithDiscount='1' Tax='none'/><Payments Cash='1'/></CheckPackage>";
    let raw = |number: &str| {
        json!({
            "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": PID, "n": 1,
            "verb": "AddIn.Server.Call",
            "args": ["14", "ProcessCheck", FIRST, "false", package, "", "", "", ""],
            "out": [FIRST, "false", package, "1", "1", number, ""],
            "ret": "true", "error": null, "elapsed_ms": 5,
        })
        .to_string()
    };
    let mut session = Session::default();
    session
        .cashier_by_fn
        .insert(FIRST.to_owned(), CASHIER.to_owned());
    let Outcome::Mirror { steps, .. } = see(&mut session, &raw("WC-1")) else {
        panic!("not mirrored")
    };
    assert!(matches!(&steps[..], [Step::Post(command)] if command["command_type"] == "SELL"));
    session.receipt_issued(&parse_line(&raw("WC-1")).unwrap(), "GW-1");
    session.receipt_issued(&parse_line(&raw("")).unwrap(), "GW-2");
    assert_eq!(session.fiscal_ids, pairs(&[("WC-1", "GW-1")]));
    assert!(session.awaiting_by_register.is_empty() && session.awaiting_check_id.is_empty());
}

#[test]
fn a_state_file_from_before_the_server_entrance_still_loads() {
    let old = json!({
        "done": {"calls-20261207.jsonl": 3},
        "cashier_by_fn": {FIRST: CASHIER},
        "fiscal_ids": [["WC-0", "GW-0"]],
        "awaiting_check_id": {"4242": "GW-1"},
    });
    let state: State = serde_json::from_value(old).unwrap();
    assert_eq!(state.done["calls-20261207.jsonl"], 3);
    assert_eq!(state.awaiting_check_id[&PID], "GW-1");
    assert!(state.awaiting_by_register.is_empty());

    // And the run goes on from it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("state.json"),
        serde_json::to_string(&json!({"cashier_by_fn": {FIRST: CASHIER}})).unwrap(),
    )
    .unwrap();
    let mut gateway = Accepts::default();
    let lines = [
        sale(1, FIRST),
        read(PID, 2, FIRST, &reply(FIRST, "WC-1")),
    ];
    let (counts, state) = pass(dir.path(), &lines, &mut gateway);
    assert_eq!((counts.matched, counts.ignored), (1, 1));
    assert_eq!(state.fiscal_ids, pairs(&[("WC-1", "F-1")]));
}
