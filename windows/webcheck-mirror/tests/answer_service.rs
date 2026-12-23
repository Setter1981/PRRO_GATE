//! The answering service against a gateway on the loopback: the three outcomes of a document,
//! what becomes of one whose outcome was not known, restarts, and what never leaves the service.
//! Every register, person and sum here is invented.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prro_webcheck_mirror::answer_service::{serve, Engine, Settings, Timing};
use prro_webcheck_mirror::spool;
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const FN: &str = "4000000001";
const GW_FN: &str = "4000000002";
const CASHIER: &str = "3123456789";
const CASHIER_NAME: &str = "Петренко Марія";
const SECRET: &str = "qwerty-secret";

// ── a gateway on the loopback ───────────────────────────────────────────────

/// What the stub does with a POST, by the order it came in; the last one repeats.
#[derive(Clone)]
enum Say {
    Issued,
    Refuse(u16, &'static str),
    InProgress,
    /// Take the whole command and hang up.
    HangUp,
    Garbage,
}

struct Gateway {
    base: String,
    /// Every command POSTed, in order.
    posted: Arc<Mutex<Vec<Value>>>,
    script: Arc<Mutex<Vec<Say>>>,
    shift: Arc<Mutex<&'static str>>,
}

impl Gateway {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gateway = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            posted: Arc::default(),
            script: Arc::new(Mutex::new(vec![Say::Issued])),
            shift: Arc::new(Mutex::new("OPENED")),
        };
        let posted = Arc::clone(&gateway.posted);
        let script = Arc::clone(&gateway.script);
        let shift = Arc::clone(&gateway.shift);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some((head, body)) = read_message(&mut stream) else {
                    continue;
                };
                let mut words = head.split_whitespace();
                let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let (status, answer) = match (method, path) {
                    ("POST", "/v1/ingress/webcheck?print=1") => {
                        let command: Value = serde_json::from_str(&body).unwrap();
                        let mut posted = posted.lock().unwrap();
                        // A document is known by its key: the same key, the same document.
                        let number = posted
                            .iter()
                            .position(|c| c["idempotency_key"] == command["idempotency_key"])
                            .unwrap_or(posted.len());
                        posted.push(command.clone());
                        let say = {
                            let mut script = script.lock().unwrap();
                            if script.len() > 1 {
                                script.remove(0)
                            } else {
                                script[0].clone()
                            }
                        };
                        match say {
                            Say::HangUp => continue,
                            Say::Garbage => (200, "<html>not the gateway</html>".to_owned()),
                            Say::InProgress => (
                                202,
                                json!({"ok": false, "error_code": "IN_PROGRESS", "error_message": "retry"}).to_string(),
                            ),
                            Say::Refuse(status, code) => (
                                status,
                                json!({"ok": false, "error_code": code, "error_message": "відмова"}).to_string(),
                            ),
                            Say::Issued => (200, issued(&command, number).to_string()),
                        }
                    }
                    ("GET", path) if path == format!("/v1/status/{GW_FN}") => (
                        200,
                        json!({"node_mode": "ONLINE", "shift_state": *shift.lock().unwrap(),
                               "next_local_number": 43, "next_z_report_number": 7,
                               "offline_backlog": 0}).to_string(),
                    ),
                    ("GET", path) if path == format!("/v1/print/{GW_FN}?last_z=1") => (
                        200,
                        json!({"ok": true, "print": {"width_chars": 42}}).to_string(),
                    ),
                    _ => (404, json!({"ok": false, "error_code": "DOCUMENT_NOT_FOUND", "error_message": "немає"}).to_string()),
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 1\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                );
            }
        });
        gateway
    }

    fn says(&self, script: &[Say]) {
        *self.script.lock().unwrap() = script.to_vec();
    }

    fn posted(&self) -> Vec<Value> {
        self.posted.lock().unwrap().clone()
    }

    /// The keys POSTed, in order.
    fn keys(&self) -> Vec<String> {
        self.posted()
            .iter()
            .map(|c| c["idempotency_key"].as_str().unwrap().to_owned())
            .collect()
    }

    fn forget(&self) {
        self.posted.lock().unwrap().clear();
    }
}

fn issued(command: &Value, number: usize) -> Value {
    let mut answer = json!({"ok": true, "document_state": "ACK", "fiscal_id": format!("F-{number}"),
        "print": {"kind": "SALE", "check_link": format!("https://example.test/F-{number}"), "width_chars": 42}});
    if command["command_type"] == "Z_REPORT" {
        answer["report_xml"] = json!(format!(
            "<RQ><DAT FN=\"{GW_FN}\"><Z NO=\"7\"><NC NI=\"4\" NO=\"1\"/></Z></DAT></RQ>"
        ));
    }
    if command["command_type"] == "X_REPORT" {
        answer = json!({"ok": true, "cash_on_hand_kop": 0, "turnover": {}});
    }
    answer
}

fn read_message(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = stream.read(&mut buffer).ok()?;
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..at]).into_owned();
            let length = head
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= at + 4 + length {
                return Some((head, String::from_utf8_lossy(&bytes[at + 4..]).into_owned()));
            }
        }
        if read == 0 {
            return None;
        }
    }
}

// ── the service ─────────────────────────────────────────────────────────────

/// Short waits; the rules are the same.
fn quick() -> Timing {
    Timing {
        wait: Duration::from_millis(400),
        poll: Duration::from_millis(50),
        busy: Duration::from_millis(300),
        ask: Duration::from_secs(5),
        read: Duration::from_secs(5),
        lock: Duration::from_millis(200),
    }
}

struct Service {
    base: String,
    session: String,
    ts_session: Option<u32>,
    n: u64,
}

fn start(folder: &Path, gateway: &str) -> Service {
    let mut config = Config::new();
    config.fn_map.insert(FN.to_owned(), GW_FN.to_owned());
    let engine = Engine::new(&Settings {
        gateway: gateway.to_owned(),
        gateway_by_register: BTreeMap::new(),
        config,
        state: folder.join("state.json"),
        journal_dir: folder.join("journal"),
        timing: quick(),
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let engine = Arc::new(engine);
    std::thread::spawn(move || serve(&engine, &listener));
    Service {
        base,
        session: "11111111-aaaa-bbbb-cccc-000000000001".to_owned(),
        ts_session: None,
        n: 0,
    }
}

impl Service {
    fn call(&mut self, method: u32, params: Value) -> Value {
        self.n += 1;
        let mut request = json!({"v": 1, "session": self.session, "pid": 4242, "n": self.n,
                                 "method": method, "name": null, "params": params});
        if let Some(ts_session) = self.ts_session {
            request["ts_session"] = json!(ts_session);
        }
        let response = ureq::post(&format!("{}/v1/addin/call", self.base))
            .set("Content-Type", "application/json")
            .send_string(&request.to_string())
            .unwrap();
        serde_json::from_str(&response.into_string().unwrap()).unwrap()
    }

    /// `SetParameter("fn", …)` and `Open`.
    fn connect(&mut self) {
        assert_eq!(self.call(0, json!(["fn", FN]))["ret"], true);
        assert_eq!(self.call(2, json!([""]))["ret"], true);
    }

    fn open_shift(&mut self) -> Value {
        let xml = format!("<InputParameters><Parameters CashierName=\"{CASHIER_NAME}\" CashierVATIN=\"{CASHIER}\"/></InputParameters>");
        self.call(5, json!(["id", xml, "", 0, ""]))
    }

    fn sell(&mut self, sum: &str) -> Value {
        let xml = format!(
            "<CheckPackage><Parameters PaymentType=\"1\"/><Positions><FiscalString Name=\"Хліб Таємний\" Quantity=\"1\" Price=\"{sum}\" SumWithDiscount=\"{sum}\" Tax=\"20\"/></Positions><Payments Cash=\"{sum}\"/></CheckPackage>"
        );
        self.call(14, json!(["id", false, xml, 0, 0, "", ""]))
    }

    fn last_error(&mut self) -> (i64, String) {
        let reply = self.call(3, json!([""]));
        (
            reply["ret"].as_i64().unwrap(),
            reply["params"][0].as_str().unwrap().to_owned(),
        )
    }

    fn state(&self) -> Value {
        let response = ureq::get(&format!("{}/v1/addin/state", self.base))
            .call()
            .unwrap();
        serde_json::from_str(&response.into_string().unwrap()).unwrap()
    }
}

/// A gateway and a connected service with its shift open; the stub's log is empty.
fn ready(folder: &Path) -> (Gateway, Service) {
    let gateway = Gateway::start();
    let mut service = start(folder, &gateway.base);
    service.connect();
    assert_eq!(service.open_shift()["ret"], true);
    gateway.forget();
    (gateway, service)
}

fn journal(folder: &Path) -> Vec<Value> {
    let mut lines = Vec::new();
    for file in std::fs::read_dir(folder.join("journal")).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        lines.extend(
            text.lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap()),
        );
    }
    lines
}

const UNKNOWN: &str = "Результат невідомий: документ ще обробляється. Не повторюйте чек, зачекайте";

// ── a day ───────────────────────────────────────────────────────────────────

#[test]
fn a_shift_from_its_opening_to_its_z() {
    let folder = tempfile::tempdir().unwrap();
    let gateway = Gateway::start();
    let mut service = start(folder.path(), &gateway.base);
    service.connect();

    let opened = service.open_shift();
    assert_eq!(opened["ret"], true);
    assert_eq!(opened["params"][3], 7);
    assert_eq!(opened["params"][4], "F-0");
    let sold = service.sell("25.00");
    assert_eq!(sold["ret"], true);
    assert_eq!(sold["error"], Value::Null);
    assert_eq!(sold["params"][0], FN);
    assert_eq!(sold["params"][3], 42);
    assert_eq!(sold["params"][5], "F-1");
    assert_eq!(sold["params"][6], "https://example.test/F-1");
    assert_eq!(service.call(7, json!(["id", "", 100.5]))["ret"], true);
    assert_eq!(service.call(18, json!([FN, ""]))["ret"], true);
    assert_eq!(service.call(17, json!(["", 0]))["params"][1], 42);
    let status = service.call(13, json!(["", 0, 0, 0, ""]));
    assert_eq!(status["params"][3], 2);
    let closed = service.call(6, json!(["id", "", "", 0, ""]));
    assert_eq!(closed["ret"], true);
    assert_eq!(closed["params"][3], 7);
    assert!(closed["params"][2]
        .as_str()
        .unwrap()
        .contains("NumberOfChecks='5'"));

    let posted = gateway.posted();
    let kinds: Vec<&str> = posted
        .iter()
        .map(|c| c["command_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["SHIFT_OPEN", "SELL", "SERVICE_IN", "X_REPORT", "Z_REPORT"]
    );
    for command in &posted {
        assert_eq!(command["fiscal_number"], GW_FN);
        assert_eq!(command["cashier_id"], CASHIER);
    }
    // `wcanswer:<session>:<n>`: the opening was the session's third call.
    assert_eq!(gateway.keys()[0], format!("wcanswer:{}:3", service.session));
    // The Z closed the shift: whoever sells next must have opened it.
    assert_eq!(service.sell("1.00")["ret"], false);
    assert!(service.last_error().1.contains("CASHIER_UNKNOWN"));
}

#[test]
fn an_x_report_of_another_register_is_refused_and_not_asked() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    assert_eq!(service.call(18, json!(["4999999999", ""]))["ret"], false);
    assert_eq!(
        service.last_error(),
        (2, "Під'єднано інший фіскальний номер".to_owned())
    );
    assert!(gateway.posted().is_empty());
}

#[test]
fn the_windows_session_of_1c_is_shown_and_may_be_left_out() {
    let folder = tempfile::tempdir().unwrap();
    let gateway = Gateway::start();
    let mut service = start(folder.path(), &gateway.base);
    service.connect();
    assert_eq!(service.state()["sessions"][0]["ts_session"], Value::Null);
    service.ts_session = Some(3);
    service.connect();
    assert_eq!(service.state()["sessions"][0]["ts_session"], 3);
    assert_eq!(journal(folder.path()).last().unwrap()["ts_session"], 3);
}

#[test]
fn the_last_error_lives_until_the_next_call() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::Refuse(422, "NO_OPEN_SHIFT")]);
    assert_eq!(service.sell("1.00")["error"]["code"], 8);
    assert_eq!(
        service.last_error(),
        (8, "відмова (NO_OPEN_SHIFT)".to_owned())
    );
    assert_eq!(service.last_error().0, 8);
    service.call(12, json!(["", ""]));
    assert_eq!(service.last_error(), (0, String::new()));
}

// ── a document's three outcomes ─────────────────────────────────────────────

#[test]
fn a_refused_document_leaves_nothing_behind() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::Refuse(422, "CASH_CAP_EXCEEDED"), Say::Issued]);
    let refused = service.sell("1.00");
    assert_eq!(refused["ret"], false);
    assert_eq!(refused["error"]["text"], "відмова (CASH_CAP_EXCEEDED)");
    assert_eq!(service.state()["pending"], json!([]));
    assert_eq!(service.sell("1.00")["ret"], true);
    // Not asked about again: the second document is a fresh one.
    assert_eq!(gateway.keys().len(), 2);
    assert_ne!(gateway.keys()[0], gateway.keys()[1]);
}

#[test]
fn a_gateway_that_is_not_there_has_issued_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let (_, mut service) = ready(folder.path());
    // The same state, a port nobody listens on.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let nobody = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let mut other = start(folder.path(), &nobody);
    other.n = service.n;
    assert_eq!(other.sell("1.00")["ret"], false);
    assert_eq!(other.last_error(), (4, "Шлюз не відповідає".to_owned()));
    assert_eq!(other.state()["pending"], json!([]));
    assert_eq!(service.call(4, json!([""]))["ret"], true);
}

#[test]
fn a_gateway_being_updated_is_waited_for_and_then_given_up() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::Refuse(503, "GATEWAY_UPDATING"), Say::Issued]);
    assert_eq!(service.sell("1.00")["ret"], true);
    assert_eq!(gateway.keys()[0], gateway.keys()[1]);
    gateway.says(&[Say::Refuse(503, "GATEWAY_STARTING")]);
    let refused = service.sell("2.00");
    assert_eq!(refused["error"]["code"], 4);
    assert_eq!(service.state()["pending"], json!([]));
}

#[test]
fn a_document_in_progress_is_asked_about_under_its_own_key_until_it_is_issued() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::InProgress, Say::InProgress, Say::Issued]);
    assert_eq!(service.sell("1.00")["ret"], true);
    let keys = gateway.keys();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|key| *key == keys[0]));
    assert_eq!(service.state()["pending"], json!([]));
}

#[test]
fn an_outcome_not_known_is_said_so_and_remembered() {
    for lost in [Say::InProgress, Say::HangUp, Say::Garbage] {
        let folder = tempfile::tempdir().unwrap();
        let (gateway, mut service) = ready(folder.path());
        gateway.says(&[lost]);
        let answer = service.sell("1.00");
        assert_eq!(answer["ret"], false);
        assert_eq!(answer["error"]["text"], UNKNOWN);
        let state = service.state();
        let pending = &state["pending"][0];
        assert_eq!(pending["key"], gateway.keys()[0]);
        assert_eq!(pending["register"], FN);
        assert_eq!(pending["kind"], "SELL");
        assert_eq!(pending["outcome"], "unknown");
        // No receipt, no cashier.
        for private in ["Хліб", CASHIER, CASHIER_NAME, "Петренко"] {
            assert!(!state.to_string().contains(private), "{private}");
        }
    }
}

#[test]
fn a_gateway_that_keeps_breaking_leaves_an_orphan_and_blocks_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::Refuse(500, "SEND_INTERNAL")]);
    assert_eq!(
        service.sell("1.00")["error"]["text"],
        "відмова (SEND_INTERNAL)"
    );
    let keys = gateway.keys();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|key| *key == keys[0]));
    let state = service.state();
    assert_eq!(state["pending"], json!([]));
    assert_eq!(state["orphans"][0]["outcome"], "unknown");
    gateway.says(&[Say::Issued]);
    assert_eq!(service.sell("2.00")["ret"], true);

    // Broken once, and then known to be refused: its own reason, nothing kept.
    gateway.says(&[
        Say::Refuse(500, "SIGN_FAILED"),
        Say::Refuse(422, "INBOX_REJECTED"),
        Say::Issued,
    ]);
    assert_eq!(
        service.sell("3.00")["error"]["text"],
        "відмова (SIGN_FAILED)"
    );
    assert_eq!(service.state()["orphans"].as_array().unwrap().len(), 1);
}

// ── the call after an outcome not known ─────────────────────────────────────

/// A receipt of 1.00 whose outcome 1C was told is not known; the stub's log is empty.
fn with_pending(folder: &Path) -> (Gateway, Service, String) {
    let (gateway, mut service) = ready(folder);
    gateway.says(&[Say::HangUp]);
    assert_eq!(service.sell("1.00")["error"]["text"], UNKNOWN);
    let key = gateway.keys()[0].clone();
    gateway.forget();
    (gateway, service, key)
}

#[test]
fn the_same_receipt_repeated_is_one_document() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_pending(folder.path());
    gateway.says(&[Say::Issued]);
    let repeated = service.sell("1.00");
    assert_eq!(repeated["ret"], true);
    assert_eq!(repeated["params"][5], "F-0");
    // Exactly one document: nothing was posted under another key.
    assert_eq!(gateway.keys(), std::slice::from_ref(&key));
    let state = service.state();
    assert_eq!(
        (&state["pending"], &state["orphans"]),
        (&json!([]), &json!([]))
    );
    // And the next customer's same purchase is a document of its own.
    assert_eq!(service.sell("1.00")["ret"], true);
    assert_eq!(gateway.keys().len(), 2);
    assert_ne!(gateway.keys()[1], key);
}

#[test]
fn a_status_read_in_between_does_not_lose_the_repeated_receipt() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_pending(folder.path());
    gateway.says(&[Say::Issued]);
    assert_eq!(service.call(13, json!(["", 0, 0, 0, ""]))["ret"], true);
    assert_eq!(service.state()["pending"][0]["outcome"], "issued");
    assert_eq!(service.sell("1.00")["params"][5], "F-0");
    assert_eq!(gateway.keys(), [key]);
    assert_eq!(service.state()["orphans"], json!([]));
}

#[test]
fn another_receipt_after_an_issued_one_makes_it_an_orphan() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_pending(folder.path());
    gateway.says(&[Say::Issued]);
    let other = service.sell("2.00");
    assert_eq!(other["ret"], true);
    assert_eq!(other["params"][5], "F-1");
    let keys = gateway.keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], key);
    let state = service.state();
    assert_eq!(state["pending"], json!([]));
    assert_eq!(state["orphans"][0]["key"], key);
    assert_eq!(state["orphans"][0]["fiscal_id"], "F-0");
    assert_eq!(state["orphans"][0]["outcome"], "issued");
    let orphan = journal(folder.path())
        .into_iter()
        .find(|l| l["verb"] == "Answer.Orphan")
        .unwrap();
    assert_eq!(orphan["ret"], "F-0");
    assert_eq!(orphan["args"][2], key);
}

#[test]
fn a_refused_one_is_forgotten_and_the_new_call_goes_on() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_pending(folder.path());
    gateway.says(&[Say::Refuse(422, "FISCAL_REJECTED"), Say::Issued]);
    // The very same receipt: the first one was not made, so this one is.
    assert_eq!(service.sell("1.00")["ret"], true);
    let keys = gateway.keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], key);
    assert_ne!(keys[1], key);
    let state = service.state();
    assert_eq!(
        (&state["pending"], &state["orphans"]),
        (&json!([]), &json!([]))
    );
}

#[test]
fn while_it_is_in_progress_no_new_document_is_made_and_reads_go_on() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_pending(folder.path());
    gateway.says(&[Say::InProgress]);
    for sum in ["1.00", "2.00"] {
        let refused = service.sell(sum);
        assert_eq!(refused["ret"], false);
        assert_eq!(
            refused["error"]["text"],
            "Попередній документ ще обробляється"
        );
    }
    assert_eq!(service.call(13, json!(["", 0, 0, 0, ""]))["ret"], true);
    assert!(gateway.keys().iter().all(|k| *k == key));
    gateway.says(&[Say::InProgress, Say::Issued]);
    assert_eq!(service.call(18, json!([FN, ""]))["ret"], true);
    assert_eq!(service.state()["pending"][0]["key"], key);
}

#[test]
fn a_refusal_that_does_not_prove_it_was_not_issued_is_kept_for_a_person() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_pending(folder.path());
    gateway.says(&[Say::Refuse(422, "CASH_INSUFFICIENT"), Say::Issued]);
    // The same receipt is answered `false` this once: the cashier is to look.
    assert_eq!(
        service.sell("1.00")["error"]["text"],
        "відмова (CASH_INSUFFICIENT)"
    );
    assert_eq!(gateway.keys(), std::slice::from_ref(&key));
    assert_eq!(service.state()["orphans"][0]["key"], key);
    assert_eq!(service.state()["orphans"][0]["outcome"], "unknown");
    assert_eq!(service.sell("1.00")["ret"], true);
}

// ── restarts ────────────────────────────────────────────────────────────────

#[test]
fn a_restart_keeps_the_document_without_a_known_outcome() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_pending(folder.path());
    gateway.says(&[Say::Issued]);
    let mut again = start(folder.path(), &gateway.base);
    again.n = service.n;
    // The add-in object lives on in 1C: it does not set its register anew.
    assert_eq!(again.sell("1.00")["params"][5], "F-0");
    assert_eq!(gateway.keys(), [key]);
    assert_eq!(again.state()["pending"], json!([]));
}

#[test]
fn a_restart_in_the_middle_of_a_shift_keeps_its_cashier() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service) = ready(folder.path());
    let mut again = start(folder.path(), &gateway.base);
    again.n = service.n;
    assert_eq!(again.sell("1.00")["ret"], true);
    assert_eq!(gateway.posted()[0]["cashier_id"], CASHIER);
}

#[test]
fn a_damaged_state_file_stops_the_start() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("state.json"), "{\"v\":1,\"pend").unwrap();
    let refused = Engine::new(&Settings {
        gateway: "http://127.0.0.1:1".to_owned(),
        gateway_by_register: BTreeMap::new(),
        config: Config::new(),
        state: folder.path().join("state.json"),
        journal_dir: folder.path().join("journal"),
        timing: quick(),
    });
    assert!(refused.err().unwrap().contains("damaged"));
}

#[test]
fn an_answer_that_did_not_reach_1c_is_not_lost() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::InProgress, Say::InProgress, Say::Issued]);
    // The caller sends the receipt and goes away without waiting.
    service.n += 1;
    let xml = "<CheckPackage><Parameters PaymentType=\"1\"/><Positions><FiscalString Name=\"Хліб Таємний\" Quantity=\"1\" Price=\"1.00\" SumWithDiscount=\"1.00\" Tax=\"20\"/></Positions><Payments Cash=\"1.00\"/></CheckPackage>";
    let body = json!({"v": 1, "session": service.session, "pid": 1, "n": service.n, "method": 14,
                      "name": null, "params": ["id", false, xml, 0, 0, "", ""]})
    .to_string();
    let mut caller = TcpStream::connect(service.base.trim_start_matches("http://")).unwrap();
    write!(
        caller,
        "POST /v1/addin/call HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    drop(caller);
    for _ in 0..100 {
        if service.state()["pending"][0]["outcome"] == "issued" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(service.state()["pending"][0]["outcome"], "issued");
    let before = gateway.keys().len();
    assert_eq!(service.sell("1.00")["params"][5], "F-0");
    assert_eq!(gateway.keys().len(), before);
}

// ── what is written, and who may ask ────────────────────────────────────────

#[test]
fn the_journal_reads_as_a_spool_and_holds_no_secret() {
    let folder = tempfile::tempdir().unwrap();
    let (_, mut service) = ready(folder.path());
    // The add-in class never sends these; a caller that does leaves no trace of the value.
    assert_eq!(service.call(0, json!(["KeyPass", SECRET]))["ret"], true);
    assert_eq!(service.call(0, json!(["KeyPath", SECRET]))["ret"], true);
    assert_eq!(service.call(0, json!(["Other", SECRET]))["ret"], false);
    let xml = format!("<InputParameters><Parameters keypass=\"{SECRET}\"/></InputParameters>");
    service.call(6, json!(["id", xml, "", 0, ""]));

    let lines = journal(folder.path());
    assert_eq!(lines.len(), 7);
    for line in &lines {
        let text = line.to_string();
        assert!(!text.contains(SECRET), "{text}");
        let call = spool::parse_line(&text).unwrap();
        assert_eq!(call.verb, "AddIn.Call");
        assert!(call.out.is_some());
    }
    assert_eq!(lines[2]["args"][1], "OpenShift");
    assert_eq!(lines[2]["ret"], "true");
    assert!(!std::fs::read_to_string(folder.path().join("state.json"))
        .unwrap()
        .contains(SECRET));
}

fn raw(service: &Service, request: &str) -> String {
    let mut stream = TcpStream::connect(service.base.trim_start_matches("http://")).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer.lines().next().unwrap_or("").to_owned()
}

#[test]
fn a_web_page_or_a_malformed_call_is_not_answered() {
    let folder = tempfile::tempdir().unwrap();
    let service = start(folder.path(), "http://127.0.0.1:1");
    let post = |headers: &str, body: &str| {
        raw(
            &service,
            &format!(
                "POST /v1/addin/call HTTP/1.1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
    };
    let json_type = "Content-Type: application/json\r\n";
    let call = r#"{"v":1,"session":"a","n":1,"method":9,"params":[""]}"#;
    let here = "Host: 127.0.0.1:18090\r\n";
    assert!(post(&format!("{here}{json_type}"), call).contains(" 200 "));
    assert!(post(&format!("{here}Content-Type: text/plain\r\n"), call).contains(" 415 "));
    for host in ["example.test", "127.0.0.1.example.test:18090"] {
        assert!(post(&format!("Host: {host}\r\n{json_type}"), call).contains(" 403 "));
    }
    for wrong in [
        "",
        "{}",
        r#"{"v":2,"session":"a","n":1,"method":9,"params":[""]}"#,
        r#"{"v":1,"session":"a b","n":1,"method":9,"params":[""]}"#,
        r#"{"v":1,"session":"a","n":1,"method":9,"params":[[1]]}"#,
    ] {
        assert!(
            post(&format!("{here}{json_type}"), wrong).contains(" 400 "),
            "{wrong}"
        );
    }
    assert!(raw(&service, &format!("GET / HTTP/1.1\r\n{here}\r\n")).contains(" 404 "));
}
