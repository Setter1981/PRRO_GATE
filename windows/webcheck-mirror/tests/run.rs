//! Sending recorded calls to the gateway: order, replay safety, resuming, and what is — and is
//! not — written to the journal. The gateway here is a stand-in that records what it was sent.
//!
//! All data is invented.

use std::path::{Path, PathBuf};
use std::time::Duration;

use prro_webcheck_mirror::heartbeat::Heartbeat;
use prro_webcheck_mirror::run::{
    spool_files, Counts, Gateway, HttpGateway, Reply, Retry, Runner, State, Stop,
};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";

/// A gateway that answers from a function and remembers every command it was sent.
struct Fake<F: FnMut(&Value) -> Result<Reply, String>> {
    answer: F,
    sent: Vec<Value>,
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Fake<F> {
    fn new(answer: F) -> Self {
        Self {
            answer,
            sent: Vec::new(),
        }
    }
    fn kinds(&self) -> Vec<String> {
        self.sent
            .iter()
            .map(|c| c["command_type"].as_str().unwrap().to_owned())
            .collect()
    }
    fn keys(&self) -> Vec<String> {
        self.sent
            .iter()
            .map(|c| c["idempotency_key"].as_str().unwrap().to_owned())
            .collect()
    }
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Gateway for Fake<F> {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        self.sent.push(command.clone());
        (self.answer)(command)
    }
}

/// The gateway on a good day: everything accepted; the drawer holds 68.50.
fn accepts_everything(command: &Value) -> Result<Reply, String> {
    let body = if command["command_type"] == "X_REPORT" {
        json!({"ok": true, "fiscal_number": TEST_FN, "turnover": {}, "cash_on_hand_kop": 6850})
    } else {
        json!({"ok": true, "document_state": "ACK", "fiscal_id": format!("F-{}", command["command_type"].as_str().unwrap())})
    };
    Ok(Reply {
        status: 200,
        body,
        retry_after: None,
    })
}

fn refusal(status: u16, code: &str) -> Result<Reply, String> {
    Ok(Reply {
        status,
        body: json!({"ok": false, "error_code": code, "error_message": "refused"}),
        retry_after: None,
    })
}

struct Rig {
    dir: tempfile::TempDir,
    config: Config,
}

impl Rig {
    fn new() -> Self {
        let mut config = Config::new();
        config.fn_map.insert(PROD_FN.to_owned(), TEST_FN.to_owned());
        Self {
            dir: tempfile::tempdir().unwrap(),
            config,
        }
    }
    fn spool(&self) -> PathBuf {
        self.dir.path().join("calls-20261207.jsonl")
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("mirror.state.json")
    }
    fn journal(&self) -> PathBuf {
        self.dir.path().join("mirror.journal.jsonl")
    }
    fn write(&self, lines: &[String]) {
        std::fs::write(
            self.spool(),
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
    }
    fn pass<G: Gateway>(&self, gateway: &mut G) -> Result<Counts, Stop> {
        self.pass_beating(gateway, None)
    }
    fn pass_beating<G: Gateway>(
        &self,
        gateway: &mut G,
        heartbeat: Option<&Heartbeat>,
    ) -> Result<Counts, Stop> {
        Runner {
            gateway,
            config: &self.config,
            retry: Retry {
                attempts: 3,
                pause: Duration::ZERO,
            },
            state_path: &self.state(),
            journal_path: &self.journal(),
            heartbeat,
        }
        .pass(&[self.spool()])
    }
    fn journal_lines(&self) -> Vec<Value> {
        std::fs::read_to_string(self.journal())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn saved_state(&self) -> State {
        serde_json::from_str(&std::fs::read_to_string(self.state()).unwrap()).unwrap()
    }
}

fn line(n: u64, verb: &str, xml: &str) -> String {
    json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
        "verb": verb, "args": [xml], "ret": "true", "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn params(attrs: &str) -> String {
    format!("<InputParameters><Parameters FN='{PROD_FN}' {attrs}/></InputParameters>")
}

fn open_shift(n: u64) -> String {
    line(n, "OpenShift", &params(&format!("OperatorID='{CASHIER}'")))
}

fn sale(n: u64) -> String {
    line(
        n,
        "FiscalReceipt",
        &format!("<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"SecretBread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>"),
    )
}

fn z_report(n: u64, cash_flag: &str) -> String {
    line(
        n,
        "ReportZ",
        &params(&format!(
            "OperatorID='{CASHIER}' shiftCashInOut='{cash_flag}'"
        )),
    )
}

fn key(n: u64) -> String {
    format!("wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:{n}")
}

// ── a whole day ──────────────────────────────────────────────────────────────────────────────

#[test]
fn a_day_is_sent_in_order_and_the_drawer_is_emptied_with_what_the_gateway_holds() {
    let rig = Rig::new();
    rig.write(&[
        line(1, "Initialization", &params("")),
        open_shift(2),
        sale(3),
        line(4, "StatusBarXML", ""),
        z_report(5, "1"),
    ]);
    let mut gateway = Fake::new(accepts_everything);

    let counts = rig.pass(&mut gateway).expect("pass");

    assert_eq!(
        gateway.kinds(),
        ["SHIFT_OPEN", "SELL", "X_REPORT", "SERVICE_OUT", "Z_REPORT"]
    );
    assert_eq!(
        gateway.keys(),
        [
            key(2),
            key(3),
            format!("{}:cashout:x", key(5)),
            format!("{}:cashout", key(5)),
            key(5)
        ]
    );
    // The cash-out is for exactly what the gateway said it holds — not what WebCheck held.
    assert_eq!(
        gateway.sent[3]["payload"]["totals"],
        json!({"sale_kopecks": 0, "return_kopecks": 6850})
    );
    assert_eq!(gateway.sent[3]["fiscal_number"], TEST_FN);
    assert_eq!(gateway.sent[3]["cashier_id"], CASHIER);
    assert_eq!(
        counts,
        Counts {
            matched: 3,
            diverged: 0,
            rehearsed: 0,
            not_mirrored: 0,
            ignored: 2,
            unreadable: 0
        }
    );

    let journal = rig.journal_lines();
    assert_eq!(journal.len(), 3);
    assert_eq!(journal[0]["verb"], "OpenShift");
    assert_eq!(journal[0]["result"], "match");
    assert_eq!(
        journal[0]["steps"][0],
        json!({
            "command_type": "SHIFT_OPEN", "idempotency_key": key(2), "http": 200, "ok": true,
            "document_state": "ACK", "fiscal_id": "F-SHIFT_OPEN",
        })
    );
    assert_eq!(journal[2]["steps"].as_array().unwrap().len(), 3);
    assert_eq!(journal[2]["steps"][0]["cash_on_hand_kop"], 6850);

    assert_eq!(rig.saved_state().done.get("calls-20261207.jsonl"), Some(&5));
    // The Z report closed the shift.
    assert!(rig.saved_state().cashier_by_fn.is_empty());
}

#[test]
fn the_journal_says_what_was_sent_and_answered_but_carries_no_receipt() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2)]);

    rig.pass(&mut Fake::new(accepts_everything)).expect("pass");

    let journal = std::fs::read_to_string(rig.journal()).unwrap();
    for secret in ["SecretBread", "68.50", "6850", "goods", "payments"] {
        assert!(
            !journal.contains(secret),
            "journal carries {secret:?}: {journal}"
        );
    }
    assert!(journal.contains("\"command_type\":\"SELL\""), "{journal}");
}

// ── stopping, restarting, repeating ──────────────────────────────────────────────────────────

#[test]
fn a_second_pass_sends_nothing_and_a_lost_state_file_only_repeats_the_same_keys() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), z_report(3, "0")]);
    let mut first = Fake::new(accepts_everything);
    rig.pass(&mut first).expect("first pass");

    let mut second = Fake::new(accepts_everything);
    let counts = rig.pass(&mut second).expect("second pass");
    assert!(second.sent.is_empty());
    assert_eq!(counts, Counts::default());

    // The state file is gone: everything is sent again — under the very same keys, which is
    // what makes the gateway replay its answers instead of issuing new documents.
    std::fs::remove_file(rig.state()).unwrap();
    let mut third = Fake::new(accepts_everything);
    rig.pass(&mut third).expect("third pass");
    assert_eq!(third.keys(), first.keys());
    assert_eq!(third.sent, first.sent);
}

#[test]
fn an_unreachable_gateway_stops_the_run_and_the_next_run_resumes_with_the_same_call() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), z_report(3, "0")]);
    // Reachable for the shift open, then down.
    let mut down = Fake::new(|command: &Value| {
        if command["command_type"] == "SHIFT_OPEN" {
            accepts_everything(command)
        } else {
            Err("connection refused".to_owned())
        }
    });

    let stop = rig.pass(&mut down).expect_err("must stop");

    match &stop {
        Stop::GatewayUnreachable { call, reason } => {
            assert_eq!(call, "2026-12-07T10:30:15.1230000+02:00:4242:2");
            assert_eq!(reason, "connection refused");
        }
        other => panic!("{other:?}"),
    }
    assert!(
        stop.to_string().contains("nothing after it was sent"),
        "{stop}"
    );
    // Tried three times (the retry policy), always the same command; the Z report never left.
    assert_eq!(down.kinds(), ["SHIFT_OPEN", "SELL", "SELL", "SELL"]);
    assert_eq!(down.sent[1], down.sent[3]);
    // Progress: one line done; the shift's cashier is remembered for the next run.
    assert_eq!(rig.saved_state().done.get("calls-20261207.jsonl"), Some(&1));
    assert_eq!(
        rig.saved_state()
            .cashier_by_fn
            .get(PROD_FN)
            .map(String::as_str),
        Some(CASHIER)
    );
    assert_eq!(rig.journal_lines().len(), 1);

    // The gateway is back: the run picks up at the sale, under the same key, and finishes.
    let mut back = Fake::new(accepts_everything);
    let counts = rig.pass(&mut back).expect("resumed pass");
    assert_eq!(back.kinds(), ["SELL", "Z_REPORT"]);
    assert_eq!(back.keys(), [key(2), key(3)]);
    assert_eq!(back.sent[0]["cashier_id"], CASHIER);
    assert_eq!(counts.matched, 2);
    assert_eq!(rig.journal_lines().len(), 3);
}

#[test]
fn a_shift_open_that_could_not_be_sent_does_not_leave_a_shift_behind() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2)]);

    rig.pass(&mut Fake::new(|_: &Value| Err("timeout".to_owned())))
        .expect_err("must stop");

    // Nothing done, nobody has a shift: the retry starts from the shift open.
    assert!(!rig.state().exists() || rig.saved_state() == State::default());
    let mut back = Fake::new(accepts_everything);
    rig.pass(&mut back).expect("pass");
    assert_eq!(back.kinds(), ["SHIFT_OPEN", "SELL"]);
}

#[test]
fn a_command_still_in_progress_is_asked_again_with_the_same_key_until_it_finishes() {
    let rig = Rig::new();
    rig.write(&[open_shift(1)]);
    let mut asked = 0;
    let mut gateway = Fake::new(|command: &Value| {
        asked += 1;
        if asked < 3 {
            Ok(Reply {
                status: 202,
                body: json!({"ok": false, "error_code": "IN_PROGRESS"}),
                retry_after: None,
            })
        } else {
            accepts_everything(command)
        }
    });

    let counts = rig.pass(&mut gateway).expect("pass");

    assert_eq!(gateway.sent.len(), 3);
    assert!(gateway.sent.iter().all(|c| c == &gateway.sent[0]));
    assert_eq!(counts.matched, 1);
    assert_eq!(rig.journal_lines()[0]["steps"][0]["http"], 200);

    // Never finishing within the retries is "unreachable", not a silent skip.
    let rig = Rig::new();
    rig.write(&[open_shift(1)]);
    let stop = rig
        .pass(&mut Fake::new(|_: &Value| {
            Ok(Reply {
                status: 202,
                body: json!({"ok": false}),
                retry_after: None,
            })
        }))
        .expect_err("must stop");
    assert!(
        matches!(stop, Stop::GatewayUnreachable { ref reason, .. } if reason == "still in progress (202)"),
        "{stop:?}"
    );
}

/// A document waiting for a person's ruling is an answer: asked once, journalled with its code, and
/// the run goes on.
#[test]
fn a_document_waiting_for_a_ruling_is_an_answer_and_the_run_goes_on() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), sale(3)]);
    let mut sales = 0;
    let mut gateway = Fake::new(|command: &Value| {
        if command["command_type"] == "SELL" {
            sales += 1;
            if sales == 1 {
                return Ok(Reply {
                    status: 202,
                    body: json!({"ok": false, "error_code": "AWAITS_OPERATOR_RULING"}),
                    retry_after: None,
                });
            }
        }
        accepts_everything(command)
    });

    rig.pass(&mut gateway).expect("pass");

    assert_eq!(gateway.kinds(), ["SHIFT_OPEN", "SELL", "SELL"]);
    let step = &rig.journal_lines()[1]["steps"][0];
    assert_eq!(
        (&step["http"], &step["error_code"]),
        (&json!(202), &json!("AWAITS_OPERATOR_RULING"))
    );
}

#[test]
fn a_line_the_tee_has_not_finished_writing_is_left_for_the_next_pass() {
    let rig = Rig::new();
    let unfinished = sale(2);
    std::fs::write(
        rig.spool(),
        format!(
            "{}\n{}",
            open_shift(1),
            &unfinished[..unfinished.len() - 20]
        ),
    )
    .unwrap();
    let mut gateway = Fake::new(accepts_everything);

    let counts = rig.pass(&mut gateway).expect("pass");

    assert_eq!(gateway.kinds(), ["SHIFT_OPEN"]);
    assert_eq!(counts.unreadable, 0);
    assert_eq!(rig.saved_state().done.get("calls-20261207.jsonl"), Some(&1));

    // The tee finishes the line: the next pass sends it — once.
    rig.write(&[open_shift(1), unfinished]);
    let mut gateway = Fake::new(accepts_everything);
    rig.pass(&mut gateway).expect("pass");
    assert_eq!(gateway.kinds(), ["SELL"]);
}

// ── when the gateway disagrees ───────────────────────────────────────────────────────────────

#[test]
fn a_refusal_is_a_divergence_in_the_journal_and_the_run_goes_on() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), z_report(3, "0")]);
    let mut gateway = Fake::new(|command: &Value| {
        if command["command_type"] == "SELL" {
            refusal(422, "SUM_NOT_DIVISIBLE")
        } else {
            accepts_everything(command)
        }
    });

    let counts = rig
        .pass(&mut gateway)
        .expect("a refusal does not stop the run");

    assert_eq!(gateway.kinds(), ["SHIFT_OPEN", "SELL", "Z_REPORT"]);
    assert_eq!(
        counts,
        Counts {
            matched: 2,
            diverged: 1,
            rehearsed: 0,
            not_mirrored: 0,
            ignored: 0,
            unreadable: 0
        }
    );
    let journal = rig.journal_lines();
    assert_eq!(journal[1]["result"], "diverged");
    assert_eq!(
        journal[1]["steps"][0],
        json!({
            "command_type": "SELL", "idempotency_key": key(2), "http": 422, "ok": false,
            "error_code": "SUM_NOT_DIVISIBLE", "error_message": "refused",
        })
    );
    assert_eq!(journal[2]["result"], "match");
}

#[test]
fn an_empty_drawer_or_a_refused_x_report_sends_no_cash_out_but_still_closes_the_shift() {
    // Empty drawer.
    let rig = Rig::new();
    rig.write(&[open_shift(1), z_report(2, "1")]);
    let mut empty = Fake::new(|command: &Value| {
        if command["command_type"] == "X_REPORT" {
            Ok(Reply {
                status: 200,
                body: json!({"ok": true, "cash_on_hand_kop": 0}),
                retry_after: None,
            })
        } else {
            accepts_everything(command)
        }
    });
    let counts = rig.pass(&mut empty).expect("pass");
    assert_eq!(empty.kinds(), ["SHIFT_OPEN", "X_REPORT", "Z_REPORT"]);
    assert_eq!(counts.matched, 2);

    // The gateway refuses the X report: no amount is known, nothing is taken out, the shift
    // is still closed, and the call is a divergence.
    let rig = Rig::new();
    rig.write(&[open_shift(1), z_report(2, "1")]);
    let mut refused = Fake::new(|command: &Value| {
        if command["command_type"] == "X_REPORT" {
            refusal(503, "NODE_BLOCKED")
        } else {
            accepts_everything(command)
        }
    });
    let counts = rig.pass(&mut refused).expect("pass");
    assert_eq!(refused.kinds(), ["SHIFT_OPEN", "X_REPORT", "Z_REPORT"]);
    assert_eq!(
        counts,
        Counts {
            matched: 1,
            diverged: 1,
            rehearsed: 0,
            not_mirrored: 0,
            ignored: 0,
            unreadable: 0
        }
    );
    assert_eq!(
        rig.journal_lines()[1]["steps"][0]["error_code"],
        "NODE_BLOCKED"
    );
}

#[test]
fn calls_that_are_not_mirrored_are_journalled_with_their_code_and_nothing_is_sent_for_them() {
    let rig = Rig::new();
    let unmapped = line(
        2,
        "OpenShift",
        "<InputParameters><Parameters FN='4000999999' OperatorID='1'/></InputParameters>",
    );
    rig.write(&[
        open_shift(1),
        unmapped,
        "{\"v\":1,\"broken\":true}".to_owned(),
    ]);
    let mut gateway = Fake::new(accepts_everything);

    let counts = rig.pass(&mut gateway).expect("pass");

    assert_eq!(gateway.kinds(), ["SHIFT_OPEN"]);
    assert_eq!(
        counts,
        Counts {
            matched: 1,
            diverged: 0,
            rehearsed: 0,
            not_mirrored: 1,
            ignored: 0,
            unreadable: 1
        }
    );
    let journal = rig.journal_lines();
    assert_eq!(journal[1]["result"], "not_mirrored");
    assert_eq!(journal[1]["code"], "FN_NOT_MAPPED");
    assert_eq!(rig.saved_state().done.get("calls-20261207.jsonl"), Some(&3));
}

#[test]
fn a_spool_of_a_newer_format_stops_the_run_at_that_line() {
    let rig = Rig::new();
    rig.write(&[
        open_shift(1),
        "{\"v\":2,\"verb\":\"X\"}".to_owned(),
        sale(3),
    ]);
    let mut gateway = Fake::new(accepts_everything);

    let stop = rig.pass(&mut gateway).expect_err("must stop");

    assert!(matches!(stop, Stop::Spool { line: 2, .. }), "{stop:?}");
    assert_eq!(stop.to_string(), "calls-20261207.jsonl:2: spool format version 2 is not supported (this program reads version 1)");
    assert_eq!(gateway.kinds(), ["SHIFT_OPEN"]);
    assert_eq!(rig.saved_state().done.get("calls-20261207.jsonl"), Some(&1));
}

// ── who the gateway is told ──────────────────────────────────────────────────────────────────

#[test]
fn a_mapped_cashier_is_used_for_the_whole_shift_including_who_closes_it() {
    let mut rig = Rig::new();
    rig.config
        .cashier_map
        .insert(CASHIER.to_owned(), "3987654321".to_owned());
    rig.write(&[open_shift(1), sale(2), z_report(3, "0")]);
    let mut gateway = Fake::new(accepts_everything);

    rig.pass(&mut gateway).expect("pass");

    assert!(
        gateway.sent.iter().all(|c| c["cashier_id"] == "3987654321"),
        "{:?}",
        gateway.sent
    );
    // The same person opened and closed: no "closed by somebody else" note.
    assert_eq!(rig.journal_lines()[2]["notes"], json!([]));
}

// ── files ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn spool_files_are_the_calls_files_of_the_folder_oldest_day_first() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "calls-20261208.jsonl",
        "calls-20261207.jsonl",
        "calls-20261210.JSONL",
        "notes.txt",
        "calls-20261209.jsonl.tmp",
        "other-20261201.jsonl",
    ] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }

    let names: Vec<String> = spool_files(dir.path())
        .unwrap()
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();

    assert_eq!(
        names,
        [
            "calls-20261207.jsonl",
            "calls-20261208.jsonl",
            "calls-20261210.JSONL"
        ]
    );
    assert!(matches!(
        spool_files(Path::new("/no/such/prro-mirror-folder")),
        Err(Stop::Io { .. })
    ));
}

#[test]
fn a_damaged_state_file_stops_the_run_and_says_what_to_do() {
    let rig = Rig::new();
    rig.write(&[open_shift(1)]);
    std::fs::write(rig.state(), "{ not json").unwrap();
    let mut gateway = Fake::new(accepts_everything);

    let stop = rig.pass(&mut gateway).expect_err("must stop");

    assert!(
        stop.to_string().contains("the state file is damaged"),
        "{stop}"
    );
    assert!(gateway.sent.is_empty());
}

// ── the real HTTP client ─────────────────────────────────────────────────────────────────────

/// A one-request HTTP server: answers `status` + `body`, returns the request it received.
fn serve_once(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let n = stream.read(&mut buffer).unwrap();
            request.extend_from_slice(&buffer[..n]);
            let text = String::from_utf8_lossy(&request);
            if let Some(head_end) = text.find("\r\n\r\n") {
                let length = text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= head_end + 4 + length || n == 0 {
                    break;
                }
            }
        }
        stream.write_all(response.as_bytes()).unwrap();
        String::from_utf8_lossy(&request).into_owned()
    });
    (base, handle)
}

#[test]
fn the_http_gateway_posts_json_to_the_webcheck_ingress_and_reads_a_refusal_as_an_answer() {
    let command =
        json!({"command_type": "SELL", "idempotency_key": "k-1", "payload": {"name": "Хліб"}});

    let (base, server) = serve_once("200 OK", r#"{"ok":true,"fiscal_id":"F-1"}"#);
    let reply = HttpGateway::new(&format!("{base}/"), Duration::from_secs(5))
        .post(&command)
        .expect("answer");
    assert_eq!(
        reply,
        Reply {
            status: 200,
            body: json!({"ok": true, "fiscal_id": "F-1"}),
            retry_after: None,
        }
    );
    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /v1/ingress/webcheck HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("content-type: application/json"),
        "{request}"
    );
    assert!(request.ends_with(&command.to_string()), "{request}");

    // A 422 is the gateway's answer, with its reason — not a transport failure.
    let (base, server) = serve_once(
        "422 Unprocessable Entity",
        r#"{"ok":false,"error_code":"NO_OPEN_SHIFT"}"#,
    );
    let reply = HttpGateway::new(&base, Duration::from_secs(5))
        .post(&command)
        .expect("answer");
    assert_eq!(reply.status, 422);
    assert_eq!(reply.body["error_code"], "NO_OPEN_SHIFT");
    server.join().unwrap();

    // An answer that is not JSON, and nobody listening, are transport failures.
    let (base, server) = serve_once("502 Bad Gateway", "<html>oops</html>");
    let err = HttpGateway::new(&base, Duration::from_secs(5))
        .post(&command)
        .unwrap_err();
    assert_eq!(err, "the gateway answered HTTP 502 without JSON");
    server.join().unwrap();
    assert!(
        HttpGateway::new("http://127.0.0.1:1", Duration::from_secs(2))
            .post(&command)
            .is_err()
    );
}

#[test]
fn a_state_file_that_cannot_be_read_is_not_mistaken_for_a_fresh_start() {
    let rig = Rig::new();
    rig.write(&[open_shift(1)]);
    // Something is there under the state file's name, and it is not a readable file.
    std::fs::create_dir(rig.state()).unwrap();
    let mut gateway = Fake::new(accepts_everything);

    let stop = rig.pass(&mut gateway).expect_err("must stop");

    assert!(
        matches!(stop, Stop::Io { ref path, .. } if *path == rig.state()),
        "{stop:?}"
    );
    assert!(gateway.sent.is_empty());
}

// ── rehearsal: WebCheck cannot work on this stand ────────────────────────────────────────────

fn refused(mut spool_line: String) -> String {
    spool_line = spool_line.replace("\"ret\":\"true\"", "\"ret\":\"false\"");
    assert!(spool_line.contains("\"ret\":\"false\""));
    spool_line
}

#[test]
fn in_a_rehearsal_calls_webcheck_refused_are_sent_too_and_journalled_as_rehearsal() {
    let mut rig = Rig::new();
    rig.config.include_refused = true;
    rig.write(&[
        refused(open_shift(1)),
        refused(sale(2)),
        refused(z_report(3, "0")),
    ]);
    let mut gateway = Fake::new(|command: &Value| {
        if command["command_type"] == "SELL" {
            refusal(422, "CASH_CAP_EXCEEDED")
        } else {
            accepts_everything(command)
        }
    });

    let counts = rig.pass(&mut gateway).expect("pass");

    // The refused shift open still opens the shift for what follows.
    assert_eq!(gateway.kinds(), ["SHIFT_OPEN", "SELL", "Z_REPORT"]);
    assert!(gateway.sent.iter().all(|c| c["cashier_id"] == CASHIER));
    assert_eq!(
        counts,
        Counts {
            matched: 0,
            diverged: 0,
            rehearsed: 3,
            not_mirrored: 0,
            ignored: 0,
            unreadable: 0
        }
    );
    let journal = rig.journal_lines();
    assert!(journal
        .iter()
        .all(|r| r["result"] == "rehearsal" && r["webcheck_accepted"] == false));
    assert_eq!(journal[0]["gateway_accepted"], true);
    assert_eq!(journal[1]["gateway_accepted"], false);
    assert_eq!(journal[1]["steps"][0]["error_code"], "CASH_CAP_EXCEEDED");
}

#[test]
fn without_the_rehearsal_flag_a_refused_call_is_never_sent_and_one_that_threw_never_is_at_all() {
    let rig = Rig::new();
    rig.write(&[refused(open_shift(1))]);
    let mut gateway = Fake::new(accepts_everything);
    let counts = rig.pass(&mut gateway).expect("pass");
    assert!(gateway.sent.is_empty());
    assert_eq!(counts.not_mirrored, 1);
    assert_eq!(rig.journal_lines()[0]["code"], "WEBCHECK_REFUSED");

    // Even in a rehearsal, a call that threw is not sent: there is no telling what it did.
    let mut rig = Rig::new();
    rig.config.include_refused = true;
    let threw = open_shift(1)
        .replace("\"ret\":\"true\"", "\"ret\":null")
        .replace("\"error\":null", "\"error\":\"System.Exception: x\"");
    assert!(threw.contains("System.Exception") && threw.contains("\"ret\":null"));
    rig.write(&[threw]);
    let mut gateway = Fake::new(accepts_everything);
    let counts = rig.pass(&mut gateway).expect("pass");
    assert!(gateway.sent.is_empty());
    assert_eq!(counts.not_mirrored, 1);
}

#[test]
fn an_accepted_call_in_a_rehearsal_is_still_compared() {
    let mut rig = Rig::new();
    rig.config.include_refused = true;
    rig.write(&[open_shift(1), refused(sale(2))]);

    let counts = rig.pass(&mut Fake::new(accepts_everything)).expect("pass");

    assert_eq!(
        counts,
        Counts {
            matched: 1,
            diverged: 0,
            rehearsed: 1,
            not_mirrored: 0,
            ignored: 0,
            unreadable: 0
        }
    );
    let journal = rig.journal_lines();
    assert_eq!(journal[0]["result"], "match");
    assert_eq!(journal[0]["webcheck_accepted"], true);
    assert_eq!(journal[1]["result"], "rehearsal");
}

// ── a return of a mirrored sale ──────────────────────────────────────────────────────────────

/// WebCheck's status answer, as 1C asks it after a receipt.
fn status_line(n: u64, check_id: &str) -> String {
    json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
        "verb": "StatusBarXML", "args": [],
        "ret": format!("<OutputParameters><Parameters Err='0' FN='{PROD_FN}' CheckID='{check_id}'/></OutputParameters>"),
        "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn return_line(n: u64, original: &str) -> String {
    line(
        n,
        "FiscalReceipt",
        &format!("<check fn=\"{PROD_FN}\" operationtype=\"1\" idcancel=\"{original}\"><good code=\"42\" name=\"SecretBread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>"),
    )
}

#[test]
fn a_return_is_sent_with_the_gateways_number_of_the_sale_it_returns() {
    let rig = Rig::new();
    rig.write(&[
        open_shift(1),
        sale(2),
        status_line(3, "3040412345"),
        return_line(4, "3040412345"),
    ]);
    let mut gateway = Fake::new(accepts_everything);

    rig.pass(&mut gateway).expect("the day is sent");

    assert_eq!(gateway.kinds(), ["SHIFT_OPEN", "SELL", "RETURN"]);
    // The stand-in gateway issued the sale as "F-SELL"; that — not WebCheck's 3040412345 —
    // is what the return names.
    assert_eq!(gateway.sent[1]["return_check_number"], Value::Null);
    assert_eq!(gateway.sent[2]["return_check_number"], "F-SELL");
    assert_eq!(
        rig.saved_state().fiscal_ids,
        [("3040412345".to_owned(), "F-SELL".to_owned())]
    );
}

#[test]
fn the_pairing_survives_a_restart_of_the_mirror() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), status_line(3, "3040412345")]);
    rig.pass(&mut Fake::new(accepts_everything))
        .expect("first run");

    // The mirror is started again later; the return arrives then.
    rig.write(&[
        open_shift(1),
        sale(2),
        status_line(3, "3040412345"),
        return_line(4, "3040412345"),
    ]);
    let mut gateway = Fake::new(accepts_everything);
    rig.pass(&mut gateway).expect("second run");

    assert_eq!(gateway.kinds(), ["RETURN"]);
    assert_eq!(gateway.sent[0]["return_check_number"], "F-SELL");
}

#[test]
fn a_sale_the_gateway_refused_or_webcheck_refused_leaves_nothing_to_refer_to() {
    // The gateway refused the sale: there is no gateway receipt to name.
    let rig = Rig::new();
    rig.write(&[
        open_shift(1),
        sale(2),
        status_line(3, "3040412345"),
        return_line(4, "3040412345"),
    ]);
    let mut gateway = Fake::new(|command: &Value| {
        if command["command_type"] == "SELL" {
            refusal(422, "SUM_NOT_DIVISIBLE")
        } else {
            accepts_everything(command)
        }
    });
    rig.pass(&mut gateway).expect("sent");
    assert_eq!(gateway.sent[2]["command_type"], "RETURN");
    assert_eq!(gateway.sent[2]["return_check_number"], Value::Null);
    assert!(rig.saved_state().fiscal_ids.is_empty());

    // WebCheck refused the sale (rehearsal: it is mirrored all the same): WebCheck issued no
    // number, so a `CheckID` seen later is some other receipt's.
    let mut rig = Rig::new();
    rig.config.include_refused = true;
    let refused_sale = sale(2).replace("\"ret\":\"true\"", "\"ret\":\"false\"");
    assert!(refused_sale.contains("\"ret\":\"false\""));
    rig.write(&[open_shift(1), refused_sale, status_line(3, "3040412345")]);
    let mut gateway = Fake::new(accepts_everything);
    rig.pass(&mut gateway).expect("sent");
    assert_eq!(gateway.kinds(), ["SHIFT_OPEN", "SELL"]);
    let state = rig.saved_state();
    assert!(state.fiscal_ids.is_empty() && state.awaiting_check_id.is_empty());
}

// ── the same through the equipment add-in ────────────────────────────────────────────────────

/// An `AddIn.Call` line: method number, the name 1C used, the parameters; `out` = the
/// parameters after the call.
fn add_in_line(n: u64, method: u32, out: &[&str]) -> String {
    let mut args = vec![json!(method.to_string()), Value::Null];
    args.extend(out.iter().map(|_| json!("")));
    json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
        "verb": "AddIn.Call", "args": args, "out": out, "ret": "true", "error": null,
        "elapsed_ms": 5,
    })
    .to_string()
}

fn add_in_receipt(n: u64, check_attrs: &str, webcheck_number: &str) -> String {
    let built = format!(
        "<check fn=\"{PROD_FN}\" {check_attrs}><good code=\"42\" name=\"SecretBread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>"
    );
    add_in_line(
        n,
        14,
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
fn a_return_through_the_add_in_names_the_gateways_number_of_the_sale() {
    let rig = Rig::new();
    let shift = format!(
        "<inputparameters><parameters fn='{PROD_FN}' operatorid='{CASHIER}'/></inputparameters>"
    );
    rig.write(&[
        add_in_line(1, 5, &[PROD_FN, &shift, "<OutputParameters/>", "0", "0"]),
        add_in_receipt(2, "operationtype=\"0\"", "3040412345"),
        // No StatusBarXML in between: the add-in handed the number back in the call.
        add_in_receipt(
            3,
            "operationtype=\"1\" idcancel=\"3040412345\"",
            "3040412399",
        ),
    ]);
    let mut gateway = Fake::new(accepts_everything);

    rig.pass(&mut gateway).expect("the day is sent");

    assert_eq!(gateway.kinds(), ["SHIFT_OPEN", "SELL", "RETURN"]);
    assert_eq!(gateway.sent[2]["return_check_number"], "F-SELL");
    let state = rig.saved_state();
    // Both receipts are paired — the return is itself a receipt with a number.
    assert_eq!(
        state.fiscal_ids,
        [
            ("3040412345".to_owned(), "F-SELL".to_owned()),
            ("3040412399".to_owned(), "F-RETURN".to_owned()),
        ]
    );
    assert!(state.awaiting_check_id.is_empty());
}

#[test]
fn a_register_with_its_own_address_is_posted_there_and_every_other_to_the_default_one() {
    use prro_webcheck_mirror::run::HttpGateway;
    let gateway = HttpGateway::new("http://127.0.0.1:18080/", std::time::Duration::from_secs(1))
        .with_register("4000000002", "http://127.0.0.1:18081")
        .with_register("4000000003", "http://10.0.0.7:9000/");

    let url = |fiscal_number: &str| {
        gateway
            .url_for(&serde_json::json!({"fiscal_number": fiscal_number}))
            .to_owned()
    };
    assert_eq!(
        url("4000000001"),
        "http://127.0.0.1:18080/v1/ingress/webcheck"
    );
    assert_eq!(
        url("4000000002"),
        "http://127.0.0.1:18081/v1/ingress/webcheck"
    );
    assert_eq!(
        url("4000000003"),
        "http://10.0.0.7:9000/v1/ingress/webcheck"
    );
    // A command that names no register goes to the default address.
    assert_eq!(
        gateway.url_for(&serde_json::json!({})),
        "http://127.0.0.1:18080/v1/ingress/webcheck"
    );
}

// ── the heartbeat ────────────────────────────────────────────────────────────────────────────

fn kinds_of(heartbeat: &Heartbeat) -> Vec<String> {
    heartbeat.errors().into_iter().map(|e| e.kind).collect()
}

fn heartbeat_file(heartbeat: &Heartbeat) -> Value {
    serde_json::from_slice(&std::fs::read(heartbeat.path()).unwrap()).unwrap()
}

#[test]
fn the_heartbeat_counts_what_the_journal_says_what_was_posted_and_each_error_by_its_kind() {
    let rig = Rig::new();
    let unmapped = line(
        3,
        "OpenShift",
        "<InputParameters><Parameters FN='4000999999' OperatorID='1'/></InputParameters>",
    );
    rig.write(&[
        open_shift(1),
        sale(2),
        unmapped,
        "{\"v\":1,\"broken\":true}".to_owned(),
        line(5, "StatusBarXML", ""),
        // WebCheck accepted it, the translator cannot read it: a translator gap.
        line(6, "FiscalReceipt", "<check"),
    ]);
    let mut shift_opens = 0;
    let mut gateway = Fake::new(|command: &Value| match command["command_type"].as_str() {
        // Still working the first time: asked again with the same key.
        Some("SHIFT_OPEN") => {
            shift_opens += 1;
            if shift_opens == 1 {
                Ok(Reply {
                    status: 202,
                    body: json!({"ok": false}),
                    retry_after: None,
                })
            } else {
                accepts_everything(command)
            }
        }
        Some("SELL") => refusal(500, "INTERNAL"),
        _ => accepts_everything(command),
    });
    let beat_dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(beat_dir.path()).unwrap();

    let counts = rig
        .pass_beating(&mut gateway, Some(&heartbeat))
        .expect("pass");

    assert_eq!(counts.matched, 1);
    assert_eq!(counts.diverged, 1);
    heartbeat.write().unwrap();
    let file = heartbeat_file(&heartbeat);
    assert_eq!(
        file["counters"],
        json!({
            "passes": 1,
            "match": 1,
            "diverged": 1,
            "not_mirrored": 2,
            "not_mirrored.FN_NOT_MAPPED": 1,
            "not_mirrored.XML_NOT_WELL_FORMED": 1,
            "unreadable_lines": 1,
            "ignored": 1,
            "commands_posted": 3,
            "retries": 1,
            "gateway_5xx": 1,
            "spool_lines_pending": 0,
            "stopped": 0,
            // The diverged sale by the gateway's code and by WebCheck's call.
            "diverged.INTERNAL": 1,
            "diverged_verb.FiscalReceipt": 1,
        })
    );
    assert_eq!(
        kinds_of(&heartbeat),
        [
            "gateway_5xx",
            "diverged",
            "spool_unreadable_line",
            "translation_gap"
        ]
    );
    let errors = heartbeat.errors();
    assert_eq!(
        errors[0].text,
        format!("HTTP 500 to SELL {}: INTERNAL: refused", key(2))
    );
    assert_eq!(
        errors[1].text,
        format!(
            "FiscalReceipt {}: WebCheck accepted; the gateway refused SELL (step 1 of 1): HTTP 500 INTERNAL: refused",
            key(2)
        )
    );
    assert!(
        errors[2]
            .text
            .starts_with("calls-20261207.jsonl:4: malformed spool line"),
        "{}",
        errors[2].text
    );
    assert!(
        errors[3].text.starts_with(
            "call 2026-12-07T10:30:15.1230000+02:00:4242:6 FiscalReceipt: XML_NOT_WELL_FORMED: "
        ),
        "{}",
        errors[3].text
    );
    // The file was written at each error, not only when asked.
    assert_eq!(file["last_errors"].as_array().unwrap().len(), 4);
}

#[test]
fn an_unreachable_gateway_is_in_the_heartbeat_with_the_lines_still_waiting() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), sale(3)]);
    let mut gateway = Fake::new(|command: &Value| {
        if command["command_type"] == "SELL" {
            Err("connection refused".to_owned())
        } else {
            accepts_everything(command)
        }
    });
    let beat_dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(beat_dir.path()).unwrap();

    let stop = rig
        .pass_beating(&mut gateway, Some(&heartbeat))
        .expect_err("must stop");

    let counters = heartbeat.counters();
    assert_eq!(counters["match"], 1);
    // One shift open; the sale three times (the rig's retry), then given up.
    assert_eq!(counters["commands_posted"], 4);
    assert_eq!(counters["retries"], 2);
    // The tee is two lines ahead of the gateway.
    assert_eq!(counters["spool_lines_pending"], 2);
    let errors = heartbeat.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, "gateway_unreachable");
    assert_eq!(errors[0].text, stop.to_string());
    assert!(errors[0].text.contains("connection refused"));
    // Written at once, with the error in it.
    assert_eq!(
        heartbeat_file(&heartbeat)["last_errors"][0]["kind"],
        "gateway_unreachable"
    );
}

#[test]
fn every_file_problem_that_stops_the_run_is_in_the_heartbeat_with_its_kind() {
    type Setup = fn(&Rig);
    let cases: [(&str, Setup, &str); 4] = [
        (
            "spool of a newer format",
            |rig| rig.write(&[open_shift(1), "{\"v\":2,\"verb\":\"X\"}".to_owned()]),
            "spool_newer_format",
        ),
        (
            "journal is a folder",
            |rig| {
                rig.write(&[open_shift(1)]);
                std::fs::create_dir(rig.journal()).unwrap();
            },
            "journal_write_failed",
        ),
        (
            "state file cannot be replaced",
            |rig| {
                rig.write(&[open_shift(1)]);
                let mut temporary = rig.state().into_os_string();
                temporary.push(".tmp");
                std::fs::create_dir(temporary).unwrap();
            },
            "state_write_failed",
        ),
        (
            "state file damaged",
            |rig| {
                rig.write(&[open_shift(1)]);
                std::fs::write(rig.state(), "{not json").unwrap();
            },
            "state_read_failed",
        ),
    ];
    for (what, setup, expected) in cases {
        let rig = Rig::new();
        setup(&rig);
        let beat_dir = tempfile::tempdir().unwrap();
        let heartbeat = Heartbeat::new(beat_dir.path()).unwrap();

        let stop = rig
            .pass_beating(&mut Fake::new(accepts_everything), Some(&heartbeat))
            .expect_err(what);

        let errors = heartbeat.errors();
        assert_eq!(kinds_of(&heartbeat), [expected], "{what}");
        assert_eq!(errors[0].text, stop.to_string(), "{what}");
        let counters = heartbeat.counters();
        match expected {
            "journal_write_failed" => assert_eq!(counters["journal_writes_failed"], 1),
            "state_write_failed" => assert_eq!(counters["state_writes_failed"], 1),
            _ => {}
        }
    }
}

#[test]
fn without_a_heartbeat_nothing_is_written_anywhere() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2)]);

    rig.pass(&mut Fake::new(accepts_everything)).expect("pass");

    let mut names: Vec<String> = std::fs::read_dir(rig.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "calls-20261207.jsonl",
            "mirror.journal.jsonl",
            "mirror.state.json"
        ]
    );
}
