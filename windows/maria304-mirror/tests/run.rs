//! The mirror end to end on invented recordings: a spool written here the way the tap writes it
//! (one line per read, the login's password and the two bytes after it hidden), frames encoded
//! with the emulator's own codec, and a stand-in gateway that keeps a shift and a ledger,
//! replays a key it has seen and answers a key it refused with `INBOX_REJECTED`, as the real
//! one does. Nothing here is a real recording: none exists yet.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maria304_driver::protocol::CompBuilder;
use maria304_driver::session::canonical::{Maps, PaymentTarget};
use maria304_driver::wire::encode_frame;
use maria304_mirror::run::{
    self, load_state, Config, Counts, Gateway, HttpGateway, Reply, Retry, Runner, Stop,
};
use serde_json::{json, Value};

/// A documentation address (TEST-NET-1): nothing real.
const DEVICE: &str = "192.0.2.10:9100";
const REGISTER: &str = "4000000001";
const CASHIER_ON_DEVICE: &str = "Касир 1";
const CASHIER: &str = "csh-1";
const FILE: &str = "frames-20261216.jsonl";

// ── The spool, as the tap writes it ─────────────────────────────────────

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width - text.chars().count()))
}

fn num(value: u64, width: usize) -> String {
    format!("{value:0width$}")
}

/// A `FICD` / `BFCD` body: one piece-counted line, tax letter А, article 7, no discount.
fn line(name: &str, price: u64, quantity: u64) -> String {
    format!(
        "{}{}{}{}10А0{}0{}{}",
        pad(name, 24),
        num(price * quantity, 9),
        num(price, 9),
        num(quantity, 6),
        num(7, 9),
        pad("", 13),
        num(0, 9)
    )
}

/// A `COMP` body paid in cash.
fn comp(sale: u64, returns: u64, cash: u64) -> String {
    format!(
        "{}{}{}{}{}{}",
        num(sale, 10),
        num(returns, 10),
        num(0, 10),
        num(0, 10),
        num(0, 10),
        num(cash, 10)
    )
}

fn ok() -> Vec<String> {
    vec!["DONE".to_owned(), "READY".to_owned()]
}

fn refused(code: &str) -> Vec<String> {
    vec![code.to_owned()]
}

/// What the device answers an accepted close: its check number and the receipt's sums.
fn close_answer(check: u64, sale: u64, returns: u64) -> Vec<String> {
    vec![
        "WAIT".to_owned(),
        format!("COMP{}", CompBuilder::new(check, sale, returns).to_body()),
        "DONE".to_owned(),
        "READY".to_owned(),
    ]
}

struct Tap {
    lines: Vec<String>,
    conn: u64,
    n: u64,
    crc: bool,
    clock: u32,
}

impl Tap {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            conn: 0,
            n: 0,
            crc: false,
            clock: 0,
        }
    }

    fn ts(&mut self) -> String {
        self.clock += 1;
        format!(
            "2026-12-16T10:{:02}:{:02}.000+02:00",
            self.clock / 60 % 60,
            self.clock % 60
        )
    }

    fn event(&mut self, ev: &str, detail: Value) {
        let ts = self.ts();
        self.lines.push(
            json!({"v": 1, "ts": ts, "conn": self.conn, "ev": ev, "detail": detail}).to_string(),
        );
    }

    fn read(&mut self, dir: &str, bytes: &[u8]) {
        let ts = self.ts();
        self.lines.push(
            json!({"v": 1, "ts": ts, "conn": self.conn, "n": self.n, "dir": dir, "hex": hex(bytes)})
                .to_string(),
        );
        self.n += 1;
    }

    fn frame(&self, text: &str) -> Vec<u8> {
        encode_frame(text, self.crc).expect("a frame")
    }

    /// 1C connects to `device` and logs in: `CSIN1` (CRC on from here), `UPAS`.
    fn connect_to(&mut self, conn: u64, device: &str) {
        self.conn = conn;
        self.n = 0;
        self.crc = false;
        self.event("open", json!({"peer": "127.0.0.1:50000", "device": device}));
        self.call("CSIN1", &["READY".to_owned()]);
        // The login as the tap records it: the 10 password bytes and the CRC after the frame
        // hidden.
        let mut bytes = self.frame(&format!("UPAS1234567890{CASHIER_ON_DEVICE}"));
        bytes[5..15].fill(b'*');
        let end = bytes.len();
        bytes[end - 2..].fill(b'*');
        self.read("c2d", &bytes);
        for reply in ok() {
            let bytes = self.frame(&reply);
            self.read("d2c", &bytes);
        }
    }

    fn connect(&mut self, conn: u64) {
        self.connect_to(conn, DEVICE);
    }

    /// 1C sends `text`; the device answers `answer`, a read per frame.
    fn call(&mut self, text: &str, answer: &[String]) {
        let bytes = self.frame(text);
        self.read("c2d", &bytes);
        if text == "CSIN1" {
            self.crc = true;
        }
        for reply in answer {
            let bytes = self.frame(reply);
            self.read("d2c", &bytes);
        }
    }

    /// A one-line sale of `price` × `quantity`, cash; the device's close answer names check
    /// `check` and the sale sum `answered`. Three client frames: `PREP`, `FICD`, `COMP`.
    fn sale(&mut self, check: u64, price: u64, quantity: u64, answered: u64) {
        self.call("PREP1", &ok());
        self.call(&format!("FICD{}", line("Хліб", price, quantity)), &ok());
        let sum = price * quantity;
        self.call(
            &format!("COMP{}", comp(sum, 0, sum)),
            &close_answer(check, answered, 0),
        );
    }

    /// A return of one piece at `price`, naming the device's check `named`. Four client frames.
    fn refund(&mut self, named: u64, check: u64, price: u64) {
        self.call(&format!("BCHN{named:010}"), &ok());
        self.call("PREP1", &ok());
        self.call(&format!("BFCD{}", line("Хліб", price, 1)), &ok());
        self.call(
            &format!("COMP{}", comp(0, price, price)),
            &close_answer(check, 0, price),
        );
    }

    fn close(&mut self) {
        self.event("close", json!({"reason": "client_closed"}));
    }

    fn text(&self) -> String {
        format!("{}\n", self.lines.join("\n"))
    }

    fn write(&self, dir: &Path) -> PathBuf {
        let path = dir.join(FILE);
        std::fs::write(&path, self.text()).expect("write the spool");
        path
    }
}

// ── A stand-in gateway ───────────────────────────────────────────────────

#[derive(Default, Clone, Copy)]
struct Ledger {
    sales: i64,
    returns: i64,
    sell_count: i64,
    return_count: i64,
    service_in: i64,
    service_out: i64,
}

struct Fake {
    posted: Vec<Value>,
    status_calls: u32,
    fiscal_mode: Option<&'static str>,
    shift_open: bool,
    ledger: Ledger,
    /// Every answer by key: a key seen again is answered the same (a refused one with
    /// `INBOX_REJECTED`, as the gateway's inbox does).
    answers: BTreeMap<String, Reply>,
    /// One-off answers to a key, before it is processed (202, a refusal …).
    queued: Vec<(String, Reply)>,
    unreachable: bool,
}

impl Fake {
    fn new() -> Self {
        Self {
            posted: Vec::new(),
            status_calls: 0,
            fiscal_mode: Some("test"),
            shift_open: true,
            ledger: Ledger::default(),
            answers: BTreeMap::new(),
            queued: Vec::new(),
            unreachable: false,
        }
    }

    fn keys(&self) -> Vec<String> {
        self.posted
            .iter()
            .map(|c| c["idempotency_key"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn kinds(&self) -> Vec<String> {
        self.posted
            .iter()
            .map(|c| c["command_type"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

fn accepted(key: &str, sale: i64, returns: i64) -> Reply {
    Reply {
        status: 200,
        body: json!({"ok": true, "request_id": "r", "schema_version": "1.0", "document_id": "d",
                     "fiscal_id": format!("F-{key}"), "fiscal_ts": null, "issued_offline": false,
                     "document_state": "ACK", "sale_total_kopecks": sale,
                     "return_total_kopecks": returns}),
    }
}

fn refusal(status: u16, code: &str) -> Reply {
    Reply {
        status,
        body: json!({"ok": false, "request_id": "r", "schema_version": "1.0",
                     "error_code": code, "error_message": "refused by the stand-in"}),
    }
}

impl Fake {
    fn process(&mut self, command: &Value) -> Reply {
        let kind = command["command_type"].as_str().unwrap_or_default();
        let key = command["idempotency_key"].as_str().unwrap_or_default();
        let totals = &command["payload"]["totals"];
        let sale = totals["sale_kopecks"].as_i64().unwrap_or(0);
        let returns = totals["return_kopecks"].as_i64().unwrap_or(0);
        let ledger = &mut self.ledger;
        match kind {
            "SHIFT_OPEN" if self.shift_open => refusal(422, "SHIFT_ALREADY_OPEN"),
            "SHIFT_OPEN" => {
                self.shift_open = true;
                accepted(key, 0, 0)
            }
            _ if !self.shift_open => refusal(422, "NO_OPEN_SHIFT"),
            "X_REPORT" => Reply {
                status: 200,
                body: json!({"ok": true, "request_id": "r", "schema_version": "1.0",
                    "fiscal_number": REGISTER, "cash_on_hand_kop": 0,
                    "turnover": {
                        "payments": [{"name": "Готівка", "sum_in_kop": ledger.sales,
                                      "sum_out_kop": ledger.returns, "type_code": "0"}],
                        "service_sums": [{"name": "SERVICE_IN", "sum_in_kop": ledger.service_in, "sum_out_kop": 0},
                                         {"name": "SERVICE_OUT", "sum_in_kop": 0, "sum_out_kop": ledger.service_out}],
                        "sell_count": ledger.sell_count, "return_count": ledger.return_count}}),
            },
            "Z_REPORT" => {
                self.shift_open = false;
                self.ledger = Ledger::default();
                accepted(key, 0, 0)
            }
            "SELL" => {
                ledger.sales += sale;
                ledger.sell_count += 1;
                accepted(key, sale, 0)
            }
            "RETURN" => {
                ledger.returns += returns;
                ledger.return_count += 1;
                accepted(key, 0, returns)
            }
            "SERVICE_IN" => {
                ledger.service_in += sale;
                accepted(key, 0, 0)
            }
            "SERVICE_OUT" => {
                ledger.service_out += returns;
                accepted(key, 0, 0)
            }
            _ => refusal(422, "UNSUPPORTED_COMMAND"),
        }
    }
}

impl Gateway for Fake {
    fn post(&mut self, register: &str, command: &Value) -> Result<Reply, String> {
        assert_eq!(register, REGISTER);
        assert_eq!(command["fiscal_number"], json!(REGISTER));
        self.posted.push(command.clone());
        if self.unreachable {
            return Err("connection refused".to_owned());
        }
        let key = command["idempotency_key"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if let Some(index) = self.queued.iter().position(|(k, _)| *k == key) {
            return Ok(self.queued.remove(index).1);
        }
        if let Some(reply) = self.answers.get(&key) {
            return Ok(reply.clone());
        }
        let reply = self.process(command);
        if command["command_type"] != json!("X_REPORT") {
            let stored = if reply.body["ok"] == json!(true) {
                reply.clone()
            } else {
                refusal(422, "INBOX_REJECTED")
            };
            self.answers.insert(key, stored);
        }
        Ok(reply)
    }

    fn status(&mut self, register: &str) -> Result<Reply, String> {
        self.status_calls += 1;
        if self.unreachable {
            return Err("connection refused".to_owned());
        }
        let mut body = json!({"schema_version": "1.0", "fiscal_number": register,
                              "node_mode": "ONLINE", "shift_state": "OPENED"});
        if let Some(mode) = self.fiscal_mode {
            body["fiscal_mode"] = json!(mode);
        }
        Ok(Reply { status: 200, body })
    }
}

// ── The stand ────────────────────────────────────────────────────────────

fn config() -> Config {
    Config {
        devices: BTreeMap::from([(DEVICE.to_owned(), REGISTER.to_owned())]),
        cashiers: BTreeMap::from([(CASHIER_ON_DEVICE.to_owned(), CASHIER.to_owned())]),
        maps: Maps {
            tax: BTreeMap::from([("А".to_owned(), 1)]),
            payment: BTreeMap::from([(0, PaymentTarget::Cash)]),
        },
    }
}

struct Stand {
    dir: tempfile::TempDir,
}

impl Stand {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a temporary folder"),
        }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("mirror.state.json")
    }

    fn journal_path(&self) -> PathBuf {
        self.dir.path().join("mirror.journal.jsonl")
    }

    fn spool(&self, tap: &Tap) -> Vec<PathBuf> {
        let spool = self.dir.path().join("spool");
        std::fs::create_dir_all(&spool).expect("the spool folder");
        vec![tap.write(&spool)]
    }

    fn pass(&self, gateway: &mut Fake, files: &[PathBuf]) -> Result<Counts, Stop> {
        let config = config();
        let mut verified = BTreeSet::new();
        Runner {
            gateway,
            config: &config,
            retry: Retry {
                attempts: 3,
                pause: Duration::ZERO,
            },
            state_path: &self.state(),
            journal_path: &self.journal_path(),
            verified: &mut verified,
        }
        .pass(files)
    }

    fn journal(&self) -> Vec<Value> {
        std::fs::read_to_string(self.journal_path())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a journal line is JSON"))
            .collect()
    }
}

fn key(conn: u64, frame: u64) -> String {
    format!("m304mirror:{FILE}:{conn}:{frame}")
}

// ── Tests ────────────────────────────────────────────────────────────────

#[test]
fn a_sale_is_sent_once_under_the_key_of_its_place_in_the_recording_and_matched() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();

    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(
        gateway.keys(),
        vec![key(1, 4)],
        "CSIN1 0, UPAS 1, PREP 2, FICD 3, COMP 4"
    );
    let sell = &gateway.posted[0];
    assert_eq!(sell["command_type"], json!("SELL"));
    assert_eq!(sell["cashier_id"], json!(CASHIER));
    assert_eq!(sell["payload"]["goods"][0]["price_kopecks"], json!(2500));
    assert_eq!(sell["payload"]["payments"][0]["type"], json!("CASH"));
    assert!(sell["payload"].get("raw_frames").is_none());
    assert_eq!((counts.matched, counts.ignored), (1, 2), "{counts:?}");
    assert_eq!(gateway.status_calls, 1, "asked once before the first POST");
    let journal = stand.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["result"], json!("match"));
    assert_eq!(journal[0]["device"]["check"], json!(17));
    assert_eq!(journal[0]["device"]["sale_kopecks"], json!(2500));
    assert_eq!(
        journal[0]["steps"][0]["fiscal_id"],
        json!(format!("F-{}", key(1, 4)))
    );
    assert!(
        !journal[0].to_string().contains("Хліб"),
        "the journal carries no receipt content"
    );

    // Done is done: a second pass sends nothing.
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert!(counts.is_empty(), "{counts:?}");
    assert_eq!(gateway.posted.len(), 1);

    // Without the state file the same keys go again — and the gateway replays its answer.
    std::fs::remove_file(stand.state()).expect("remove the state");
    stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4), key(1, 4)]);
    assert_eq!(stand.journal()[1]["result"], json!("match"));
}

#[test]
fn two_identical_receipts_are_two_receipts() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.sale(18, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4), key(1, 7)]);
    assert_eq!(gateway.posted[0]["payload"], gateway.posted[1]["payload"]);
    assert_eq!(counts.matched, 2);
}

#[test]
fn what_the_device_refused_is_not_mirrored() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("CAIOO0000050000", &refused("SOFTCHECK")); // 2
    tap.call("PREP1", &ok()); // 3
    tap.call(
        &format!("FICD{}", line("Пиво", 4250, 1)),
        &refused("SOFTCHECK"),
    ); // 4
    tap.call(&format!("FICD{}", line("Хліб", 2500, 1)), &ok()); // 5
    tap.call(
        &format!("COMP{}", comp(2500, 0, 2500)),
        &refused("SOFTBLOCK"),
    ); // 6
    tap.call(
        &format!("COMP{}", comp(2500, 0, 2500)),
        &close_answer(3, 2500, 0),
    ); // 7
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(
        gateway.kinds(),
        vec!["SELL"],
        "the refused CAIO is not sent"
    );
    let goods = gateway.posted[0]["payload"]["goods"]
        .as_array()
        .expect("goods");
    assert_eq!(
        goods.len(),
        1,
        "the line the device refused is not in the receipt"
    );
    assert_eq!(goods[0]["price_kopecks"], json!(2500));
    assert_eq!(
        gateway.keys(),
        vec![key(1, 7)],
        "the accepted close ends the receipt"
    );
    let journal = stand.journal();
    assert_eq!(journal[0]["result"], json!("not_mirrored"));
    assert_eq!(journal[0]["code"], json!("DEVICE_REFUSED"));
    assert_eq!(journal[0]["detail"], json!("CAIO: SOFTCHECK"));
    let notes = journal[1]["notes"].to_string();
    assert!(notes.contains("FICD (SOFTCHECK)"), "{notes}");
    assert!(notes.contains("COMP (SOFTBLOCK)"), "{notes}");
    assert_eq!(counts.not_mirrored.get("DEVICE_REFUSED"), Some(&1));
}

#[test]
fn a_cancelled_receipt_and_one_left_open_are_not_mirrored() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("PREP1", &ok());
    tap.call(&format!("FICD{}", line("Хліб", 2500, 1)), &ok());
    tap.call("CANC", &ok());
    tap.call("PREP1", &ok());
    tap.call(&format!("FICD{}", line("Хліб", 2500, 1)), &ok());
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert!(gateway.posted.is_empty());
    let codes: Vec<Value> = stand.journal().iter().map(|l| l["code"].clone()).collect();
    assert_eq!(codes, vec![json!("CANCELLED"), json!("RECEIPT_NOT_CLOSED")]);
    assert_eq!(counts.not_mirrored.values().sum::<u64>(), 2);
}

#[test]
fn the_gateways_refusal_of_what_the_device_accepted_is_the_finding() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.sale(18, 1000, 1, 1000);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    gateway
        .queued
        .push((key(1, 4), refusal(422, "TAX_GROUP_NOT_ALLOWED")));
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!((counts.diverged, counts.matched), (1, 1), "the run goes on");
    let journal = stand.journal();
    assert_eq!(journal[0]["result"], json!("diverged"));
    assert_eq!(
        journal[0]["steps"][0]["error_code"],
        json!("TAX_GROUP_NOT_ALLOWED")
    );
    assert_eq!(journal[1]["result"], json!("match"));
}

#[test]
fn sums_that_differ_from_the_devices_diverge_with_both_numbers() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2400);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(counts.diverged, 1);
    let journal = stand.journal();
    assert_eq!(journal[0]["result"], json!("diverged"));
    assert_eq!(journal[0]["compare"]["device"]["sale_kopecks"], json!(2400));
    assert_eq!(
        journal[0]["compare"]["gateway"]["sale_kopecks"],
        json!(2500)
    );
}

#[test]
fn no_open_shift_opens_one_and_sends_again_under_a_second_key() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    gateway.shift_open = false;
    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    let k = key(1, 4);
    assert_eq!(
        gateway.keys(),
        vec![k.clone(), format!("{k}:open"), format!("{k}:2")]
    );
    assert_eq!(gateway.kinds(), vec!["SELL", "SHIFT_OPEN", "SELL"]);
    assert_eq!(gateway.posted[1]["cashier_id"], json!(CASHIER));
    assert_eq!((counts.matched, counts.shift_opened), (1, 1));
    let journal = stand.journal();
    assert_eq!(journal[0]["result"], json!("match"));
    assert_eq!(journal[0]["actions"][0]["action"], json!("shift_open"));
    assert_eq!(journal[0]["actions"][0]["step"]["ok"], json!(true));
    assert!(load_state(&stand.state())
        .expect("state")
        .second_attempt
        .contains(&k));

    // A restart that lost the progress (not the state): the operation goes under `<key>:2`,
    // the opening replayed first — never `<key>` again, which the gateway answers with its
    // stored refusal.
    let mut state = load_state(&stand.state()).expect("state");
    state.done.clear();
    std::fs::write(stand.state(), serde_json::to_string(&state).expect("json")).expect("write");
    gateway.posted.clear();
    stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![format!("{k}:open"), format!("{k}:2")]);
    assert_eq!(stand.journal()[1]["result"], json!("match"));
}

#[test]
fn in_progress_is_asked_again_under_the_same_key() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let in_progress = refusal(202, "IN_PROGRESS");
    gateway.queued.push((key(1, 4), in_progress.clone()));
    gateway.queued.push((key(1, 4), in_progress));
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4), key(1, 4), key(1, 4)]);
    assert_eq!(counts.matched, 1);
}

#[test]
fn a_return_names_the_gateways_own_receipt_even_after_a_restart() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(42, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    stand.pass(&mut gateway, &files).expect("a pass");

    // Later, in another connection: the return of check 42, and one of a check never mirrored.
    tap.connect(2);
    tap.refund(42, 43, 2500); // BCHN 2, PREP 3, BFCD 4, COMP 5
    tap.refund(7, 44, 2500); // 6, 7, 8, 9
    tap.close();
    let files = stand.spool(&tap);
    stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(gateway.kinds(), vec!["SELL", "RETURN", "RETURN"]);
    assert_eq!(
        gateway.posted[1]["return_check_number"],
        json!(format!("F-{}", key(1, 4)))
    );
    assert_eq!(gateway.posted[2]["return_check_number"], Value::Null);
    let journal = stand.journal();
    assert_eq!(journal[1]["result"], json!("match"));
    assert!(
        journal[2]["notes"].to_string().contains("BCHN"),
        "{}",
        journal[2]
    );
}

#[test]
fn a_z_is_preceded_by_an_x_and_the_shift_is_compared() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(1, 2500, 1, 2500); // 2..4
    tap.call("CAIOI0000010000", &ok()); // 5
    tap.call("NREP", &ok()); // 6
                             // The next shift: a receipt the mirror cannot translate (tax letter Б, not mapped).
    tap.sale(2, 1000, 1, 1000); // 7..9
    let mut unmapped = line("Хліб", 1500, 1);
    unmapped = unmapped.replacen("А0", "Б0", 1);
    tap.call("PREP1", &ok()); // 10
    tap.call(&format!("FICD{unmapped}"), &ok()); // 11
    tap.call(
        &format!("COMP{}", comp(1500, 0, 1500)),
        &close_answer(3, 1500, 0),
    ); // 12
    tap.call("NREP", &ok()); // 13
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(
        gateway.keys()[2..4].to_vec(),
        vec![format!("{}:x", key(1, 6)), key(1, 6)]
    );
    assert_eq!(gateway.kinds()[2..4].to_vec(), vec!["X_REPORT", "Z_REPORT"]);
    let journal = stand.journal();
    let first_z = &journal[2];
    assert_eq!(first_z["op"], json!("NREP"));
    assert_eq!(first_z["result"], json!("match"), "{first_z}");
    assert_eq!(first_z["shift"]["compared"], json!(true));
    assert_eq!(first_z["shift"]["device"]["sales"], json!(2500));
    assert_eq!(first_z["shift"]["device"]["service_in"], json!(10_000));
    assert_eq!(first_z["shift"]["differs"], json!([]));

    // The second shift: the gateway's X lacks the receipt it was never sent.
    let second_z = journal.last().expect("the second Z");
    assert_eq!(journal[4]["code"], json!("TAX_LETTERS_NOT_MAPPED"));
    assert_eq!(second_z["result"], json!("diverged"), "{second_z}");
    assert_eq!(
        second_z["shift"]["device_since"],
        json!("the device's previous Z")
    );
    assert_eq!(second_z["shift"]["device"]["sales"], json!(2500));
    assert_eq!(second_z["shift"]["gateway"]["sales"], json!(1000));
    assert_eq!(
        second_z["shift"]["differs"],
        json!(["sales", "sale_receipts"])
    );
}

#[test]
fn a_register_its_gateway_does_not_call_a_test_one_is_never_posted_to() {
    for mode in [Some("prod"), None] {
        let stand = Stand::new();
        let mut tap = Tap::new();
        tap.connect(1);
        tap.sale(17, 2500, 1, 2500);
        tap.close();
        let files = stand.spool(&tap);
        let mut gateway = Fake::new();
        gateway.fiscal_mode = mode;
        let stop = stand.pass(&mut gateway, &files).expect_err("stopped");
        assert!(matches!(stop, Stop::NotTest { .. }), "{mode:?}: {stop}");
        assert!(gateway.posted.is_empty(), "{mode:?}: nothing sent");
        assert!(stand.journal().is_empty());
        // Nothing was marked done: with a test register the operation goes.
        gateway.fiscal_mode = Some("test");
        stand.pass(&mut gateway, &files).expect("a pass");
        assert_eq!(gateway.keys(), vec![key(1, 4)]);
    }
}

#[test]
fn a_live_spool_is_followed_one_finished_operation_at_a_time() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("PREP1", &ok());
    tap.call(&format!("FICD{}", line("Хліб", 2500, 1)), &ok());
    let spool = stand.dir.path().join("spool");
    std::fs::create_dir_all(&spool).expect("spool");
    let path = spool.join(FILE);
    // The tap is in the middle of a line.
    std::fs::write(&path, format!("{}{{\"v\":1,\"ts\":", tap.text())).expect("write");
    let mut gateway = Fake::new();
    let counts = stand
        .pass(&mut gateway, std::slice::from_ref(&path))
        .expect("a pass");
    assert!(gateway.posted.is_empty(), "the receipt is not closed yet");
    assert_eq!(counts.ignored, 2, "CSIN1 and UPAS are settled");

    // The close is sent; the device has only said WAIT so far.
    let comp_text = format!("COMP{}", comp(2500, 0, 2500));
    let answer = close_answer(17, 2500, 0);
    tap.call(&comp_text, &answer[..2]);
    std::fs::write(&path, tap.text()).expect("write");
    stand
        .pass(&mut gateway, std::slice::from_ref(&path))
        .expect("a pass");
    assert!(
        gateway.posted.is_empty(),
        "the device's answer has not ended"
    );

    // DONE, READY: the receipt goes.
    for reply in &answer[2..] {
        let bytes = tap.frame(reply);
        tap.read("d2c", &bytes);
    }
    std::fs::write(&path, tap.text()).expect("write");
    let counts = stand.pass(&mut gateway, &[path]).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4)]);
    assert_eq!((counts.matched, counts.ignored), (1, 0));
}

#[test]
fn reads_of_an_open_connection_after_a_missing_one_wait() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    // The COMP's first answer read is not in the file yet; the later ones are.
    let comp_read = tap
        .lines
        .iter()
        .position(|line| line.contains("\"n\":13,"))
        .expect("the read after the COMP");
    let held_back = tap.lines.remove(comp_read);
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    stand.pass(&mut gateway, &files).expect("a pass");
    assert!(gateway.posted.is_empty(), "read 13 is missing: wait");
    tap.lines.insert(comp_read, held_back);
    let files = stand.spool(&tap);
    stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4)]);
}

#[test]
fn a_device_not_mapped_is_never_mirrored() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect_to(1, "192.0.2.99:9100");
    tap.sale(17, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert!(gateway.posted.is_empty());
    assert_eq!(gateway.status_calls, 0);
    assert_eq!(counts.not_mirrored.get("DEVICE_NOT_MAPPED"), Some(&1));
}

#[test]
fn an_unreachable_gateway_stops_the_run_and_the_next_run_resumes_there() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.sale(18, 1000, 1, 1000);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    // The first sale goes; the second is still in progress after every retry.
    gateway
        .queued
        .push((key(1, 7), refusal(202, "IN_PROGRESS")));
    gateway
        .queued
        .push((key(1, 7), refusal(202, "IN_PROGRESS")));
    gateway
        .queued
        .push((key(1, 7), refusal(202, "IN_PROGRESS")));
    let stop = stand.pass(&mut gateway, &files).expect_err("stopped");
    assert!(matches!(stop, Stop::GatewayUnreachable { .. }), "{stop}");
    assert_eq!(stand.journal().len(), 1, "the first sale is journalled");
    assert_eq!(
        gateway.keys(),
        vec![key(1, 4), key(1, 7), key(1, 7), key(1, 7)]
    );
    // The next run resumes at the second sale, under the same key.
    gateway.posted.clear();
    stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 7)]);
    assert_eq!(stand.journal().len(), 2);
    // A gateway that does not answer at all stops the run too.
    gateway.unreachable = true;
    std::fs::remove_file(stand.state()).expect("remove the state");
    let stop = stand.pass(&mut gateway, &files).expect_err("stopped");
    assert!(matches!(stop, Stop::GatewayUnreachable { .. }), "{stop}");
}

#[test]
fn translate_shows_what_would_be_sent_and_why_not() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.call("FIRN00010002", &ok());
    tap.call("KASS", &ok());
    tap.close();
    let files = stand.spool(&tap);
    let translated = run::translate(&files, &config()).expect("translates");
    assert_eq!(translated.summary.get("mirror:SELL"), Some(&1));
    assert_eq!(
        translated.summary.get("not_mirrored:PERIOD_REPORT"),
        Some(&1)
    );
    assert_eq!(
        translated.summary.get("ignored"),
        Some(&3),
        "CSIN1, UPAS, KASS"
    );
    assert_eq!(
        translated.lines[0]["command"]["idempotency_key"],
        json!(key(1, 4))
    );
}

/// The real HTTP client against a one-shot local server: it asks the register's status at the
/// register's own address, then posts to `/v1/ingress/webcheck` there.
#[test]
fn the_http_gateway_asks_the_status_then_posts_at_the_registers_address() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for answer in [
            json!({"schema_version": "1.0", "fiscal_number": REGISTER, "fiscal_mode": "test"}),
            json!({"ok": true, "document_state": "ACK"}),
        ] {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("request line");
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).expect("header");
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("a length");
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            requests.push((
                request_line.trim().to_owned(),
                String::from_utf8(body).expect("utf-8"),
            ));
            let text = answer.to_string();
            let mut stream = reader.into_inner();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            )
            .expect("answer");
        }
        requests
    });
    let mut gateway = HttpGateway::new(
        BTreeMap::from([(REGISTER.to_owned(), format!("{base}/"))]),
        Duration::from_secs(10),
    );
    let status = gateway.status(REGISTER).expect("status");
    assert_eq!(status.body["fiscal_mode"], json!("test"));
    let reply = gateway
        .post(
            REGISTER,
            &json!({"command_type": "SELL", "idempotency_key": "k"}),
        )
        .expect("post");
    assert_eq!(reply.status, 200);
    let requests = server.join().expect("the server");
    assert_eq!(requests[0].0, format!("GET /v1/status/{REGISTER} HTTP/1.1"));
    assert_eq!(requests[1].0, "POST /v1/ingress/webcheck HTTP/1.1");
    assert!(requests[1].1.contains("\"idempotency_key\":\"k\""));
    assert!(
        gateway.status("4000000999").is_err(),
        "a register with no address"
    );
}

#[test]
fn the_command_line_refuses_what_it_cannot_send_safely() {
    let binary = env!("CARGO_BIN_EXE_maria304-mirror");
    let run = |args: &[&str]| {
        let output = std::process::Command::new(binary)
            .args(args)
            .output()
            .expect("the binary runs");
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let (code, err) = run(&["run", "--state", "s", "--journal", "j", "spool"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("--device-map"), "{err}");
    let (code, err) = run(&[
        "run",
        "--state",
        "s",
        "--journal",
        "j",
        "--device-map",
        "192.0.2.10:9100=4000000001",
        "spool",
    ]);
    assert_eq!(code, Some(2));
    assert!(err.contains("--gateway-map 4000000001="), "{err}");
    let (code, err) = run(&["translate", "--tax-map", "A=1", "spool"]);
    assert_eq!(code, Some(2), "a Latin A is not the tax letter А");
    assert!(err.contains("Cyrillic"), "{err}");
    let (code, err) = run(&["translate", "--pay-map", "20=CASH", "spool"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("0..19"), "{err}");
}
