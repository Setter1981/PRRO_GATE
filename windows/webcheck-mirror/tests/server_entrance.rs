//! WebCheck's second entrance, its SERVER variant: `WebCheckServer.ClassFiscal`, recorded as
//! `Server.<method>`, and its equipment-driver add-in, recorded as `AddIn.Server.Call`. A
//! fiscal call through it is sent like the first entrance's or reported with a code of its own —
//! never passed over in silence, never sent on a guess.
//!
//! All data is invented; no line of a real recording is in this repository.

use std::path::PathBuf;
use std::time::Duration;

use prro_webcheck_mirror::heartbeat::Heartbeat;
use prro_webcheck_mirror::run::{Counts, Gateway, Reply, Retry, Runner, State};
use prro_webcheck_mirror::spool::{parse_line, SpoolCall};
use prro_webcheck_mirror::translate::{translate, Config, Outcome, ServerEntrance, Session, Step};
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";
const TS: &str = "2026-12-07T10:30:15.1230000+02:00";

fn config() -> Config {
    let mut config = Config::new();
    config.fn_map.insert(PROD_FN.to_owned(), TEST_FN.to_owned());
    config
}

/// A spool line of process 4242.
fn line(n: u64, verb: &str, arg: &str, ret: &str) -> String {
    json!({
        "v": 1, "ts": TS, "pid": 4242, "n": n, "verb": verb, "args": [arg],
        "ret": ret, "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn call(verb: &str, arg: &str) -> SpoolCall {
    parse_line(&line(7, verb, arg, "true")).unwrap()
}

fn params(attrs: &str) -> String {
    format!("<InputParameters><Parameters FN='{PROD_FN}' {attrs}/></InputParameters>")
}

fn open_xml() -> String {
    params(&format!("OperatorID='{CASHIER}'"))
}

fn sale_xml() -> String {
    format!("<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"SecretBread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>")
}

/// A session with the shift of [`PROD_FN`] open.
fn opened() -> Session {
    let mut session = Session::default();
    session
        .cashier_by_fn
        .insert(PROD_FN.to_owned(), CASHIER.to_owned());
    session
}

fn not_mirrored(outcome: Outcome) -> (&'static str, String) {
    match outcome {
        Outcome::NotMirrored { code, detail } => (code, detail),
        other => panic!("expected NotMirrored, got {other:?}"),
    }
}

// ── the COM class ───────────────────────────────────────────────────────────────────────────

#[test]
fn a_fiscal_call_of_the_server_class_becomes_what_the_first_entrances_call_becomes() {
    let cash_in = params("SumIn='100.00'");
    let advance =
        params("sum='500.00' paymentid='2' pa='M1' pb='T1' pd='XXXX1234' rrn='601234567890'");
    let z = params(&format!("OperatorID='{CASHIER}' shiftCashInOut='1'"));
    for (method, xml, command) in [
        ("OpenShift", open_xml(), "SHIFT_OPEN"),
        ("FiscalReceipt", sale_xml(), "SELL"),
        ("ReportX", params(""), "X_REPORT"),
        ("CashInOut", cash_in, "SERVICE_IN"),
        ("EPZtoCash", advance, "CASH_ADVANCE_EPZ"),
        ("ReportZ", z, "Z_REPORT"),
    ] {
        let (mut first, mut second) = (opened(), opened());
        let expected = translate(&call(method, &xml), &config(), &mut first);
        let got = translate(
            &call(&format!("Server.{method}"), &xml),
            &config(),
            &mut second,
        );
        assert_eq!(got, expected, "{method}");
        assert_eq!(second, first, "{method}");
        // And it is the command it should be, not twice nothing.
        let Outcome::Mirror { steps, .. } = got else {
            panic!("{method}: {got:?}")
        };
        let Some(Step::Post(post)) = steps.last() else {
            panic!("{method}: {steps:?}")
        };
        assert_eq!(post["command_type"], command);
        assert_eq!(post["fiscal_number"], TEST_FN);
    }
}

#[test]
fn an_argument_that_is_not_the_first_entrances_xml_is_not_sent_and_says_what_it_stumbled_on() {
    let no_operator = params("");
    let odd_type = sale_xml().replace("operationtype=\"0\"", "operationtype=\"7\"");
    let no_register = "<InputParameters><Parameters OperatorID='1'/></InputParameters>".to_owned();
    for (method, argument, stumbled) in [
        ("OpenShift", PROD_FN.to_owned(), "XML_NOT_WELL_FORMED: "),
        ("OpenShift", no_operator, "MISSING_OPERATOR: "),
        ("ReportZ", no_register, "MISSING_FN: "),
        ("ReportX", "<Other/>".to_owned(), "UNEXPECTED_ROOT: "),
        ("CashInOut", params(""), "NO_AMOUNT: "),
        ("FiscalReceipt", open_xml(), "UNEXPECTED_ROOT: "),
        ("FiscalReceipt", odd_type, "OPERATION_TYPE_UNKNOWN: "),
    ] {
        let mut session = opened();
        let (code, detail) = not_mirrored(translate(
            &call(&format!("Server.{method}"), &argument),
            &config(),
            &mut session,
        ));
        assert_eq!(code, "SERVER_FORMAT_UNKNOWN", "{method} {argument}");
        assert!(detail.starts_with(stumbled), "{method}: {detail}");
        assert_eq!(session, opened(), "{method}");
    }
    // No argument at all.
    let mut bare = call("Server.OpenShift", "");
    bare.args = Vec::new();
    let (code, detail) = not_mirrored(translate(&bare, &config(), &mut Session::default()));
    assert_eq!(code, "SERVER_FORMAT_UNKNOWN");
    assert!(detail.starts_with("NO_ARGUMENT: "), "{detail}");
}

#[test]
fn what_is_not_about_the_format_keeps_its_own_code() {
    let mut session = opened();
    // WebCheck's answer decides exactly as for the first entrance: only `true` is sent.
    for ret in ["false", "", "<OutputParameters/>"] {
        let refused =
            parse_line(&line(7, "Server.FiscalReceipt", &sale_xml(), ret)).expect("a line");
        assert_eq!(
            not_mirrored(translate(&refused, &config(), &mut session)).0,
            "WEBCHECK_REFUSED",
            "{ret:?}"
        );
    }
    let other = open_xml().replace(PROD_FN, "4000999999");
    let mut one = |verb: &str, arg: &str| {
        not_mirrored(translate(&call(verb, arg), &config(), &mut session)).0
    };
    assert_eq!(one("Server.OpenShift", &other), "FN_NOT_MAPPED");
    // A mode switch is never sent, whatever its argument looks like.
    for argument in [PROD_FN, params("").as_str()] {
        for method in ["Server.OnlineToOffline", "Server.OfflineToOnline"] {
            assert_eq!(one(method, argument), "MODE_SWITCH_NOT_MIRRORED");
        }
    }
    assert_eq!(
        not_mirrored(translate(
            &call("Server.FiscalReceipt", &sale_xml()),
            &config(),
            &mut Session::default()
        ))
        .0,
        "NO_SHIFT_SEEN"
    );
}

/// The recorder's own list of the server class (`windows/webcheck-tee/tools`): every method is
/// either fiscal or known to be none, and one that is not in it is not passed over in silence.
#[test]
fn every_method_of_the_server_class_is_known_and_an_unknown_one_is_said() {
    let list = include_str!("../../webcheck-tee/tools/classfiscalserver_methods.txt");
    let methods: Vec<&str> = list
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.split(['(', ' ']).nth(1).unwrap())
        .collect();
    assert_eq!(methods.len(), 31);
    let mut ignored = 0;
    for method in methods {
        match translate(
            &call(&format!("Server.{method}"), PROD_FN),
            &config(),
            &mut Session::default(),
        ) {
            Outcome::Ignored => ignored += 1,
            Outcome::NotMirrored { code, .. } => {
                assert_ne!(code, "SERVER_METHOD_UNKNOWN", "{method}");
            }
            Outcome::Mirror { .. } => panic!("{method}: a bare number was sent"),
        }
    }
    // The other eight are fiscal.
    assert_eq!(ignored, 23);

    let (code, detail) = not_mirrored(translate(
        &call("Server.ReportZX", PROD_FN),
        &config(),
        &mut Session::default(),
    ));
    assert_eq!(code, "SERVER_METHOD_UNKNOWN");
    assert!(detail.starts_with("ReportZX "), "{detail}");
}

// ── the run: journal, counters, `--server-entrance show` ────────────────────────────────────

/// A gateway that accepts everything; its drawer holds 68.50.
#[derive(Default)]
struct Accepts {
    sent: Vec<Value>,
}

impl Accepts {
    fn kinds(&self) -> Vec<&str> {
        self.sent
            .iter()
            .map(|c| c["command_type"].as_str().unwrap())
            .collect()
    }
}

impl Gateway for Accepts {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        self.sent.push(command.clone());
        let body = if command["command_type"] == "X_REPORT" {
            json!({"ok": true, "cash_on_hand_kop": 6850})
        } else {
            json!({"ok": true, "document_state": "ACK", "fiscal_id": format!("F-{}", self.sent.len())})
        };
        Ok(Reply {
            status: 200,
            body,
            retry_after: None,
        })
    }
}

struct Rig {
    dir: tempfile::TempDir,
    config: Config,
    heartbeat: Heartbeat,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let heartbeat = Heartbeat::new(&dir.path().join("companions")).unwrap();
        Self {
            dir,
            config: config(),
            heartbeat,
        }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn pass(&self, lines: &[String], gateway: &mut Accepts) -> Counts {
        let spool = self.path("calls-20261207.jsonl");
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&spool, text).unwrap();
        Runner {
            gateway,
            config: &self.config,
            retry: Retry {
                attempts: 1,
                pause: Duration::ZERO,
            },
            state_path: &self.path("state.json"),
            journal_path: &self.path("journal.jsonl"),
            heartbeat: Some(&self.heartbeat),
        }
        .pass(&[spool])
        .expect("pass")
    }
    fn journal(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("journal.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn state(&self) -> State {
        serde_json::from_str(&std::fs::read_to_string(self.path("state.json")).unwrap()).unwrap()
    }
    fn counter(&self, name: &str) -> Option<u64> {
        self.heartbeat.counters().get(name).copied()
    }
}

fn key(n: u64) -> String {
    format!("wcmirror:{TS}:4242:{n}")
}

/// A shift through the server class: open, a sale, the Z with "take all cash out".
fn server_day() -> Vec<String> {
    let z = params(&format!("OperatorID='{CASHIER}' shiftCashInOut='1'"));
    vec![
        line(1, "Server.Initialization", PROD_FN, "true"),
        line(2, "Server.OpenShift", &open_xml(), "true"),
        line(3, "Server.FiscalReceipt", &sale_xml(), "true"),
        line(4, "Server.ReportZ", &z, "true"),
        line(5, "Server.ReportX", "not XML", "true"),
    ]
}

#[test]
fn a_server_day_is_sent_marked_in_the_journal_and_counted() {
    let rig = Rig::new();
    let mut gateway = Accepts::default();

    let counts = rig.pass(&server_day(), &mut gateway);

    assert_eq!(
        gateway.kinds(),
        ["SHIFT_OPEN", "SELL", "X_REPORT", "SERVICE_OUT", "Z_REPORT"]
    );
    assert_eq!(gateway.sent[1]["idempotency_key"], key(3));
    assert_eq!(gateway.sent[1]["cashier_id"], CASHIER);
    assert_eq!(
        (counts.matched, counts.not_mirrored, counts.ignored),
        (3, 1, 1)
    );
    let journal = rig.journal();
    let verbs: Vec<&str> = journal
        .iter()
        .map(|r| r["verb"].as_str().unwrap())
        .collect();
    assert_eq!(
        verbs,
        [
            "OpenShift (server)",
            "FiscalReceipt (server)",
            "ReportZ (server)",
            "ReportX (server)"
        ]
    );
    assert!(
        journal.iter().all(|r| r["entrance"] == "server"),
        "{journal:?}"
    );
    assert_eq!(journal[3]["result"], "not_mirrored");
    assert_eq!(journal[3]["code"], "SERVER_FORMAT_UNKNOWN");
    assert_eq!(rig.counter("server_calls"), Some(5));
    assert_eq!(rig.counter("server_not_mirrored"), Some(1));
    assert_eq!(
        rig.counter("not_mirrored.SERVER_FORMAT_UNKNOWN"),
        Some(1),
        "its code too"
    );
    // A call WebCheck accepted and the mirror cannot read is an error somebody must see.
    let errors = rig.heartbeat.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].kind, "translation_gap");
}

#[test]
fn the_first_entrances_lines_and_counters_are_as_they_were() {
    let rig = Rig::new();
    let lines = [
        line(1, "OpenShift", &open_xml(), "true"),
        line(2, "FiscalReceipt", &sale_xml(), "false"),
        line(3, "StatusBarXML", "", ""),
    ];
    rig.pass(&lines, &mut Accepts::default());
    assert!(rig.journal().iter().all(|r| r.get("entrance").is_none()));
    assert_eq!(rig.counter("server_calls"), None);
    assert_eq!(rig.counter("server_not_mirrored"), None);
}

#[test]
fn with_show_nothing_of_the_server_entrance_is_sent_and_the_journal_says_what_would_go() {
    let mut rig = Rig::new();
    rig.config.server_entrance = ServerEntrance::Show;
    let mut gateway = Accepts::default();

    let counts = rig.pass(&server_day(), &mut gateway);

    assert!(gateway.sent.is_empty(), "{:?}", gateway.kinds());
    assert_eq!(
        (counts.matched, counts.not_mirrored, counts.ignored),
        (0, 4, 1)
    );
    let journal = rig.journal();
    let command = |kind: &str, key: String| json!({"command_type": kind, "idempotency_key": key, "fiscal_number": TEST_FN});
    for (at, expected) in [
        (0, json!([command("SHIFT_OPEN", key(2))])),
        (1, json!([command("SELL", key(3))])),
        (
            2,
            json!([
                command("X_REPORT", format!("{}:cashout:x", key(4))),
                command("SERVICE_OUT", format!("{}:cashout", key(4))),
                command("Z_REPORT", key(4)),
            ]),
        ),
    ] {
        assert_eq!(journal[at]["result"], "not_mirrored");
        assert_eq!(journal[at]["code"], "SERVER_SHOW_ONLY");
        assert_eq!(journal[at]["entrance"], "server");
        assert_eq!(journal[at]["would_send"], expected);
        assert!(journal[at].get("steps").is_none());
    }
    // What could not be read says so in `show` too.
    assert_eq!(journal[3]["code"], "SERVER_FORMAT_UNKNOWN");
    let text = std::fs::read_to_string(rig.path("journal.jsonl")).unwrap();
    assert!(!text.contains("SecretBread") && !text.contains("6850"));
    assert_eq!(rig.counter("server_calls"), Some(5));
    assert_eq!(rig.counter("server_not_mirrored"), Some(4));
    assert!(rig.state().cashier_by_fn.is_empty(), "the Z closed it");

    // The first entrance is sent as ever.
    let mut rig = Rig::new();
    rig.config.server_entrance = ServerEntrance::Show;
    let mut gateway = Accepts::default();
    rig.pass(&[line(1, "OpenShift", &open_xml(), "true")], &mut gateway);
    assert_eq!(gateway.kinds(), ["SHIFT_OPEN"]);
}

#[test]
fn the_switch_takes_send_or_show_and_nothing_else() {
    let run = |value: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_prro-webcheck-mirror"))
            .args(["run", "--server-entrance", value])
            .output()
            .unwrap()
    };
    let refused = run("loud");
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        "--server-entrance loud: expected send | show\n"
    );
    // Taken: the run then misses its other arguments.
    for value in ["send", "show"] {
        let stderr = String::from_utf8_lossy(&run(value).stderr).into_owned();
        assert!(stderr.starts_with("run needs --gateway URL"), "{stderr}");
    }
}
