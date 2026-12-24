//! The answering service against a gateway on the loopback: the three outcomes of a document,
//! what becomes of one whose outcome was not known, restarts, and what never leaves the service.
//! Every register, person and sum here is invented.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prro_webcheck_mirror::answer_service::{
    self, serve, serve_as_service, Engine, Settings, Timing,
};
use prro_webcheck_mirror::printing;
use prro_webcheck_mirror::service::{StopSignal, EXIT_NOT_STARTED, EXIT_REFUSED};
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
    /// Issued, and its print block could not be built.
    IssuedNoPaper(&'static str),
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
    /// Every request's method and path, in order.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Gateway {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gateway = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            posted: Arc::default(),
            script: Arc::new(Mutex::new(vec![Say::Issued])),
            shift: Arc::new(Mutex::new("OPENED")),
            asked: Arc::default(),
        };
        let asked = Arc::clone(&gateway.asked);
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
                asked.lock().unwrap().push(format!("{method} {path}"));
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
                            Say::IssuedNoPaper(why) => {
                                let mut answer = issued(&command, number);
                                answer["print"] = Value::Null;
                                answer["print_error"] = json!(why);
                                (200, answer.to_string())
                            }
                        }
                    }
                    // The reprint of the first two documents: by the id, by the number.
                    ("GET", path)
                        if (0..2).any(|n| {
                            path == format!("/v1/print/{GW_FN}?doc={}", document_id(n))
                                || path == format!("/v1/print/{GW_FN}?number=F-{n}")
                        }) =>
                    {
                        let number = usize::from(path.ends_with('1'));
                        (200, json!({"ok": true, "print": block(number)}).to_string())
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

fn document_id(number: usize) -> String {
    format!("{number:032x}")
}

/// A print block with every kind of item the gateway's layout makes.
fn block(number: usize) -> Value {
    let text = |left: &str, right: Value, align: &str, bold: bool| json!({"t": "text", "left": left, "right": right, "align": align, "bold": bold, "wide": false});
    json!({"schema": 1, "kind": "SALE", "width_chars": 42, "fiscal_id": format!("F-{number}"),
    "check_link": format!("https://example.test/F-{number}"),
    "items": [
        text("Крамниця", Value::Null, "center", true),
        {"t": "separator"},
        text("Хліб Таємний", json!("25,00"), "split", false),
        {"t": "qr", "content": format!("https://example.test/F-{number}")},
        {"t": "feed", "lines": 3},
        {"t": "cut"},
    ]})
}

fn issued(command: &Value, number: usize) -> Value {
    let mut answer = json!({"ok": true, "document_state": "ACK", "document_id": document_id(number),
        "fiscal_id": format!("F-{number}"), "print": block(number)});
    if command["command_type"] == "Z_REPORT" {
        answer["report_xml"] = json!(format!(
            "<RQ><DAT FN=\"{GW_FN}\"><Z NO=\"7\"><NC NI=\"4\" NO=\"1\"/></Z></DAT></RQ>"
        ));
    }
    if command["command_type"] == "X_REPORT" {
        answer = json!({"ok": true, "cash_on_hand_kop": 0, "turnover": {}, "print": block(number)});
        answer["print"]["fiscal_id"] = Value::Null;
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
        budget: Duration::from_millis(2000),
        tail: Duration::from_millis(300),
        lock: Duration::from_millis(200),
        ask: Duration::from_secs(5),
        read: Duration::from_secs(5),
        poll: Duration::from_millis(50),
        least: Duration::from_millis(300),
    }
}

const REPEAT_WINDOW: Duration = Duration::from_secs(600);

struct Service {
    base: String,
    session: String,
    ts_session: Option<u32>,
    n: u64,
}

fn start(folder: &Path, gateway: &str) -> Service {
    start_printing(folder, gateway, &printing::Settings::default())
}

fn settings(folder: &Path, gateway: &str) -> Settings {
    let mut config = Config::new();
    config.fn_map.insert(FN.to_owned(), GW_FN.to_owned());
    Settings {
        listen: "127.0.0.1:0".parse().unwrap(),
        gateway: gateway.to_owned(),
        gateway_by_register: BTreeMap::new(),
        config,
        state: folder.join("state.json"),
        journal_dir: folder.join("journal"),
        timing: quick(),
        repeat_window: REPEAT_WINDOW,
        printing: printing::Settings::default(),
        heartbeat_dir: None,
    }
}

fn start_printing(folder: &Path, gateway: &str, printing: &printing::Settings) -> Service {
    let engine = Engine::new(&Settings {
        printing: printing.clone(),
        ..settings(folder, gateway)
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let engine = Arc::new(engine);
    std::thread::spawn(move || serve(&engine, listener, &StopSignal::new()));
    at(base)
}

/// The service that answers at `base`.
fn at(base: String) -> Service {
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
        self.sell_as(sum, json!(false))
    }

    /// `electronic`: `ProcessCheck`'s parameter 1.
    fn sell_as(&mut self, sum: &str, electronic: Value) -> Value {
        let xml = format!(
            "<CheckPackage><Parameters PaymentType=\"1\"/><Positions><FiscalString Name=\"Хліб Таємний\" Quantity=\"1\" Price=\"{sum}\" SumWithDiscount=\"{sum}\" Tax=\"20\"/></Positions><Payments Cash=\"{sum}\"/></CheckPackage>"
        );
        self.call(14, json!(["id", electronic, xml, 0, 0, "", ""]))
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

    /// `answer-pending`, as its HTTP request.
    fn order(&self, action: &str, key: &str) -> (u16, Value) {
        let order = json!({"v": 1, "action": action, "key": key}).to_string();
        let answered = ureq::post(&format!("{}/v1/addin/pending", self.base))
            .set("Content-Type", "application/json")
            .send_string(&order);
        let (Ok(response) | Err(ureq::Error::Status(_, response))) = answered else {
            panic!("no answer")
        };
        let status = response.status();
        let body = serde_json::from_str(&response.into_string().unwrap()).unwrap();
        (status, body)
    }
}

/// A service started again on the same state.
fn restarted(folder: &Path, gateway: &str, from: &Service) -> Service {
    let mut again = start(folder, gateway);
    again.n = from.n;
    again
}

/// The same, after the outcome has been unknown for `seconds` more.
fn restarted_after(folder: &Path, gateway: &str, from: &Service, seconds: u64) -> Service {
    let path = folder.join("state.json");
    let mut state: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let since = &mut state["pending"][FN]["unknown_since"];
    *since = json!(since.as_u64().unwrap() - seconds);
    std::fs::write(&path, state.to_string()).unwrap();
    restarted(folder, gateway, from)
}

/// A gateway and a connected service with its shift open; the stub's log is empty.
fn ready(folder: &Path) -> (Gateway, Service) {
    ready_printing(folder, &printing::Settings::default())
}

fn ready_printing(folder: &Path, printing: &printing::Settings) -> (Gateway, Service) {
    let gateway = Gateway::start();
    let mut service = start_printing(folder, &gateway.base, printing);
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

const UNKNOWN: &str = "Результат невідомий. Повторіть цей самий чек без змін.";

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
    for (lost, held) in [
        (Say::InProgress, true),
        (Say::HangUp, false),
        (Say::Garbage, false),
    ] {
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
        assert_eq!(pending["held"], held);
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

/// A receipt of 1.00 whose outcome 1C was told is not known, no answer having come at all: it
/// may never have arrived. The stub's log is empty.
fn with_unarrived(folder: &Path) -> (Gateway, Service, String) {
    pending_printing(folder, &printing::Settings::default(), Say::HangUp)
}

/// The same, the gateway having said that it is in progress.
fn with_held(folder: &Path) -> (Gateway, Service, String) {
    pending_printing(folder, &printing::Settings::default(), Say::InProgress)
}

fn pending_printing(
    folder: &Path,
    printing: &printing::Settings,
    lost: Say,
) -> (Gateway, Service, String) {
    let (gateway, mut service) = ready_printing(folder, printing);
    gateway.says(&[lost]);
    assert_eq!(service.sell("1.00")["error"]["text"], UNKNOWN);
    let key = gateway.keys()[0].clone();
    gateway.forget();
    (gateway, service, key)
}

#[test]
fn the_same_receipt_repeated_is_one_document() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_unarrived(folder.path());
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
fn another_receipt_never_sends_one_that_may_not_have_arrived() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Issued]);
    // Nothing is blocked: the other receipt is made, under its own key.
    let other = service.sell("2.00");
    assert_eq!(other["ret"], true);
    let keys = gateway.keys();
    assert_eq!(keys.len(), 1);
    assert_ne!(keys[0], key);
    let state = service.state();
    assert_eq!(state["pending"], json!([]));
    assert_eq!(state["orphans"][0]["key"], key);
    assert_eq!(state["orphans"][0]["outcome"], "unknown");
    assert!(!state.to_string().contains("Хліб"));
    let orphan = journal(folder.path())
        .into_iter()
        .find(|l| l["verb"] == "Answer.Orphan")
        .unwrap();
    assert_eq!(
        orphan["args"],
        json!([FN, "SELL", key, orphan["args"][3], "unknown"])
    );
    // The first receipt asked for now is a new one: the repeat ended with the other.
    assert_eq!(service.sell("1.00")["ret"], true);
    assert!(!gateway.keys().contains(&key));
}

#[test]
fn a_read_neither_sends_it_nor_ends_the_repeat() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Issued]);
    assert_eq!(service.call(2, json!([""]))["ret"], true);
    assert_eq!(service.call(13, json!(["", 0, 0, 0, ""]))["ret"], true);
    assert_eq!(service.call(17, json!(["", 0]))["ret"], true);
    assert_eq!(service.call(18, json!([FN, ""]))["ret"], true);
    // A document call that is refused before anything is sent asks for no document either.
    assert_eq!(
        service.call(14, json!(["id", false, "", 0, 0, "", ""]))["ret"],
        false
    );
    assert!(!gateway.keys().contains(&key));
    let state = service.state();
    assert_eq!(state["pending"][0]["key"], key);
    assert_eq!(state["orphans"], json!([]));
    gateway.forget();
    assert_eq!(service.sell("1.00")["ret"], true);
    assert_eq!(gateway.keys(), [key]);
}

#[test]
fn in_progress_after_a_lost_answer_does_not_prove_that_the_gateway_holds_it() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_unarrived(folder.path());
    // The gateway says 202 of a request it has only noted too; refused, its key is free again.
    gateway.says(&[Say::InProgress]);
    assert_eq!(service.sell("1.00")["error"]["text"], UNKNOWN);
    assert!(gateway.keys().iter().all(|k| *k == key));
    assert_eq!(service.state()["pending"][0]["held"], false);
    gateway.forget();
    gateway.says(&[Say::Issued]);
    assert_eq!(service.sell("2.00")["ret"], true);
    assert!(!gateway.keys().contains(&key));
    assert_eq!(service.state()["orphans"][0]["outcome"], "unknown");
}

#[test]
fn once_held_it_stays_held_when_an_answer_is_lost() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::InProgress, Say::HangUp]);
    assert_eq!(service.sell("1.00")["error"]["text"], UNKNOWN);
    let key = gateway.keys()[0].clone();
    assert_eq!(service.state()["pending"][0]["held"], true);
    let mut again = restarted(folder.path(), &gateway.base, &service);
    assert_eq!(
        again.sell("2.00")["error"]["text"],
        "Попередній документ ще обробляється"
    );
    assert!(gateway.keys().iter().all(|k| *k == key));
}

#[test]
fn after_the_repeat_window_the_same_receipt_is_a_new_sale() {
    // Never arrived, for all that is known.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Issued]);
    let mut later = restarted_after(folder.path(), &gateway.base, &service, 610);
    assert_eq!(later.sell("1.00")["ret"], true);
    assert_eq!(gateway.keys().len(), 1);
    assert_ne!(gateway.keys()[0], key);
    assert_eq!(later.state()["orphans"][0]["key"], key);
    assert_eq!(later.state()["orphans"][0]["outcome"], "unknown");

    // Inside it, the same sale.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Issued]);
    let mut later = restarted_after(folder.path(), &gateway.base, &service, 580);
    assert_eq!(later.sell("1.00")["ret"], true);
    assert_eq!(gateway.keys(), [key]);

    // Held: found issued, and still the earlier customer's.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_held(folder.path());
    gateway.says(&[Say::Issued]);
    let mut later = restarted_after(folder.path(), &gateway.base, &service, 610);
    assert_eq!(later.sell("1.00")["params"][5], "F-1");
    let keys = gateway.keys();
    assert_eq!((keys.len(), &keys[0]), (2, &key));
    assert_eq!(later.state()["orphans"][0]["fiscal_id"], "F-0");

    // Held and still in progress: no new document, whatever its content.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_held(folder.path());
    let mut later = restarted_after(folder.path(), &gateway.base, &service, 610);
    assert_eq!(
        later.sell("1.00")["error"]["text"],
        "Попередній документ ще обробляється"
    );
    assert_eq!(gateway.keys(), [key]);
}

#[test]
fn a_repeat_without_an_answer_again_begins_the_window_again() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_unarrived(folder.path());
    let mut later = restarted_after(folder.path(), &gateway.base, &service, 580);
    assert_eq!(later.sell("1.00")["error"]["text"], UNKNOWN);
    let mut later = restarted_after(folder.path(), &gateway.base, &later, 580);
    gateway.says(&[Say::Issued]);
    assert_eq!(later.sell("1.00")["ret"], true);
    assert!(gateway.keys().iter().all(|k| *k == key));
}

#[test]
fn a_shift_whose_opening_is_not_known_sells_under_its_cashier() {
    let folder = tempfile::tempdir().unwrap();
    let gateway = Gateway::start();
    let mut service = start(folder.path(), &gateway.base);
    service.connect();
    gateway.says(&[Say::HangUp, Say::Issued]);
    assert_eq!(service.open_shift()["ret"], false);
    for sum in ["1.00", "2.00"] {
        assert_eq!(service.sell(sum)["ret"], true);
    }
    assert_eq!(gateway.posted()[2]["cashier_id"], CASHIER);
    assert_eq!(service.state()["orphans"][0]["kind"], "SHIFT_OPEN");
}

#[test]
fn a_status_read_in_between_does_not_lose_the_repeated_receipt() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_held(folder.path());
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
    let (gateway, mut service, key) = with_held(folder.path());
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
    let (gateway, mut service, key) = with_unarrived(folder.path());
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
    let (gateway, mut service, key) = with_held(folder.path());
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
    let (gateway, mut service, key) = with_unarrived(folder.path());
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

/// A document waiting for a person's ruling: asked about once, 1C is told so in the gateway's words
/// (never "outcome not known, repeat it"), it is left to a person, and the register sells on — also
/// when the document had been "in progress" before and held the register.
#[test]
fn a_document_waiting_for_a_ruling_is_told_as_it_is_and_blocks_nothing() {
    let waits = Say::Refuse(202, "AWAITS_OPERATOR_RULING");
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[waits.clone(), Say::Issued]);
    assert_eq!(
        service.sell("1.00")["error"]["text"],
        "відмова (AWAITS_OPERATOR_RULING)"
    );
    let keys = gateway.keys();
    assert_eq!(keys.len(), 1, "asked once");
    let state = service.state();
    assert_eq!(state["pending"], json!([]));
    assert_eq!(state["orphans"][0]["key"], keys[0]);
    assert_eq!(state["orphans"][0]["outcome"], "unknown");
    assert_eq!(service.sell("2.00")["ret"], true);

    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_held(folder.path());
    gateway.says(&[waits, Say::Issued]);
    assert_eq!(service.sell("2.00")["ret"], true);
    let state = service.state();
    assert_eq!(state["pending"], json!([]));
    assert_eq!(state["orphans"][0]["key"], key);
}

// ── a person's way out ──────────────────────────────────────────────────────

#[test]
fn a_person_lists_what_has_no_outcome_and_no_receipt_is_shown() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, first) = with_unarrived(folder.path());
    let (status, list) = service.order("list", "");
    assert_eq!(status, 200);
    let entry = &list["pending"][0];
    assert_eq!(entry["key"], first);
    assert_eq!(
        (&entry["register"], &entry["kind"]),
        (&json!(FN), &json!("SELL"))
    );
    assert_eq!(entry["held"], false);
    assert!(entry["age_seconds"].as_u64().unwrap() < 60);
    gateway.says(&[Say::InProgress]);
    assert_eq!(service.sell("2.00")["ret"], false);
    let list = service.order("list", "").1;
    assert_eq!(list["pending"][0]["held"], true);
    assert_eq!(list["orphans"][0]["key"], first);
    for private in ["Хліб", CASHIER, "Петренко"] {
        assert!(!list.to_string().contains(private), "{private}");
    }
    // Listing sends nothing.
    assert!(!gateway.keys().contains(&first));
}

#[test]
fn a_person_forgets_a_document_and_it_is_never_sent() {
    let folder = tempfile::tempdir().unwrap();
    // A held one blocks the register until it is forgotten.
    let (gateway, mut service, key) = with_held(folder.path());
    assert_eq!(service.sell("1.00")["ret"], false);
    gateway.forget();
    let (status, answer) = service.order("forget", &key);
    assert_eq!((status, &answer["outcome"]), (200, &json!("forgotten")));
    assert!(gateway.posted().is_empty());
    assert_eq!(service.state()["pending"], json!([]));
    gateway.says(&[Say::HangUp]);
    assert_eq!(service.sell("1.00")["error"]["text"], UNKNOWN);
    assert_ne!(gateway.keys()[0], key);

    // An orphan.
    let orphan = gateway.keys()[0].clone();
    gateway.says(&[Say::Issued]);
    assert_eq!(service.sell("2.00")["ret"], true);
    assert_eq!(service.state()["orphans"][0]["key"], orphan);
    assert_eq!(service.order("forget", &orphan).0, 200);
    assert_eq!(service.state()["orphans"], json!([]));
    assert_eq!(service.order("forget", &orphan).0, 404);

    let args: Vec<Value> = journal(folder.path())
        .into_iter()
        .filter(|line| line["verb"] == "Answer.Pending")
        .map(|line| line["args"].clone())
        .collect();
    assert_eq!(
        args,
        [
            json!(["operator", "forget", FN, "SELL", key, "forgotten"]),
            json!(["operator", "forget", FN, "SELL", orphan, "forgotten"]),
        ]
    );
}

#[test]
fn a_person_sends_a_document_again_under_its_own_key() {
    // Pending: it then answers the same receipt, asked again in 1C.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_unarrived(folder.path());
    let (status, answer) = service.order("resend", &key);
    assert_eq!((status, &answer["outcome"]), (200, &json!("unknown")));
    assert_eq!(service.state()["pending"][0]["key"], key);
    gateway.says(&[Say::Issued]);
    let answer = service.order("resend", &key).1;
    assert_eq!(answer["outcome"], "issued");
    assert_eq!(answer["fiscal_id"], "F-0");
    assert_eq!(gateway.keys(), [key.clone(), key.clone()]);
    assert_eq!(service.sell("1.00")["params"][5], "F-0");
    assert_eq!(gateway.keys().len(), 2);
    let line = journal(folder.path())
        .into_iter()
        .rfind(|line| line["verb"] == "Answer.Pending")
        .unwrap();
    assert_eq!(
        line["args"],
        json!(["operator", "resend", FN, "SELL", key, "issued"])
    );
    assert_eq!(line["ret"], "F-0");

    // An orphan: issued now, and it stays one; its receipt is not kept any longer.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Issued]);
    assert_eq!(service.sell("2.00")["ret"], true);
    let file = || std::fs::read_to_string(folder.path().join("state.json")).unwrap();
    assert!(file().contains("Хліб"));
    assert_eq!(service.order("resend", &key).1["fiscal_id"], "F-1");
    assert_eq!(gateway.keys()[1], key);
    assert_eq!(service.state()["orphans"][0]["outcome"], "issued");
    assert_eq!(service.state()["orphans"][0]["fiscal_id"], "F-1");
    assert!(!file().contains("Хліб"));
    // Asked once more, nothing is sent.
    assert_eq!(service.order("resend", &key).1["outcome"], "issued");
    assert_eq!(gateway.keys().len(), 2);

    // Refused: there is nothing left to keep.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Refuse(422, "NO_OPEN_SHIFT")]);
    let answer = service.order("resend", &key).1;
    assert_eq!(answer["outcome"], "not issued");
    assert_eq!(answer["text"], "відмова (NO_OPEN_SHIFT)");
    assert_eq!(service.state()["pending"], json!([]));
}

#[test]
fn an_order_that_is_none_changes_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_unarrived(folder.path());
    assert_eq!(service.order("resend", "wcanswer:none:1").0, 404);
    assert_eq!(service.order("send", &key).0, 400);
    let body = json!({"v": 1, "action": "forget", "key": key}).to_string();
    let as_a_form = raw(
        &service,
        &format!(
            "POST /v1/addin/pending HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(as_a_form.contains(" 415 "), "{as_a_form}");
    assert_eq!(service.state()["pending"][0]["key"], key);
    assert!(gateway.posted().is_empty());
}

// ── the budget ──────────────────────────────────────────────────────────────

#[test]
fn a_call_ends_within_its_budget_whatever_the_gateway_does() {
    let within = |service: &mut Service| {
        let started = std::time::Instant::now();
        let answer = service.sell("1.00");
        let took = started.elapsed();
        // The questions end 0.3 s before the budget's 2 s.
        assert!(took > Duration::from_millis(1000), "{took:?}");
        assert!(took < Duration::from_millis(2300), "{took:?}");
        answer
    };
    // In progress all the time; "come back" all the time: nothing was taken, for certain.
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::InProgress]);
    assert_eq!(within(&mut service)["error"]["text"], UNKNOWN);
    let folder = tempfile::tempdir().unwrap();
    let (gateway, mut service) = ready(folder.path());
    gateway.says(&[Say::Refuse(503, "GATEWAY_UPDATING")]);
    assert_eq!(
        within(&mut service)["error"]["text"],
        "відмова (GATEWAY_UPDATING)"
    );
    assert_eq!(service.state()["pending"], json!([]));

    // The connection taken and not a byte answered.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent = (format!("http://{}", silent.local_addr().unwrap()), silent);
    let mut service = restarted(folder.path(), &silent.0, &service);
    assert_eq!(within(&mut service)["error"]["text"], UNKNOWN);
    assert_eq!(service.state()["pending"][0]["held"], false);
}

// ── restarts ────────────────────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn the_state_file_is_read_by_its_own_account_only() {
    use std::os::unix::fs::PermissionsExt;
    let folder = tempfile::tempdir().unwrap();
    let (_gateway, _service) = ready(folder.path());
    let file = std::fs::metadata(folder.path().join("state.json")).unwrap();
    assert_eq!(file.permissions().mode() & 0o777, 0o600);
}

#[test]
fn a_restart_keeps_the_document_without_a_known_outcome() {
    let folder = tempfile::tempdir().unwrap();
    let (gateway, service, key) = with_unarrived(folder.path());
    gateway.says(&[Say::Issued]);
    let mut again = restarted(folder.path(), &gateway.base, &service);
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
    let refused = Engine::new(&settings(folder.path(), "http://127.0.0.1:1"));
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

// ── as a Windows service: what does not need Windows ───────────────────────

/// `answer` as the service runs it: its stop, its exit code when it has ended, its log.
struct AsService {
    stop: StopSignal,
    ended: std::thread::JoinHandle<u32>,
    log: Arc<Mutex<Vec<String>>>,
}

impl AsService {
    fn start(settings: Result<Settings, String>) -> Self {
        let (stop, log) = (StopSignal::new(), Arc::<Mutex<Vec<String>>>::default());
        let (asked, lines) = (stop.clone(), Arc::clone(&log));
        let say: answer_service::Say =
            Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_owned()));
        let ended = std::thread::spawn(move || serve_as_service("A", settings, &asked, &say));
        Self { stop, ended, log }
    }

    /// The service at the address its log names, connected and with its shift open.
    fn ready(&self) -> Service {
        let base = eventually(|| {
            let log = self.log.lock().unwrap();
            log.iter()
                .find_map(|line| line.strip_prefix("ANSWERING on ").map(str::to_owned))
        });
        let mut service = at(base);
        service.connect();
        assert_eq!(service.open_shift()["ret"], true);
        service
    }
}

fn eventually<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    for _ in 0..400 {
        if let Some(value) = ready() {
            return value;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("not within 10 s");
}

fn state_file(folder: &Path) -> Value {
    let text = std::fs::read_to_string(folder.join("state.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn a_stop_lets_the_call_in_hand_end_lets_nobody_new_in_and_leaves_a_whole_state_file() {
    let folder = tempfile::tempdir().unwrap();
    let gateway = Gateway::start();
    let running = AsService::start(Ok(Settings {
        timing: Timing {
            budget: Duration::from_secs(60),
            ..quick()
        },
        heartbeat_dir: Some(folder.path().join("companions")),
        ..settings(folder.path(), &gateway.base)
    }));
    let mut service = running.ready();
    let base = service.base.clone();
    gateway.forget();
    gateway.says(&[Say::InProgress]);
    let selling = std::thread::spawn(move || service.sell("1.00"));
    eventually(|| (gateway.keys().len() > 1).then_some(()));

    running.stop.request();

    // The door is closed, and the receipt being worked on is not dropped.
    eventually(|| {
        let asked = ureq::get(&format!("{base}/v1/addin/state")).call();
        matches!(asked, Err(ureq::Error::Transport(_))).then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!running.ended.is_finished());
    assert_ne!(state_file(folder.path())["pending"], json!({}));
    gateway.says(&[Say::Issued]);
    let told = selling.join().unwrap();
    assert_eq!(
        (&told["ret"], &told["params"][5]),
        (&json!(true), &json!("F-0"))
    );
    assert_eq!(running.ended.join().unwrap(), 0);

    let state = state_file(folder.path());
    assert_eq!(state["pending"], json!({}));
    assert_eq!(state["orphans"], json!([]));
    assert_eq!(state["cashier_by_register"][FN], CASHIER);
    assert!(!folder.path().join("state.json.tmp").exists());
    let log = running.log.lock().unwrap();
    assert!(log[0].starts_with("service A started: "), "{log:?}");
    assert_eq!(log.last().unwrap(), "service A stopped (exit code 0)");

    // The heartbeat's last word.
    let beat = folder
        .path()
        .join("companions/webcheck-answer.heartbeat.json");
    let beat: Value = serde_json::from_str(&std::fs::read_to_string(beat).unwrap()).unwrap();
    assert_eq!(beat["component"], "webcheck-answer");
    let expected = json!({"calls_answered": 4, "documents_issued": 2, "documents_pending": 0,
                          "orphans_kept": 0, "not_printed_kept": 0, "stopped": 1});
    assert_eq!(beat["counters"], expected);
}

#[test]
fn a_stop_with_nothing_in_hand_ends_at_once_and_writes_the_state_once_more() {
    let folder = tempfile::tempdir().unwrap();
    let gateway = Gateway::start();
    let running = AsService::start(Ok(settings(folder.path(), &gateway.base)));
    running.ready();
    std::fs::remove_file(folder.path().join("state.json")).unwrap();
    let asked = std::time::Instant::now();
    running.stop.request();
    assert_eq!(running.ended.join().unwrap(), 0);
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert_eq!(
        state_file(folder.path())["cashier_by_register"][FN],
        CASHIER
    );
}

#[test]
fn a_service_that_cannot_begin_says_why_and_ends_with_an_error() {
    let folder = tempfile::tempdir().unwrap();
    let refused = AsService::start(Err("answer needs --state FILE\n\nusage: …".to_owned()));
    assert_eq!(refused.ended.join().unwrap(), EXIT_REFUSED);
    assert_eq!(
        *refused.log.lock().unwrap(),
        ["service A: its answer arguments are refused, it stops: answer needs --state FILE"]
    );

    // Its address is taken: by another one, whose state file it leaves alone.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = AsService::start(Ok(Settings {
        listen: taken.local_addr().unwrap(),
        ..settings(folder.path(), "http://127.0.0.1:1")
    }));
    assert_eq!(second.ended.join().unwrap(), EXIT_NOT_STARTED);
    let log = second.log.lock().unwrap();
    assert!(
        log[1].starts_with(&taken.local_addr().unwrap().to_string()),
        "{log:?}"
    );
    assert!(!folder.path().join("state.json").exists());
}

#[test]
fn the_state_route_names_the_registers_it_was_started_with() {
    let folder = tempfile::tempdir().unwrap();
    let service = start_printing(
        folder.path(),
        "http://127.0.0.1:1/",
        &printing_at("http://127.0.0.1:2"),
    );
    assert_eq!(
        service.state()["registers"],
        json!([{"register": FN, "gateway_register": GW_FN, "gateway": "http://127.0.0.1:1",
                "printer": PRINTER}])
    );
    let service = start(folder.path(), "http://127.0.0.1:1");
    assert_eq!(service.state()["registers"][0]["printer"], Value::Null);
}

// ── paper ───────────────────────────────────────────────────────────────────

const PRINTER: &str = "front";

/// A print service on the loopback.
struct Paper {
    base: String,
    port: u16,
    /// Every `POST /v1/print`, in order.
    jobs: Arc<Mutex<Vec<Value>>>,
    /// What it answers to the next ones.
    answer: Arc<Mutex<Value>>,
}

impl Paper {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let paper = Self {
            base: format!("http://127.0.0.1:{port}"),
            port,
            jobs: Arc::default(),
            answer: Arc::new(Mutex::new(
                json!({"schema_version": 1, "outcome": "queued", "job_id": "x"}),
            )),
        };
        let (jobs, answer) = (Arc::clone(&paper.jobs), Arc::clone(&paper.answer));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some((head, body)) = read_message(&mut stream) else {
                    continue;
                };
                assert!(head.starts_with("POST /v1/print HTTP/1.1"), "{head}");
                jobs.lock()
                    .unwrap()
                    .push(serde_json::from_str(&body).unwrap());
                let answer = answer.lock().unwrap().to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                );
            }
        });
        paper
    }

    fn jobs(&self) -> Vec<Value> {
        self.jobs.lock().unwrap().clone()
    }

    fn job_ids(&self) -> Vec<String> {
        self.jobs()
            .iter()
            .map(|job| job["job_id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn says(&self, answer: Value) {
        *self.answer.lock().unwrap() = answer;
    }

    fn printing(&self) -> printing::Settings {
        printing_at(&self.base)
    }
}

fn printing_at(url: &str) -> printing::Settings {
    printing::Settings {
        url: Some(url.to_owned()),
        printer_by_register: BTreeMap::from([(FN.to_owned(), PRINTER.to_owned())]),
        ..printing::Settings::default()
    }
}

/// An address of this PC nobody listens on.
fn nobody() -> String {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", closed.local_addr().unwrap())
}

#[test]
fn receipts_reports_and_cash_are_printed_and_the_shifts_opening_is_not() {
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let gateway = Gateway::start();
    let mut service = start_printing(folder.path(), &gateway.base, &paper.printing());
    service.connect();
    assert_eq!(service.open_shift()["ret"], true);
    assert!(paper.jobs().is_empty());

    assert_eq!(service.sell("25.00")["ret"], true);
    assert_eq!(service.call(7, json!(["id", "", -5]))["ret"], true);
    assert_eq!(service.call(18, json!([FN, ""]))["ret"], true);
    let x_key = gateway.keys()[3].clone();
    assert_eq!(service.call(6, json!(["id", "", "", 0, ""]))["ret"], true);
    assert_eq!(
        paper.job_ids(),
        [document_id(1), document_id(2), x_key, document_id(4)]
    );
    assert_eq!(service.state()["not_printed"], json!([]));

    // The whole request, and the contract's own reading of it.
    let job = &paper.jobs()[0];
    assert_eq!(
        *job,
        json!({"schema_version": 1, "printer": PRINTER, "mode": "queue", "job_id": document_id(1),
        "items": [
            {"kind": "text", "text": "Крамниця", "align": "center", "bold": true, "size": "normal"},
            {"kind": "rule", "ch": "-"},
            {"kind": "pair", "left": "Хліб Таємний", "right": "25,00", "bold": false},
            {"kind": "qr", "data": "https://example.test/F-1"},
            {"kind": "feed", "lines": 3},
            {"kind": "cut"},
        ]})
    );
    serde_json::from_value::<print_contract::PrintRequest>(job.clone()).unwrap();
}

#[test]
fn an_electronic_receipt_is_not_printed() {
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (_gateway, mut service) = ready_printing(folder.path(), &paper.printing());
    for electronic in [json!(true), json!("true")] {
        assert_eq!(service.sell_as("1.00", electronic)["ret"], true);
    }
    assert!(paper.jobs().is_empty());
    assert_eq!(service.sell_as("1.00", json!("false"))["ret"], true);
    assert_eq!(paper.jobs().len(), 1);
}

#[test]
fn with_printing_off_or_no_printer_named_nothing_is_asked_of_anybody() {
    let paper = Paper::start();
    let off = printing::Settings {
        url: None,
        ..paper.printing()
    };
    let no_printer = printing::Settings {
        printer_by_register: BTreeMap::new(),
        ..paper.printing()
    };
    for printing in [&off, &no_printer] {
        let folder = tempfile::tempdir().unwrap();
        let (gateway, mut service) = ready_printing(folder.path(), printing);
        gateway.asked.lock().unwrap().clear();
        assert_eq!(service.sell("1.00")["ret"], true);
        assert_eq!(service.call(16, json!(["F-0"]))["ret"], false);
        assert_eq!(
            *gateway.asked.lock().unwrap(),
            [
                "POST /v1/ingress/webcheck?print=1".to_owned(),
                format!("GET /v1/status/{GW_FN}"),
            ]
        );
        assert_eq!(service.state()["not_printed"], json!([]));
    }
    assert!(paper.jobs().is_empty());
}

#[test]
fn a_print_service_that_is_down_changes_nothing_for_1c_and_is_remembered() {
    let (without, with) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (_quiet, mut unprinted) = ready(without.path());
    let (gateway, mut service) = ready_printing(with.path(), &printing_at(&nobody()));
    assert_eq!(service.sell("1.00"), unprinted.sell("1.00"));
    assert_eq!(service.last_error(), (0, String::new()));
    let closing = json!(["id", "", "", 0, ""]);
    assert_eq!(service.call(6, closing.clone()), unprinted.call(6, closing));

    let failed = service.state()["not_printed"].clone();
    assert_eq!(failed.as_array().unwrap().len(), 2);
    assert_eq!(failed[0]["register"], FN);
    assert_eq!(failed[0]["document_id"], document_id(0));
    assert_eq!(failed[0]["code"], "PRINT_SERVICE_UNREACHABLE");
    assert!(failed[0]["at"].as_str().unwrap().ends_with('Z'));
    let lines: Vec<Value> = journal(with.path())
        .into_iter()
        .filter(|line| line["verb"] == "Answer.NotPrinted")
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0]["args"],
        json!([FN, document_id(0), "PRINT_SERVICE_UNREACHABLE"])
    );
    // A restart does not forget it; the register's next paper does.
    let paper = Paper::start();
    let mut again = start_printing(with.path(), &gateway.base, &paper.printing());
    again.n = service.n;
    assert_eq!(again.state()["not_printed"], failed);
    assert_eq!(again.open_shift()["ret"], true);
    assert_eq!(again.state()["not_printed"], failed);
    assert_eq!(again.sell("2.00")["ret"], true);
    assert_eq!(paper.jobs().len(), 1);
    assert_eq!(again.state()["not_printed"], json!([]));
}

#[test]
fn why_it_was_not_printed_is_a_code_and_no_word_of_the_receipt() {
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (gateway, mut service) = ready_printing(folder.path(), &paper.printing());
    paper.says(
        json!({"schema_version": 1, "outcome": "refused", "reason_code": "char_not_in_code_page",
            "reason_text": "item 2: Хліб Таємний", "character": "і", "job_id": "x"}),
    );
    assert_eq!(service.sell("1.00")["ret"], true);
    paper.says(json!({"schema_version": 1, "outcome": "later"}));
    assert_eq!(service.sell("2.00")["ret"], true);
    let sent = paper.jobs().len();
    gateway.says(&[Say::IssuedNoPaper("header_not_recorded")]);
    assert_eq!(service.sell("3.00")["ret"], true);
    assert_eq!(paper.jobs().len(), sent);

    let state = service.state();
    let codes: Vec<&Value> = state["not_printed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|failure| &failure["code"])
        .collect();
    assert_eq!(
        codes,
        [
            "char_not_in_code_page",
            "PRINT_SERVICE_BAD_ANSWER",
            "header_not_recorded"
        ]
    );
    assert!(!state.to_string().contains("Хліб"));
}

#[test]
fn a_print_service_that_never_answers_is_given_up() {
    let folder = tempfile::tempdir().unwrap();
    // It takes the connection and says nothing.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut printing = printing_at(&format!("http://{}", silent.local_addr().unwrap()));
    printing.timeout = Duration::from_millis(300);
    let (_gateway, mut service) = ready_printing(folder.path(), &printing);
    let started = std::time::Instant::now();
    assert_eq!(service.sell("1.00")["ret"], true);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(
        service.state()["not_printed"][0]["code"],
        "PRINT_SERVICE_NO_ANSWER"
    );
}

#[test]
fn a_document_found_issued_is_printed_then_and_repeated_under_the_same_job() {
    // The very receipt repeated: one job.
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (gateway, mut service, _) = pending_printing(folder.path(), &paper.printing(), Say::HangUp);
    assert!(paper.jobs().is_empty());
    gateway.says(&[Say::Issued]);
    assert_eq!(service.sell("1.00")["params"][5], "F-0");
    assert_eq!(paper.job_ids(), [document_id(0)]);

    // Another receipt: the orphan is printed too, before it.
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (gateway, mut service, _) =
        pending_printing(folder.path(), &paper.printing(), Say::InProgress);
    gateway.says(&[Say::Issued]);
    assert_eq!(service.sell("2.00")["params"][5], "F-1");
    assert_eq!(paper.job_ids(), [document_id(0), document_id(1)]);

    // Found by a read: printed once, whatever is read next; the receipt repeated is handed
    // over whole again, and it is the same job.
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (gateway, mut service, _) =
        pending_printing(folder.path(), &paper.printing(), Say::InProgress);
    gateway.says(&[Say::Issued]);
    for _ in 0..2 {
        assert_eq!(service.call(13, json!(["", 0, 0, 0, ""]))["ret"], true);
        assert_eq!(paper.job_ids(), [document_id(0)]);
    }
    assert_eq!(service.sell("1.00")["params"][5], "F-0");
    let jobs = paper.jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0], jobs[1]);
    assert_eq!(service.state()["not_printed"], json!([]));
}

#[test]
fn a_document_found_issued_is_printed_only_if_1c_wanted_paper_and_a_refused_one_never() {
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (gateway, mut service) = ready_printing(folder.path(), &paper.printing());
    gateway.says(&[Say::InProgress]);
    assert_eq!(service.sell_as("1.00", json!(true))["ret"], false);
    gateway.says(&[Say::Issued]);
    // Found by the status, then left behind by another electronic one.
    assert_eq!(service.call(13, json!(["", 0, 0, 0, ""]))["ret"], true);
    assert_eq!(service.sell_as("2.00", json!(true))["ret"], true);
    assert_eq!(service.state()["orphans"].as_array().unwrap().len(), 1);
    gateway.says(&[Say::Refuse(422, "CASH_CAP_EXCEEDED")]);
    assert_eq!(service.sell("3.00")["ret"], false);
    assert!(paper.jobs().is_empty());
}

#[test]
fn each_windows_session_is_printed_by_its_own_print_service() {
    let folder = tempfile::tempdir().unwrap();
    let (common, third) = (Paper::start(), Paper::start());
    let printing = printing::Settings {
        session_base_port: Some(third.port - 3),
        ..common.printing()
    };
    let (gateway, mut service) = ready_printing(folder.path(), &printing);
    // No session known: the common one.
    assert_eq!(service.sell("1.00")["ret"], true);
    assert_eq!((common.jobs().len(), third.jobs().len()), (1, 0));
    service.ts_session = Some(3);
    assert_eq!(service.sell("2.00")["ret"], true);
    assert_eq!((common.jobs().len(), third.jobs().len()), (1, 1));
    // Told once, it is known.
    service.ts_session = None;
    assert_eq!(service.sell("3.00")["ret"], true);
    assert_eq!((common.jobs().len(), third.jobs().len()), (1, 2));

    // A document found issued by another session's call is printed where it was sold.
    gateway.says(&[Say::InProgress]);
    assert_eq!(service.sell("4.00")["ret"], false);
    gateway.says(&[Say::Issued]);
    service.session = "22222222-aaaa-bbbb-cccc-000000000002".to_owned();
    service.ts_session = Some(5);
    service.connect();
    assert_eq!((common.jobs().len(), third.jobs().len()), (1, 3));
}

#[test]
fn a_copy_is_printed_by_the_fiscal_number_alone() {
    let folder = tempfile::tempdir().unwrap();
    let paper = Paper::start();
    let (gateway, mut service) = ready_printing(folder.path(), &paper.printing());
    for named in [
        "F-1",
        " F-1 ",
        "<Check Number=\"F-1\"/>",
        "<Check><N>F-1</N></Check>",
    ] {
        let answer = service.call(16, json!([named]));
        assert_eq!(answer["ret"], true, "{named}: {answer}");
        assert_eq!(answer["params"], json!([named]));
    }
    let jobs = paper.jobs();
    assert_eq!(jobs.len(), 4);
    for job in &jobs {
        let id = job["job_id"].as_str().unwrap();
        let seconds = id.strip_prefix("F-1-r").unwrap();
        assert!(seconds.parse::<u64>().unwrap() > 1_700_000_000, "{id}");
        assert_eq!(job["items"].as_array().unwrap().len(), 6);
    }

    for (named, code) in [
        ("", "NO_RECEIPT_NUMBER"),
        ("чек 5", "NO_RECEIPT_NUMBER"),
        ("F-1&last=1", "NO_RECEIPT_NUMBER"),
        (
            "<Check Number=\"F-1\" FN=\"4000000001\"/>",
            "NO_RECEIPT_NUMBER",
        ),
        ("<Check/>", "NO_RECEIPT_NUMBER"),
        ("<Check", "NO_RECEIPT_NUMBER"),
        ("F-9", "DOCUMENT_NOT_FOUND"),
    ] {
        let refused = service.call(16, json!([named]));
        assert_eq!(refused["ret"], false, "{named}");
        let text = refused["error"]["text"].as_str().unwrap();
        assert!(text.contains(code), "{named}: {text}");
    }
    assert_eq!(paper.jobs().len(), 4);
    // Nothing was issued by any of it.
    assert!(gateway.posted().is_empty());

    paper.says(json!({"schema_version": 1, "outcome": "refused", "reason_code": "queue_full"}));
    let refused = service.call(16, json!(["F-1"]));
    assert_eq!(refused["ret"], false);
    assert_eq!(refused["error"]["text"], "Чек не надруковано (queue_full)");
    assert_eq!(service.state()["not_printed"][0]["code"], "queue_full");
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
