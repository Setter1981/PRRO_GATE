//! The mirror end to end on invented recordings: a spool written here the way the tap writes it
//! (one line per read, the login's password and the two bytes after it hidden), frames encoded
//! with the emulator's own codec, and a stand-in gateway that keeps a shift and a ledger,
//! replays a key it has seen and answers a key it refused with `INBOX_REJECTED`, as the real
//! one does. Nothing here is a real recording.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maria304_driver::protocol::CompBuilder;
use maria304_driver::session::canonical::{Maps, PaymentTarget};
use maria304_driver::wire::encode_frame;
use maria304_mirror::heartbeat::{self, Heartbeat};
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
    /// The cashier 1C logs in as.
    cashier: String,
    /// `Some`: the login's password as it was, NOT hidden (a tap that failed to hide it).
    unhidden_password: Option<String>,
}

impl Tap {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            conn: 0,
            n: 0,
            crc: false,
            clock: 0,
            cashier: CASHIER_ON_DEVICE.to_owned(),
            unhidden_password: None,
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
        let password = self.unhidden_password.clone();
        let mut bytes = self.frame(&format!(
            "UPAS{}{}",
            password.as_deref().unwrap_or("1234567890"),
            self.cashier
        ));
        if password.is_none() {
            bytes[5..15].fill(b'*');
            let end = bytes.len();
            bytes[end - 2..].fill(b'*');
        }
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
        self.sale_of("Хліб", check, price, quantity, answered);
    }

    /// [`Self::sale`] of the goods `goods`.
    fn sale_of(&mut self, goods: &str, check: u64, price: u64, quantity: u64, answered: u64) {
        self.call("PREP1", &ok());
        self.call(&format!("FICD{}", line(goods, price, quantity)), &ok());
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
    /// One-off answers to the status query, before the real one.
    status_queued: Vec<Reply>,
    unreachable: bool,
    /// Every wait the mirror asked for after a "come back" — noted, never slept.
    waits: Vec<Duration>,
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
            status_queued: Vec::new(),
            unreachable: false,
            waits: Vec::new(),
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
        retry_after: None,
    }
}

fn refusal(status: u16, code: &str) -> Reply {
    Reply {
        status,
        body: json!({"ok": false, "request_id": "r", "schema_version": "1.0",
                     "error_code": code, "error_message": "refused by the stand-in"}),
        retry_after: None,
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
                retry_after: None,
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
        if !self.status_queued.is_empty() {
            return Ok(self.status_queued.remove(0));
        }
        let mut body = json!({"schema_version": "1.0", "fiscal_number": register,
                              "node_mode": "ONLINE", "shift_state": "OPENED"});
        if let Some(mode) = self.fiscal_mode {
            body["fiscal_mode"] = json!(mode);
        }
        Ok(Reply {
            status: 200,
            body,
            retry_after: None,
        })
    }

    fn wait_busy(&mut self, pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
        self.waits.push(pause);
        stop_requested()
    }
}

/// The gateway's "come back", as its listener fronts answer it (every route).
fn come_back(code: &str, retry_after: Option<&str>) -> Reply {
    Reply {
        status: 503,
        body: json!({"ok": false, "error_code": code,
                     "error_message": "the gateway is busy; repeat the same request"}),
        retry_after: retry_after.map(str::to_owned),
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
        self.pass_with(gateway, files, &config(), None)
    }

    /// A pass with `config`, reporting to `heartbeat` if given.
    fn pass_with(
        &self,
        gateway: &mut Fake,
        files: &[PathBuf],
        config: &Config,
        heartbeat: Option<&Heartbeat>,
    ) -> Result<Counts, Stop> {
        let mut verified = BTreeSet::new();
        Runner {
            gateway,
            config,
            retry: Retry {
                attempts: 3,
                pause: Duration::ZERO,
            },
            state_path: &self.state(),
            journal_path: &self.journal_path(),
            verified: &mut verified,
            heartbeat,
            stop_requested: &run::never_stopped,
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

/// A document waiting for a person's ruling is an answer: asked once, the run does not stop.
#[test]
fn a_document_waiting_for_a_ruling_is_an_answer() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    gateway
        .queued
        .push((key(1, 4), refusal(202, "AWAITS_OPERATOR_RULING")));
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4)]);
    assert_eq!(counts.matched, 0);
    let journal = stand.journal();
    assert!(
        journal[0].to_string().contains("AWAITS_OPERATOR_RULING"),
        "{}",
        journal[0]
    );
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

// ── Commands the site has not sent yet (frames from the format, no recording) ───────────

impl Tap {
    /// A one-line sale at 25.00 with `inside` sent between the line and the close; the receipt
    /// comes to `sum`, paid `cash` in cash. Its close is client frame `4 + inside.len()` after a
    /// fresh login.
    fn sale_with(&mut self, check: u64, inside: &[&str], sum: u64, cash: u64) {
        self.call("PREP1", &ok());
        self.call(&format!("FICD{}", line("Хліб", 2500, 1)), &ok());
        for text in inside {
            self.call(text, &ok());
        }
        self.call(
            &format!("COMP{}", comp(sum, 0, cash)),
            &close_answer(check, sum, 0),
        );
    }
}

#[test]
fn an_adjusted_receipt_matches_and_its_journal_names_the_kinds_only() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale_with(
        17,
        &["mSRT000000500А0Сертифікат 12", "BONS00000010000Подарунок"],
        2100,
        2100,
    );
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(counts.matched, 1, "{counts:?}");
    let payload = &gateway.posted[0]["payload"];
    assert_eq!(
        payload["goods"][0]["discount"],
        json!({"direction": "DISCOUNT", "name": "Сертифікат 12", "amount_kopecks": 500})
    );
    assert_eq!(
        payload["discount"],
        json!({"direction": "MARKUP", "name": "Подарунок", "amount_kopecks": 100})
    );
    let journal = stand.journal();
    assert_eq!(
        journal[0]["notes"],
        json!(["the receipt had adjustments on the device: \
                mSRT (gift certificate, on tax letters А), BONS (bonuses)"])
    );
}

/// What is printed, shown or asked neither opens a receipt nor becomes a part of one; what was
/// printed inside one is named in its notes.
#[test]
fn non_fiscal_commands_inside_and_outside_a_receipt_change_nothing_of_it() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1); // 0, 1
    for text in ["GRBGНапої", "PCOD0000", "GCSZ01", "PZKR", "ZSTA", "FEED3"] {
        tap.call(text, &ok()); // 2..=7
    }
    tap.sale_with(17, &["PCOD0000", "TEXT110Дякуємо", "CFOP001"], 2500, 2500); // 8..=13
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), [key(1, 13)]);
    assert_eq!((counts.matched, counts.ignored), (1, 11), "{counts:?}");
    assert!(counts.not_mirrored.is_empty(), "{counts:?}");
    assert_eq!(
        stand.journal()[0]["notes"],
        json!(["no part of what is sent (nothing fiscal in them): PCOD, TEXT"])
    );
}

/// The gateway has no field for a cash rounding: equal totals are then not a match.
#[test]
fn cash_the_device_may_have_rounded_is_unverified_not_a_match() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale_with(1, &[], 2500, 2505); // before anything allowed it: change
    tap.call("PZKR050", &ok());
    tap.sale_with(2, &["SZKR1"], 2500, 2505); // allowed inside the receipt: at most 0.50
    tap.sale_with(3, &[], 2500, 2551); // change
    tap.sale_with(4, &[], 2500, 2500); // to the kopeck
    tap.call("PZKR", &["PZKR005".to_owned(), "READY".to_owned()]); // asked: 0.05
    tap.sale_with(5, &[], 2500, 2506); // change
    tap.sale_with(6, &[], 2500, 2495); // short by a rounding: the gateway cannot take it
    tap.call("SZKR0", &refused("SOFTCHECK")); // still allowed
    tap.sale_with(7, &[], 2500, 2505);
    tap.call("SZKR0", &ok());
    tap.sale_with(8, &[], 2500, 2505); // change again
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    let journal = stand.journal();
    let receipts: Vec<(&Value, &Value)> = journal
        .iter()
        .filter(|line| line["op"] == json!("receipt"))
        .map(|line| (&line["result"], &line["code"]))
        .collect();
    let (matched, none) = (json!("match"), Value::Null);
    let (unverified, not_mirrored) = (json!("unverified"), json!("not_mirrored"));
    let rounded = json!("CASH_ROUNDED");
    assert_eq!(
        receipts,
        [
            (&matched, &none),
            (&unverified, &rounded),
            (&matched, &none),
            (&matched, &none),
            (&matched, &none),
            (&not_mirrored, &rounded),
            (&unverified, &rounded),
            (&matched, &none),
        ]
    );
    assert_eq!((counts.matched, counts.unverified), (5, 2), "{counts:?}");
    // The setting itself is said to have no place on the gateway.
    assert_eq!(counts.not_mirrored.get("CASH_ROUNDING"), Some(&2));
    // `translate` follows the same settings.
    let translated = run::translate(&files, &config()).expect("translates");
    assert_eq!(
        translated.summary.get("not_mirrored:CASH_ROUNDED"),
        Some(&1)
    );
}

// ── As the first real recording has it (frames invented, shapes real) ───────────────────

impl Tap {
    /// A one-line sale as the real program sends an excise line: `NLPR` `order` (if any) before
    /// a line whose two tax characters are `letters`; paid on `form` (0 = cash).
    fn taxed_sale(&mut self, check: u64, order: Option<&str>, letters: &str, form: usize) {
        const PRICE: u64 = 2500;
        self.call("PREP1", &ok());
        if let Some(order) = order {
            self.call(&format!("NLPR{order}"), &ok());
        }
        let body = line("Вино", PRICE, 1).replacen("А0", letters, 1);
        self.call(&format!("FICD{body}"), &ok());
        let mut forms = [0; 4];
        forms[form] = PRICE;
        let close = format!(
            "COMP{}{}{}{}{}{}",
            num(PRICE, 10),
            num(0, 10),
            num(forms[3], 10),
            num(forms[2], 10),
            num(forms[1], 10),
            num(forms[0], 10)
        );
        self.call(&close, &close_answer(check, PRICE, 0));
    }
}

/// [`config`] with `tax` instead of its tax map.
fn config_with_tax(tax: &[(&str, u8)]) -> Config {
    let mut config = config();
    config.maps.tax = tax
        .iter()
        .map(|(letters, group)| ((*letters).to_owned(), *group))
        .collect();
    config
}

/// The device's close answer names the tax included in the receipt beside its total: that is no
/// return, in the receipt's comparison or in the shift's before the Z.
#[test]
fn the_tax_in_a_receipt_is_written_down_and_is_not_taken_for_a_return() {
    let answer = |close: CompBuilder| {
        let mut frames = close_answer(0, 0, 0);
        frames[1] = close.to_wire_payload();
        frames
    };
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("PREP1", &ok()); // 2
    tap.call(&format!("FICD{}", line("Вино", 12_000, 1)), &ok()); // 3
    tap.call(
        &format!("COMP{}", comp(12_000, 0, 12_000)),
        &answer(CompBuilder::new(17, 12_000, 0).with_included_tax(2_000, 0)),
    ); // 4
    tap.call("PREP1", &ok()); // 5
    tap.call(&format!("BFCD{}", line("Вино", 6_000, 1)), &ok()); // 6
    tap.call(
        &format!("COMP{}", comp(0, 6_000, 6_000)),
        &answer(CompBuilder::new(18, 0, 6_000).with_included_tax(0, 1_000)),
    ); // 7
    tap.call("NREP", &ok()); // 8
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    let journal = stand.journal();
    assert_eq!(gateway.kinds(), ["SELL", "RETURN", "X_REPORT", "Z_REPORT"]);
    assert_eq!(journal[0]["result"], json!("match"), "{}", journal[0]);
    assert_eq!(
        journal[0]["compare"]["device"],
        json!({"sale_kopecks": 12_000, "return_kopecks": 0, "included_tax_kopecks": 2_000})
    );
    assert_eq!(journal[1]["result"], json!("match"), "{}", journal[1]);
    assert_eq!(
        journal[1]["compare"]["device"],
        json!({"sale_kopecks": 0, "return_kopecks": 6_000, "included_tax_kopecks": 1_000})
    );
    assert_eq!(journal[2]["result"], json!("match"), "{}", journal[2]);
    assert_eq!(journal[2]["shift"]["device"]["returns"], json!(6_000));
    assert_eq!((counts.matched, counts.diverged), (3, 0));
}

/// The journal as (operation, frame, result, code).
fn outcomes(journal: &[Value]) -> Vec<(String, u64, String, String)> {
    journal
        .iter()
        .map(|line| {
            let text = |field: &str| line[field].as_str().unwrap_or("-").to_owned();
            (
                text("op"),
                line["frame"].as_u64().expect("a frame number"),
                text("result"),
                text("code"),
            )
        })
        .collect()
}

fn outcome(op: &str, frame: u64, result: &str, code: &str) -> (String, u64, String, String) {
    (op.to_owned(), frame, result.to_owned(), code.to_owned())
}

/// Receipt content with no receipt open is an operation of its own; nothing after it is taken
/// for a part of a receipt that never began.
#[test]
fn receipt_content_on_its_own_never_begins_a_receipt() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("GCPR1", &ok()); // 2: a printed code, nothing fiscal
    tap.call("PSDt", &ok()); // 3: the client's probe
    tap.call(&format!("FICD{}", line("Хліб", 700, 1)), &ok()); // 4
    tap.call("CAIOI0000010000", &ok()); // 5
    tap.call("NREP", &ok()); // 6
    tap.call("NULL", &ok()); // 7
    tap.sale(17, 2500, 1, 2500); // 8..10
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(
        outcomes(&stand.journal()),
        [
            outcome("FICD", 4, "not_mirrored", "RECEIPT_FRAME_ALONE"),
            outcome("CAIO", 5, "match", "-"),
            outcome("NREP", 6, "match", "-"),
            outcome("NULL", 7, "match", "-"),
            outcome("receipt", 10, "match", "-"),
        ]
    );
    assert_eq!(
        gateway.kinds(),
        ["SERVICE_IN", "X_REPORT", "Z_REPORT", "SHIFT_OPEN", "SELL"]
    );
    assert_eq!(counts.ignored, 4, "CSIN1, UPAS, GCPR and the empty PSDt");

    // A close with no receipt open is a receipt the recording does not hold whole.
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call(
        &format!("COMP{}", comp(2500, 0, 2500)),
        &close_answer(17, 2500, 0),
    ); // 2
    tap.close();
    let files = stand.spool(&tap);
    stand.pass(&mut Fake::new(), &files).expect("a pass");
    assert_eq!(
        outcomes(&stand.journal()),
        [outcome("receipt", 2, "not_mirrored", "PARTIAL_RECEIPT")]
    );
}

/// A Z the device accepted while a receipt stands open in the recording: the receipt is written
/// off as not closed, and the Z goes as any other. One the device refused waits for the receipt's
/// end and has its line too.
#[test]
fn a_z_inside_a_receipt_never_closed_is_mirrored_and_the_receipt_written_off() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("PREP1", &ok()); // 2
    tap.call(&format!("FICD{}", line("Хліб", 700, 1)), &ok()); // 3
    tap.call("KASS", &ok()); // 4
    tap.call("NREP", &refused("SOFTCHECK")); // 5
    let mut gateway = Fake::new();
    let files = stand.spool(&tap);
    stand.pass(&mut gateway, &files).expect("a pass");
    assert!(stand.journal().is_empty(), "the receipt is still open");

    tap.call("NREP", &ok()); // 6
    tap.call("NULL", &ok()); // 7
    tap.sale(17, 2500, 1, 2500); // 8..10
    let files = stand.spool(&tap);
    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(
        outcomes(&stand.journal()),
        [
            outcome("unclosed receipt", 3, "not_mirrored", "RECEIPT_NOT_CLOSED"),
            outcome("NREP", 5, "not_mirrored", "DEVICE_REFUSED"),
            outcome("NREP", 6, "match", "-"),
            outcome("NULL", 7, "match", "-"),
            outcome("receipt", 10, "match", "-"),
        ],
        "the Z has a line of its own"
    );
    assert_eq!(
        gateway.kinds(),
        ["X_REPORT", "Z_REPORT", "SHIFT_OPEN", "SELL"]
    );
    assert_eq!(gateway.keys()[1], key(1, 6));
    assert_eq!(counts.matched, 3);
    assert!(stand.pass(&mut gateway, &files).expect("a pass").is_empty());
}

#[test]
fn every_shift_command_ends_a_receipt_left_open_and_a_refused_one_leaves_it_open() {
    for (command, kind) in [
        ("ZREP", "X_REPORT"),
        ("NULL", "SHIFT_OPEN"),
        ("nrep", "SHIFT_OPEN"),
        ("CAIOI0000010000", "SERVICE_IN"),
        ("CAIOO0000010000", "SERVICE_OUT"),
    ] {
        let stand = Stand::new();
        let mut tap = Tap::new();
        tap.connect(1);
        tap.call("PREP1", &ok()); // 2
        tap.call(command, &ok()); // 3
        let files = stand.spool(&tap);
        let mut gateway = Fake::new();
        gateway.shift_open = kind != "SHIFT_OPEN";
        stand.pass(&mut gateway, &files).expect("a pass");
        assert_eq!(gateway.kinds(), [kind], "{command}");
        assert_eq!(
            outcomes(&stand.journal()),
            [
                outcome("unclosed receipt", 2, "not_mirrored", "RECEIPT_NOT_CLOSED"),
                outcome(&command[..4], 3, "match", "-"),
            ],
            "{command}"
        );

        // Refused by the device: the receipt goes on and closes.
        let stand = Stand::new();
        let mut tap = Tap::new();
        tap.connect(1);
        tap.call("PREP1", &ok()); // 2
        tap.call(command, &refused("SOFTBLOCK")); // 3
        tap.call(&format!("FICD{}", line("Хліб", 700, 1)), &ok()); // 4
        tap.call(
            &format!("COMP{}", comp(700, 0, 700)),
            &close_answer(17, 700, 0),
        ); // 5
        let files = stand.spool(&tap);
        let mut gateway = Fake::new();
        stand.pass(&mut gateway, &files).expect("a pass");
        assert_eq!(gateway.kinds(), ["SELL"], "{command}");
        assert_eq!(
            outcomes(&stand.journal()),
            [
                outcome(&command[..4], 3, "not_mirrored", "DEVICE_REFUSED"),
                outcome("receipt", 5, "match", "-"),
            ],
            "{command}"
        );
    }
}

#[test]
fn a_two_tax_line_goes_under_the_group_of_its_calculation_order_or_names_the_missing_key() {
    let mut tap = Tap::new();
    tap.connect(1);
    tap.taxed_sale(17, Some("БА"), "АБ", 0);
    tap.close();

    let stand = Stand::new();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    stand
        .pass_with(&mut gateway, &files, &config_with_tax(&[("БА", 4)]), None)
        .expect("a pass");
    assert_eq!(gateway.kinds(), ["SELL"]);
    let good = &gateway.posted[0]["payload"]["goods"][0];
    assert_eq!(good["tax_group_1"], json!(4));
    assert_eq!(stand.journal()[0]["result"], json!("match"));

    // The map keyed by the line's own order does not hold it, and says what is missing — in the
    // journal and in `translate`.
    let stand = Stand::new();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    let other_order = config_with_tax(&[("АБ", 4), ("А", 1)]);
    stand
        .pass_with(&mut gateway, &files, &other_order, None)
        .expect("a pass");
    assert!(gateway.posted.is_empty());
    let detail = "frame 2 (FICD), field tax_group: БА is not in --tax-map";
    let journal = stand.journal();
    assert_eq!(journal[0]["code"], json!("TAX_LETTERS_NOT_MAPPED"));
    assert_eq!(journal[0]["detail"], json!(detail));
    let translated = run::translate(&files, &other_order).expect("translates");
    assert_eq!(translated.lines[0]["detail"], json!(detail));

    // A line without tax letters is named as the command line writes it.
    let mut tap = Tap::new();
    tap.connect(1);
    tap.taxed_sale(17, None, "00", 0);
    tap.close();
    let stand = Stand::new();
    let translated = run::translate(&stand.spool(&tap), &config()).expect("translates");
    assert_eq!(
        translated.lines[0]["detail"],
        json!("frame 1 (FICD), field tax_group: - is not in --tax-map")
    );
}

#[test]
fn a_second_zero_receipt_is_ignored_and_a_z_before_any_opening_is_reported_once() {
    let stand = Stand::new();
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    // The recording begins at the end of a shift; after every Z two zero receipts.
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("NREP", &ok()); // 2
    tap.call("NULL", &ok()); // 3
    let mut gateway = Fake::new();
    gateway.shift_open = false;
    // The connection is still open: the second NULL is a later pass's (a restart in between).
    let files = stand.spool(&tap);
    stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect("a pass");
    tap.call("NULL", &ok()); // 4
    tap.sale(1, 2500, 1, 2500); // 5..7
    tap.call("NREP", &ok()); // 8
    tap.call("NULL", &ok()); // 9
    tap.call("NULL", &ok()); // 10
    tap.close();
    let files = stand.spool(&tap);
    stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect("a pass");

    assert_eq!(
        gateway.keys(),
        [
            format!("{}:x", key(1, 2)),
            key(1, 3),
            key(1, 7),
            format!("{}:x", key(1, 8)),
            key(1, 8),
            key(1, 9),
        ],
        "one opening per shift; the first Z is not sent"
    );
    let journal = stand.journal();
    let outcomes: Vec<(&str, &str, &str)> = journal
        .iter()
        .map(|line| {
            let text = |field: &str| line[field].as_str().unwrap_or("-");
            (text("op"), text("result"), text("code"))
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("NREP", "not_mirrored", "NO_SHIFT_SEEN"),
            ("NULL", "match", "-"),
            ("NULL", "ignored", "SHIFT_ALREADY_OPEN"),
            ("receipt", "match", "-"),
            ("NREP", "match", "-"),
            ("NULL", "match", "-"),
            ("NULL", "ignored", "SHIFT_ALREADY_OPEN"),
        ]
    );
    let counters = heartbeat.counters();
    for (name, value) in [
        ("ignored", 4), // CSIN1, UPAS and the two zero receipts
        ("not_mirrored", 1),
        ("not_mirrored.NO_SHIFT_SEEN", 1),
        ("match", 4),
        ("operations_posted", 4),
        ("diverged", 0),
        ("shift_opened", 0),
    ] {
        assert_eq!(counters.get(name), Some(&value), "{name}: {counters:?}");
    }

    // `translate` says the same without a gateway.
    let translated = run::translate(&files, &config()).expect("translates");
    let expected = [
        ("not_mirrored:NO_SHIFT_SEEN", 1),
        ("mirror:SHIFT_OPEN", 2),
        ("ignored:SHIFT_ALREADY_OPEN", 2),
        ("mirror:SELL", 1),
        ("mirror:Z_REPORT", 1),
        ("ignored", 2),
    ];
    assert_eq!(
        translated.summary,
        expected
            .iter()
            .map(|(name, count)| ((*name).to_owned(), *count))
            .collect::<BTreeMap<String, u64>>()
    );
}

/// The program itself, `run --from-now` on a spool that already holds a day: nothing of it is
/// sent; what the device does next is, and the Z compares only that. A later start goes on from
/// the state file, whatever the option says.
#[test]
fn from_now_leaves_out_what_is_recorded_and_sends_what_comes_next() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1); // 0, 1
    tap.sale(1, 2500, 1, 2500); // 2..4: closed before the start
    tap.close();
    tap.connect(2); // 0, 1
    tap.sale(2, 1000, 1, 1000); // 2..4: closed before the start
    tap.call("PREP1", &ok()); // 5: open at the start
    tap.call(&format!("FICD{}", line("Хліб", 700, 1)), &ok()); // 6
    let files = stand.spool(&tap);
    let start = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_maria304-mirror"))
            .args(["run", "--from-now", "--state"])
            .arg(stand.state())
            .arg("--journal")
            .arg(stand.journal_path())
            .args([
                "--device-map",
                &format!("{DEVICE}={REGISTER}"),
                // Nothing answers there: a POST would stop the run.
                "--gateway-map",
                &format!("{REGISTER}=http://127.0.0.1:1"),
                "--cashier-map",
                &format!("{CASHIER_ON_DEVICE}={CASHIER}"),
                "--tax-map",
                "А=1",
            ])
            .args(&files)
            .output()
            .expect("the binary runs")
    };
    let output = start();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        text.contains(r#"{"from_now":{"operations_left_out":2}}"#),
        "{text}"
    );
    assert!(stand.journal().is_empty(), "nothing sent or journalled");

    // The receipt open at the start closes; then the Z: the gateway holds that receipt only, and
    // so does the device's side of the comparison.
    tap.call(
        &format!("COMP{}", comp(700, 0, 700)),
        &close_answer(3, 700, 0),
    ); // 7
    tap.call("NREP", &ok()); // 8
    stand.spool(&tap);
    let output = start();
    assert_eq!(
        output.status.code(),
        Some(2),
        "a second start has something to send, and nobody answers"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("from_now"));

    let mut gateway = Fake::new();
    gateway.shift_open = false;
    stand.pass(&mut gateway, &files).expect("a pass");
    let k = key(2, 7);
    assert_eq!(
        gateway.keys(),
        [
            k.clone(),
            format!("{k}:open"),
            format!("{k}:2"),
            format!("{}:x", key(2, 8)),
            key(2, 8),
        ]
    );
    let journal = stand.journal();
    assert_eq!(journal[1]["op"], json!("NREP"));
    assert_eq!(journal[1]["result"], json!("match"), "{}", journal[1]);
    assert_eq!(journal[1]["shift"]["device"]["sales"], json!(700));
}

/// `NO_SHIFT_SEEN` needs both: no opening seen by the mirror AND no shift open on the gateway.
#[test]
fn a_z_is_withheld_only_when_neither_the_mirror_nor_the_gateway_has_the_shift() {
    // The gateway has a shift open the mirror does not remember: the Z closes it.
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.call("NREP", &ok()); // 2
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.kinds(), ["X_REPORT", "Z_REPORT"]);
    assert_eq!(stand.journal()[0]["result"], json!("match"));

    // The mirror had the shift open and the gateway has none: a divergence, as before — and the
    // next zero receipt opens a shift again.
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(1, 2500, 1, 2500); // 2..4
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    stand.pass(&mut gateway, &files).expect("a pass");
    assert!(load_state(&stand.state())
        .expect("state")
        .open_shifts
        .contains(REGISTER));
    gateway.shift_open = false;
    tap.call("NREP", &ok()); // 5
    tap.call("NULL", &ok()); // 6
    let files = stand.spool(&tap);
    stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(
        gateway.kinds(),
        ["SELL", "X_REPORT", "Z_REPORT", "SHIFT_OPEN"]
    );
    let journal = stand.journal();
    assert_eq!(journal[1]["result"], json!("diverged"));
    assert_eq!(journal[1]["steps"][1]["error_code"], json!("NO_OPEN_SHIFT"));
    assert_eq!(journal[2]["result"], json!("match"));
}

#[test]
fn the_summary_lists_what_is_to_be_mapped_and_only_translate_names_the_cashiers() {
    const OTHER: &str = "Іваненко Прихований";
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(1, 2500, 1, 2500); // А, cash
    tap.taxed_sale(2, Some("БА"), "АБ", 2);
    tap.taxed_sale(3, Some("БА"), "АБ", 0);
    tap.taxed_sale(4, None, "00", 0);
    tap.close();
    let mut other = Tap::new();
    other.cashier = OTHER.to_owned();
    other.clock = 100;
    other.connect(2);
    other.call("NULL", &ok());
    other.close();
    tap.lines.extend(other.lines);

    let stand = Stand::new();
    let files = stand.spool(&tap);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_maria304-mirror"))
        .args(["translate", "--summary", "--device-map"])
        .arg(format!("{DEVICE}={REGISTER}"))
        .arg("--cashier-map")
        .arg(format!("{CASHIER_ON_DEVICE}={CASHIER}"))
        .args(["--tax-map", "А=1"])
        .args(&files)
        .output()
        .expect("the binary runs");
    let text = String::from_utf8(output.stdout).expect("utf-8");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text.lines().count(), 1, "{text}");
    let printed: Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(
        printed["to_map"],
        json!({
            "cashiers": {
                CASHIER_ON_DEVICE: {"operations": 4, "mapped": true},
                OTHER: {"operations": 1, "mapped": false},
            },
            "tax_keys": {
                "-": {"operations": 1, "mapped": false},
                "А": {"operations": 1, "mapped": true},
                "БА": {"operations": 2, "mapped": false},
            },
            "payment_forms": {
                "0": {"operations": 3, "mapped": true},
                "2": {"operations": 1, "mapped": false},
            },
        }),
        "{printed}"
    );
    assert!(!text.contains("Вино") && !text.contains("Хліб"), "{text}");

    // The same recording run: no cashier name in the journal or the heartbeat.
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut gateway = Fake::new();
    stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect("a pass");
    heartbeat.write().expect("written");
    let journal = std::fs::read_to_string(stand.journal_path()).expect("the journal");
    assert_eq!(journal.lines().count(), 5);
    assert!(journal.contains("CASHIER_NOT_MAPPED"), "{journal}");
    let beat = beat(companions.path()).to_string();
    for name in [CASHIER_ON_DEVICE, OTHER, "Іваненко"] {
        assert!(!journal.contains(name), "{name:?} in {journal}");
        assert!(!beat.contains(name), "{name:?} in {beat}");
    }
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

// ── The heartbeat (`--heartbeat-dir`) ───────────────────────────────────

/// The heartbeat file in `dir`, as JSON.
fn beat(dir: &Path) -> Value {
    let text = std::fs::read_to_string(dir.join("maria304-mirror.heartbeat.json"))
        .expect("the heartbeat file");
    serde_json::from_str(&text).expect("the heartbeat is JSON")
}

#[test]
fn the_heartbeat_counts_what_the_run_did_and_says_why_each_divergence_diverged() {
    let stand = Stand::new();
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut tap = Tap::new();
    tap.connect(1); // CSIN1 0, UPAS 1
    tap.sale(17, 2500, 1, 2500); // 2..4: match
    tap.sale(18, 1000, 1, 1000); // 5..7: the gateway refuses
    tap.sale(19, 2500, 1, 2400); // 8..10: the device's sum differs
    tap.call("FIRN00010002", &ok()); // 11: not mirrored
    tap.call("KASS", &ok()); // 12: ignored
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    gateway
        .queued
        .push((key(1, 7), refusal(422, "TAX_GROUP_NOT_ALLOWED")));
    stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect("a pass");

    let counters = heartbeat.counters();
    let expected = [
        ("passes", 1),
        ("match", 1),
        ("diverged", 2),
        ("unverified", 0),
        ("not_mirrored", 1),
        ("not_mirrored.PERIOD_REPORT", 1),
        ("diverged.TAX_GROUP_NOT_ALLOWED", 1),
        ("diverged.SUMS_DIFFER", 1),
        ("operations_posted", 3),
        ("commands_posted", 3),
        ("retries", 0),
        ("gateway_5xx", 0),
        ("gateway_busy_waits", 0),
        ("ignored", 3),
        ("unreadable_lines", 0),
        ("shift_opened", 0),
        ("spool_lines_pending", 0),
        ("spool_gaps", 0),
        ("state_writes_failed", 0),
        ("journal_writes_failed", 0),
        ("heartbeat_writes_failed", 0),
        ("stopped", 0),
    ];
    for (name, value) in expected {
        assert_eq!(counters.get(name), Some(&value), "{name}: {counters:?}");
    }
    assert_eq!(counters.len(), expected.len(), "{counters:?}");

    let errors = heartbeat.errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().all(|e| e.kind == "diverged"));
    let refused = &errors[0].text;
    for part in [
        key(1, 7).as_str(),
        "receipt",
        "device accepted, check 18, sale 1000, return 0 kop",
        "gateway HTTP 422, refused, TAX_GROUP_NOT_ALLOWED: refused by the stand-in",
    ] {
        assert!(refused.contains(part), "{part:?} not in {refused}");
    }
    let differs = &errors[1].text;
    for part in [
        key(1, 10).as_str(),
        "device accepted, check 19, sale 2400, return 0 kop",
        "gateway HTTP 200, accepted, -: -, sale 2500, return 0 kop",
    ] {
        assert!(differs.contains(part), "{part:?} not in {differs}");
    }

    // The file: the companions' contract, the build's identity.
    heartbeat.write().expect("written");
    let file = beat(companions.path());
    let fields: Vec<&str> = file
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    for field in [
        "schema_version",
        "component",
        "version",
        "pid",
        "started_at",
        "updated_at",
        "rss_bytes",
        "host",
        "counters",
        "last_errors",
    ] {
        assert!(fields.contains(&field), "{field} not in {fields:?}");
    }
    assert_eq!(file["schema_version"], json!(1));
    assert_eq!(file["component"], json!("maria304-mirror"));
    assert_eq!(file["version"], json!(maria304_mirror::BUILD_IDENTITY));
    assert_eq!(file["pid"], json!(std::process::id()));
    assert_eq!(file["host"]["os_family"], json!(std::env::consts::OS));
    assert_eq!(file["counters"]["diverged.SUMS_DIFFER"], json!(1));
    assert_eq!(file["last_errors"][1]["kind"], json!("diverged"));
    assert!(file["updated_at"]
        .as_str()
        .is_some_and(|t| t.len() == 20 && t.ends_with('Z')));
    let leftovers: Vec<_> = std::fs::read_dir(companions.path())
        .expect("the folder")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, vec!["maria304-mirror.heartbeat.json".to_owned()]);
}

/// Recognisable invented values where a real day has tax numbers, cashier names, goods, card
/// numbers and passwords — in the spool, the mappings AND the gateway's own message (a gateway
/// may repeat what it was sent): none reaches the heartbeat; an amount in the gateway's message
/// does (owner's rule for the test period).
#[test]
fn no_tax_number_cashier_goods_card_or_password_reaches_the_heartbeat() {
    const NAME: &str = "Петренко Тестовий";
    const TAX_NUMBER: &str = "3012345678";
    const GOODS: &str = "Ковбаса Секретна";
    const CARD: &str = "4111111111111111";
    const PASSWORD: &str = "QzXwPaSs77";
    let stand = Stand::new();
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut config = config();
    config.cashiers = BTreeMap::from([(NAME.to_owned(), TAX_NUMBER.to_owned())]);
    let mut tap = Tap::new();
    tap.cashier = NAME.to_owned();
    tap.unhidden_password = Some(PASSWORD.to_owned());
    tap.connect(1);
    tap.sale_of(GOODS, 17, 2500, 1, 2500); // 2..4: refused, the message repeats it all
    tap.sale_of(GOODS, 18, 2500, 1, 2400); // 5..7: the sums differ
    tap.close();
    let mut other = Tap::new(); // a cashier not mapped
    other.cashier = "Іваненко Прихований".to_owned();
    other.clock = 100;
    other.connect(2);
    other.sale_of(GOODS, 19, 2500, 1, 2500);
    other.close();
    tap.lines.extend(other.lines);
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    gateway.queued.push((
        key(1, 4),
        Reply {
            status: 422,
            body: json!({"ok": false, "request_id": "r", "schema_version": "1.0",
                "error_code": format!("{NAME} {TAX_NUMBER}"),
                "error_message": format!(
                    "cashier {NAME} ({TAX_NUMBER}) sold '{GOODS}' by card {CARD}: total 25.00 not allowed"
                )}),
            retry_after: None,
        },
    ));
    stand
        .pass_with(&mut gateway, &files, &config, Some(&heartbeat))
        .expect("a pass");
    assert_eq!(
        gateway.posted[0]["cashier_id"],
        json!(TAX_NUMBER),
        "the gateway got the real values"
    );

    heartbeat.write().expect("written");
    let raw = std::fs::read_to_string(companions.path().join("maria304-mirror.heartbeat.json"))
        .expect("the file");
    for forbidden in [
        NAME,
        "Петренко",
        "Тестовий",
        TAX_NUMBER,
        GOODS,
        "Ковбаса",
        CARD,
        PASSWORD,
        "Іваненко",
    ] {
        assert!(
            !raw.contains(forbidden),
            "{forbidden:?} in the heartbeat: {raw}"
        );
    }
    let file = beat(companions.path());
    assert_eq!(file["counters"]["diverged"], json!(2));
    assert_eq!(file["counters"]["diverged.other"], json!(1), "{raw}");
    assert_eq!(file["counters"]["diverged.SUMS_DIFFER"], json!(1));
    assert_eq!(
        file["counters"]["not_mirrored.CASHIER_NOT_MAPPED"],
        json!(1),
        "{raw}"
    );
    let refused = file["last_errors"][0]["text"].as_str().expect("a text");
    assert!(refused.contains("total 25.00 not allowed"), "{refused}");
    assert!(
        refused.contains("sold '***' by card ################"),
        "{refused}"
    );
}

#[test]
fn codes_are_counted_by_name_up_to_a_limit_then_as_other_and_the_file_stays_readable() {
    let dir = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(dir.path()).expect("a heartbeat");
    for i in 0..30 {
        heartbeat.add_code("not_mirrored", &format!("CODE_{i:02}"));
        heartbeat.add_code("diverged", &format!("GATEWAY_{i:02}"));
    }
    // A code seen before keeps its own name; a code that is not a plain code is `other`.
    heartbeat.add_code("diverged", "GATEWAY_00");
    heartbeat.add_code("diverged", "лапки \"і\" пробіли");
    let counters = heartbeat.counters();
    let named = |family: &str| {
        counters
            .keys()
            .filter(|k| k.starts_with(&format!("{family}.")) && !k.ends_with(".other"))
            .count()
    };
    assert_eq!(named("not_mirrored"), heartbeat::CODES_KEPT);
    assert_eq!(named("diverged"), heartbeat::CODES_KEPT);
    assert_eq!(counters["not_mirrored.other"], 10);
    assert_eq!(counters["diverged.other"], 11);
    assert_eq!(counters["diverged.GATEWAY_00"], 2);
    // The gateway's reader keeps 64 names, the first in name order: all of them fit.
    assert!(counters.len() <= 64, "{}", counters.len());
    for name in heartbeat::counter::ALL {
        assert!(counters.contains_key(name), "{name}");
    }
}

#[test]
fn the_backlog_is_the_spool_lines_not_dealt_with() {
    let stand = Stand::new();
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut tap = Tap::new();
    tap.connect(1); // reads 0..4: CSIN1, READY, UPAS, DONE, READY
    tap.call("PREP1", &ok()); // reads 5..7
    tap.call(&format!("FICD{}", line("Хліб", 2500, 1)), &ok()); // reads 8..10
    let spool = stand.dir.path().join("spool");
    std::fs::create_dir_all(&spool).expect("spool");
    let path = spool.join(FILE);
    std::fs::write(&path, tap.text()).expect("write");
    let mut gateway = Fake::new();
    stand
        .pass_with(
            &mut gateway,
            std::slice::from_ref(&path),
            &config(),
            Some(&heartbeat),
        )
        .expect("a pass");
    // The login is dealt with; the open receipt (PREP, FICD and their answers) waits.
    assert_eq!(heartbeat.counters()["spool_lines_pending"], 6);

    let comp_text = format!("COMP{}", comp(2500, 0, 2500));
    tap.call(&comp_text, &close_answer(17, 2500, 0));
    tap.close();
    std::fs::write(&path, tap.text()).expect("write");
    stand
        .pass_with(
            &mut gateway,
            std::slice::from_ref(&path),
            &config(),
            Some(&heartbeat),
        )
        .expect("a pass");
    let counters = heartbeat.counters();
    assert_eq!(counters["spool_lines_pending"], 0);
    assert_eq!((counters["match"], counters["passes"]), (1, 2));

    // A closed connection whose last read is a frame cut short by its end: nothing is left
    // there to deal with — it is not backlog for ever.
    let mut cut = Tap::new();
    cut.clock = 200;
    cut.connect(2);
    cut.read("c2d", &[0xFD, b'P', b'R']);
    cut.close();
    tap.lines.extend(cut.lines);
    std::fs::write(&path, tap.text()).expect("write");
    stand
        .pass_with(&mut gateway, &[path], &config(), Some(&heartbeat))
        .expect("a pass");
    assert_eq!(heartbeat.counters()["spool_lines_pending"], 0);
}

#[test]
fn a_run_stopped_by_the_gateway_says_so_and_what_is_left() {
    let stand = Stand::new();
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.sale(18, 1000, 1, 1000);
    tap.close();
    let files = stand.spool(&tap);
    let mut gateway = Fake::new();
    for _ in 0..3 {
        gateway
            .queued
            .push((key(1, 7), refusal(202, "IN_PROGRESS")));
    }
    let stop = stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect_err("stopped");
    assert!(matches!(stop, Stop::GatewayUnreachable { .. }), "{stop}");
    let counters = heartbeat.counters();
    assert_eq!(counters["commands_posted"], 4, "1 + 3 attempts");
    assert_eq!(counters["retries"], 2);
    assert_eq!(counters["operations_posted"], 1);
    assert!(counters["spool_lines_pending"] > 0, "{counters:?}");
    let errors = heartbeat.errors();
    assert_eq!(
        errors.last().map(|e| e.kind.as_str()),
        Some("gateway_unreachable")
    );
    assert!(errors[0].text.contains(&key(1, 7)), "{errors:?}");

    // The next run goes on there; nothing is left.
    stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect("a pass");
    assert_eq!(heartbeat.counters()["spool_lines_pending"], 0);
}

/// An HTTP server that gives one JSON answer to each of `answers` requests, then ends.
fn answering(answers: Vec<Value>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        for answer in answers {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream);
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).expect("header") == 0 || header.trim().is_empty() {
                    break;
                }
            }
            let text = answer.to_string();
            let mut stream = reader.into_inner();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            )
            .expect("answer");
        }
    });
    (base, server)
}

/// The program itself with `--heartbeat-dir`: a register its gateway does not call a test one
/// stops the run before anything is sent — the heartbeat says why, and that it stopped.
#[test]
fn the_program_keeps_a_heartbeat_and_its_last_beat_says_it_stopped_and_why() {
    let stand = Stand::new();
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    tap.close();
    stand.spool(&tap);
    let (base, server) = answering(vec![
        json!({"schema_version": "1.0", "fiscal_number": REGISTER, "fiscal_mode": "prod"}),
    ]);
    let companions = stand.dir.path().join("companions"); // made by the program
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_maria304-mirror"))
        .args(["run", "--state"])
        .arg(stand.state())
        .arg("--journal")
        .arg(stand.journal_path())
        .args([
            "--device-map",
            &format!("{DEVICE}={REGISTER}"),
            "--gateway-map",
            &format!("{REGISTER}={base}"),
            "--cashier-map",
            &format!("{CASHIER_ON_DEVICE}={CASHIER}"),
            "--tax-map",
            "А=1",
            "--heartbeat-dir",
        ])
        .arg(&companions)
        .arg(stand.dir.path().join("spool"))
        .output()
        .expect("the binary runs");
    server.join().expect("the server");
    assert_eq!(output.status.code(), Some(2));
    let file = beat(&companions);
    assert_eq!(file["component"], json!("maria304-mirror"));
    assert_eq!(file["version"], json!(maria304_mirror::BUILD_IDENTITY));
    assert_eq!(file["counters"]["stopped"], json!(1));
    assert_eq!(file["counters"]["passes"], json!(1));
    assert_eq!(file["counters"]["commands_posted"], json!(0));
    let last = &file["last_errors"][0];
    assert_eq!(last["kind"], json!("not_test_register"), "{file}");
    assert!(last["text"]
        .as_str()
        .is_some_and(|t| t.contains("\"prod\"")));
    assert!(stand.journal().is_empty());
}

// ── The gateway's "come back" (HTTP 503 GATEWAY_UPDATING / GATEWAY_STARTING) ────────────

const UPDATING: &str = "GATEWAY_UPDATING";
const STARTING: &str = "GATEWAY_STARTING";

fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// One sale (its key [`key`]`(1, 4)`), and with `second` another after it (`key(1, 7)`).
fn one_sale(stand: &Stand, second: bool) -> Vec<PathBuf> {
    let mut tap = Tap::new();
    tap.connect(1);
    tap.sale(17, 2500, 1, 2500);
    if second {
        tap.sale(18, 1000, 1, 1000);
    }
    tap.close();
    stand.spool(&tap)
}

#[test]
fn updating_twice_then_an_answer_is_one_operation_sent_three_times_under_the_same_key() {
    let stand = Stand::new();
    let files = one_sale(&stand, false);
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut gateway = Fake::new();
    for _ in 0..2 {
        gateway
            .queued
            .push((key(1, 4), come_back(UPDATING, Some("30"))));
    }

    let counts = stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect("a pass");

    assert_eq!(gateway.keys(), vec![key(1, 4); 3]);
    assert_eq!(gateway.posted[0], gateway.posted[2]);
    assert_eq!(gateway.waits, [seconds(30), seconds(30)]);
    assert_eq!((counts.matched, counts.diverged), (1, 0), "{counts:?}");
    let journal = stand.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["result"], json!("match"));
    assert_eq!(journal[0]["steps"].as_array().map(Vec::len), Some(1));
    assert_eq!(journal[0]["steps"][0]["http"], json!(200));
    let counters = heartbeat.counters();
    for (name, value) in [
        ("gateway_busy_waits", 2),
        ("commands_posted", 3),
        ("operations_posted", 1),
        ("retries", 0),
        ("gateway_5xx", 0),
        ("diverged", 0),
    ] {
        assert_eq!(counters.get(name), Some(&value), "{name}: {counters:?}");
    }
    assert!(heartbeat.errors().is_empty(), "{:?}", heartbeat.errors());

    // Done once: the next pass sends nothing.
    gateway.posted.clear();
    stand.pass(&mut gateway, &files).expect("a pass");
    assert!(gateway.posted.is_empty());
}

#[test]
fn starting_without_a_retry_after_or_with_one_that_is_not_seconds_waits_five_seconds() {
    let stand = Stand::new();
    let files = one_sale(&stand, false);
    let mut gateway = Fake::new();
    gateway.queued.push((key(1, 4), come_back(STARTING, None)));
    gateway
        .queued
        .push((key(1, 4), come_back(STARTING, Some("soon"))));

    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(gateway.waits, [seconds(5), seconds(5)]);
    assert_eq!(gateway.keys(), vec![key(1, 4); 3]);
    assert_eq!((counts.matched, counts.diverged), (1, 0));
}

#[test]
fn a_retry_after_is_taken_within_one_and_sixty_seconds() {
    let stand = Stand::new();
    let files = one_sale(&stand, false);
    let mut gateway = Fake::new();
    for retry_after in ["0", "9999", "61", "7"] {
        gateway
            .queued
            .push((key(1, 4), come_back(UPDATING, Some(retry_after))));
    }

    stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(
        gateway.waits,
        [seconds(1), seconds(60), seconds(60), seconds(7)]
    );
}

#[test]
fn a_gateway_that_says_come_back_for_ten_minutes_stops_the_run_and_the_next_run_sends_it_again() {
    let stand = Stand::new();
    let files = one_sale(&stand, true);
    let companions = tempfile::tempdir().expect("a folder");
    let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
    let mut gateway = Fake::new();
    // Far longer than the cap; it would answer after that.
    for _ in 0..100 {
        gateway
            .queued
            .push((key(1, 4), come_back(UPDATING, Some("60"))));
    }

    let stop = stand
        .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
        .expect_err("stopped");

    match &stop {
        Stop::GatewayUnreachable { what, reason } => {
            assert_eq!(what, &key(1, 4));
            assert_eq!(
                reason,
                "it still answers HTTP 503 GATEWAY_UPDATING after 600 s of waiting"
            );
        }
        other => panic!("{other}"),
    }
    // Ten waits of a minute are the ten minutes; the eleventh "come back" stops the run.
    assert_eq!(gateway.waits, vec![seconds(60); 10]);
    assert_eq!(gateway.waits.iter().sum::<Duration>(), run::BUSY_WAIT_CAP);
    assert_eq!(gateway.keys(), vec![key(1, 4); 11]);
    // Not done, not journalled; the sale after it was not sent.
    assert!(stand.journal().is_empty());
    assert!(load_state(&stand.state()).expect("state").done.is_empty());
    assert_eq!(heartbeat.counters()["gateway_busy_waits"], 10);
    let kinds: Vec<String> = heartbeat.errors().into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, ["gateway_unreachable"]);

    // The next run sends it again, under the same key, and goes on.
    gateway.queued.clear();
    gateway.posted.clear();
    let counts = stand.pass(&mut gateway, &files).expect("a pass");
    assert_eq!(gateway.keys(), vec![key(1, 4), key(1, 7)]);
    assert_eq!(counts.matched, 2);
}

#[test]
fn another_503_or_a_busy_code_under_another_status_is_the_gateways_answer_as_before() {
    let with_retry_after = |reply: Reply| Reply {
        retry_after: Some("30".to_owned()),
        ..reply
    };
    for answer in [
        with_retry_after(refusal(503, "NODE_BLOCKED")),
        refusal(503, "FN_NOT_PROVISIONED"),
        refusal(503, "DPS_UNREACHABLE"),
        with_retry_after(refusal(500, UPDATING)),
        refusal(502, STARTING),
    ] {
        let stand = Stand::new();
        let files = one_sale(&stand, false);
        let companions = tempfile::tempdir().expect("a folder");
        let heartbeat = Heartbeat::new(companions.path()).expect("a heartbeat");
        let mut gateway = Fake::new();
        gateway.queued.push((key(1, 4), answer.clone()));

        let counts = stand
            .pass_with(&mut gateway, &files, &config(), Some(&heartbeat))
            .expect("a pass");

        let case = format!("{} {}", answer.status, answer.body["error_code"]);
        assert_eq!(gateway.keys(), [key(1, 4)], "{case}");
        assert!(gateway.waits.is_empty(), "{case}");
        assert_eq!(counts.diverged, 1, "{case}");
        let journal = stand.journal();
        assert_eq!(journal[0]["result"], json!("diverged"), "{case}");
        assert_eq!(
            journal[0]["steps"][0]["http"],
            json!(answer.status),
            "{case}"
        );
        assert_eq!(
            journal[0]["steps"][0]["error_code"], answer.body["error_code"],
            "{case}"
        );
        let counters = heartbeat.counters();
        assert_eq!(counters["gateway_5xx"], 1, "{case}");
        assert_eq!(counters["gateway_busy_waits"], 0, "{case}");
    }
}

#[test]
fn a_status_query_answered_come_back_is_asked_again_and_the_register_still_checked() {
    let stand = Stand::new();
    let files = one_sale(&stand, false);
    let mut gateway = Fake::new();
    gateway.status_queued = vec![come_back(STARTING, Some("5")), come_back(UPDATING, None)];

    let counts = stand.pass(&mut gateway, &files).expect("a pass");

    assert_eq!(gateway.status_calls, 3);
    assert_eq!(gateway.waits, [seconds(5), seconds(5)]);
    assert_eq!(gateway.keys(), [key(1, 4)]);
    assert_eq!(counts.matched, 1);

    // Past the cap: the run stops as for a gateway that does not answer, nothing posted.
    let stand = Stand::new();
    let files = one_sale(&stand, false);
    let mut gateway = Fake::new();
    gateway.status_queued = (0..100).map(|_| come_back(UPDATING, Some("60"))).collect();
    let stop = stand.pass(&mut gateway, &files).expect_err("stopped");
    match &stop {
        Stop::GatewayUnreachable { what, reason } => {
            assert_eq!(what, &format!("GET /v1/status/{REGISTER}"));
            assert!(reason.contains("600 s"), "{reason}");
        }
        other => panic!("{other}"),
    }
    assert_eq!(gateway.status_calls, 11);
    assert!(gateway.posted.is_empty());

    // Any other 503 is the status answer it always was: it does not say the mode — no test
    // register, nothing sent.
    let stand = Stand::new();
    let files = one_sale(&stand, false);
    let mut gateway = Fake::new();
    gateway.status_queued = vec![refusal(503, "FN_NOT_PROVISIONED")];
    let stop = stand.pass(&mut gateway, &files).expect_err("stopped");
    assert!(matches!(stop, Stop::NotTest { .. }), "{stop}");
    assert!(gateway.waits.is_empty());
    assert!(gateway.posted.is_empty());
}

/// The real HTTP client reads `Retry-After` from the status query's answer and from a POST's.
#[test]
fn the_http_gateway_reads_the_retry_after_of_an_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        for (code, retry_after) in [(STARTING, 5), (UPDATING, 30)] {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream);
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
            let text =
                json!({"ok": false, "error_code": code, "error_message": "busy"}).to_string();
            let mut stream = reader.into_inner();
            write!(
                stream,
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nRetry-After: {retry_after}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            )
            .expect("answer");
        }
    });
    let mut gateway = HttpGateway::new(
        BTreeMap::from([(REGISTER.to_owned(), base)]),
        Duration::from_secs(10),
    );

    let status = gateway.status(REGISTER).expect("status");
    let reply = gateway
        .post(
            REGISTER,
            &json!({"command_type": "SELL", "idempotency_key": "k"}),
        )
        .expect("post");
    server.join().expect("the server");

    assert_eq!(
        (status.status, status.retry_after.as_deref()),
        (503, Some("5"))
    );
    assert!(run::is_gateway_busy(&status));
    assert_eq!(
        (reply.status, reply.retry_after.as_deref()),
        (503, Some("30"))
    );
    assert!(run::is_gateway_busy(&reply));
}
