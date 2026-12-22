//! The mirror over the recording of a register on a COM port (`maria304-tap --listen-serial`).
//! What it has and a TCP one does not (`windows/maria304-tap/README.md`, "What is recorded"):
//! ONE connection — the link, both ports open — lasts for days and across day files; its events
//! (`ports_open`, `lines`, `open`, `close`, `line_error`, `ports_closed`) are numbered together
//! with its reads; `open` / `close` are the cash-register program opening and closing ITS end;
//! a probe byte `0x55` starts the program's session over, without CRC until its `CSIN1`.
//!
//! The recordings are invented, written here as the tap writes them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use maria304_driver::protocol::CompBuilder;
use maria304_driver::session::canonical::{Maps, PaymentTarget};
use maria304_driver::wire::encode_frame;
use maria304_mirror::frames::{assemble, Crc};
use maria304_mirror::heartbeat::Heartbeat;
use maria304_mirror::run::{self, pass_line, Config, Counts, Gateway, Reply, Retry, Runner};
use maria304_mirror::spool as mirror_spool;
use serde_json::{json, Value};

/// What the tap's own reader takes from its crate (`crate::spool`), so that its source — the
/// very file, not a copy — is built into this test: the tap and the mirror share no package.
mod spool {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Dir {
        C2d,
        D2c,
    }

    impl Dir {
        pub fn as_str(self) -> &'static str {
            match self {
                Dir::C2d => "c2d",
                Dir::D2c => "d2c",
            }
        }

        pub fn parse(text: &str) -> Option<Self> {
            match text {
                "c2d" => Some(Dir::C2d),
                "d2c" => Some(Dir::D2c),
                _ => None,
            }
        }
    }

    pub fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn unhex(text: &str) -> Option<Vec<u8>> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
            .collect()
    }
}

#[allow(dead_code, clippy::all)]
#[path = "../../maria304-tap/src/frames.rs"]
mod tap_reader;

const PORT: &str = "COM1";
const REGISTER: &str = "4000000001";
const FILE: &str = "frames-20261216.jsonl";
/// The link's number in the spool.
const LINK: u64 = 4;
/// Service cash in.
const CASH_IN: &str = "CAIOI0000010000";
/// The most a test may take; past it the test fails, saying which.
const LIMIT: Duration = Duration::from_secs(5);

/// `body` on a thread of its own, for [`LIMIT`] at most.
fn limited(what: &str, body: impl FnOnce() + Send + 'static) {
    let (done, ended) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match ended.recv_timeout(LIMIT) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what}: did not end within {} s", LIMIT.as_secs())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panicked) = thread.join() {
                std::panic::resume_unwind(panicked);
            }
        }
    }
}

// ── The recording ────────────────────────────────────────────────────────

fn ok() -> Vec<String> {
    vec!["DONE".to_owned(), "READY".to_owned()]
}

/// One connection of a spool, written as the tap writes it: a link of the serial mode, or
/// (`serial: false`) a TCP connection, whose events carry no number.
struct Tap {
    lines: Vec<String>,
    serial: bool,
    conn: u64,
    n: u64,
    clock: u32,
    crc: bool,
}

impl Tap {
    fn bare(serial: bool, n: u64) -> Self {
        Self {
            lines: Vec::new(),
            serial,
            conn: LINK,
            n,
            clock: 0,
            crc: false,
        }
    }

    /// The tap started, both ports open.
    fn link() -> Self {
        let mut tap = Self::bare(true, 0);
        tap.own("start", json!({"mode": "serial"}));
        tap.own("port_open", json!({"side": "device", "port": PORT}));
        tap.event(
            "ports_open",
            json!({"listen_port": "COM11", "device_port": PORT, "settings": "115200 8E2"}),
        );
        tap.event(
            "lines",
            json!({"side": "device", "port": PORT, "cts": true}),
        );
        tap
    }

    /// A link with the program's session begun and the cashier logged in: client frames
    /// `CSIN1` (0) and `UPAS` (1).
    fn logged_in() -> Self {
        let mut tap = Self::link();
        tap.program_opens();
        tap.probe();
        tap.login();
        tap
    }

    fn ts(&mut self) -> String {
        self.clock += 1;
        format!(
            "2026-12-16T10:{:02}:{:02}.000+02:00",
            self.clock / 60 % 60,
            self.clock % 60
        )
    }

    /// An event of the tap itself (connection 0, no number).
    fn own(&mut self, ev: &str, detail: Value) {
        let ts = self.ts();
        self.lines
            .push(json!({"v": 1, "ts": ts, "conn": 0, "ev": ev, "detail": detail}).to_string());
    }

    fn event(&mut self, ev: &str, detail: Value) {
        let ts = self.ts();
        let mut line = json!({"v": 1, "ts": ts, "conn": self.conn, "ev": ev, "detail": detail});
        if self.serial {
            line["n"] = json!(self.n);
            self.n += 1;
        }
        self.lines.push(line.to_string());
    }

    /// `bytes` as the port hands them over, three at a time, merged into one line by the tap.
    fn read(&mut self, dir: &str, bytes: &[u8]) {
        let ts = self.ts();
        let reads = bytes.len().div_ceil(3) as u64;
        let mut line = json!({"v": 1, "ts": ts, "conn": self.conn, "n": self.n, "dir": dir,
                              "hex": spool::hex(bytes)});
        if reads > 1 {
            line["reads"] = json!(reads);
            line["ts_last"] = json!(self.ts());
        }
        self.n += reads;
        self.lines.push(line.to_string());
    }

    /// `count` records the tap could not write: their numbers are used, their lines not there.
    fn lose(&mut self, count: u64) {
        self.n += count;
    }

    fn frame(&self, text: &str) -> Vec<u8> {
        encode_frame(text, self.crc).expect("a frame")
    }

    fn send(&mut self, text: &str) {
        let bytes = self.frame(text);
        self.read("c2d", &bytes);
    }

    fn answer(&mut self, answer: &[String]) {
        for reply in answer {
            let bytes = self.frame(reply);
            self.read("d2c", &bytes);
        }
    }

    fn call(&mut self, text: &str, answer: &[String]) {
        self.send(text);
        self.answer(answer);
    }

    /// The program opens its end of the port.
    fn program_opens(&mut self) {
        self.event(
            "lines",
            json!({"side": "client", "port": "COM11", "dsr": true}),
        );
        self.event(
            "open",
            json!({"peer": "COM11", "device": PORT, "seen_as": "DSR/DCD on"}),
        );
    }

    /// The program closes its end; the link goes on.
    fn program_closes(&mut self) {
        self.event(
            "lines",
            json!({"side": "client", "port": "COM11", "dsr": false}),
        );
        self.event("close", json!({"reason": "client_closed"}));
    }

    /// The program's session starts over: a probe, the register's `READY`, no CRC from here.
    fn probe(&mut self) {
        self.crc = false;
        self.read("c2d", &[0x55]);
        self.answer(&["READY".to_owned()]);
    }

    /// `CSIN1` (CRC on from here) and `UPAS`, its password and CRC hidden by the tap.
    fn login(&mut self) {
        self.call("CSIN1", &["READY".to_owned()]);
        self.crc = true;
        let mut bytes = self.frame("UPAS1234567890Касир 1");
        bytes[5..15].fill(b'*');
        let end = bytes.len();
        bytes[end - 2..].fill(b'*');
        self.read("c2d", &bytes);
        self.answer(&ok());
    }

    /// `PREP` and one line of 25.00: two client frames.
    fn open_receipt(&mut self) {
        self.call("PREP1", &ok());
        // Name, sum, price, quantity 1, tax letter А, article 7, no discount.
        let line = format!(
            "{:<24}{:09}{:09}{:06}10А0{:09}0{:13}{:09}",
            "Хліб", 2500, 2500, 1, 7, "", 0
        );
        self.call(&format!("FICD{line}"), &ok());
    }

    /// The receipt's close, 25.00 in cash.
    fn send_close(&mut self) {
        self.send(&format!(
            "COMP{:010}{:010}{:010}{:010}{:010}{:010}",
            2500, 0, 0, 0, 0, 2500
        ));
    }

    fn answer_close(&mut self, check: u64) {
        let comp = format!("COMP{}", CompBuilder::new(check, 2500, 0).to_body());
        self.answer(&[
            "WAIT".to_owned(),
            comp,
            "DONE".to_owned(),
            "READY".to_owned(),
        ]);
    }

    /// A sale of 25.00: three client frames.
    fn sale(&mut self, check: u64) {
        self.open_receipt();
        self.send_close();
        self.answer_close(check);
    }

    fn cash_in(&mut self) {
        self.call(CASH_IN, &ok());
    }
}

// ── The stand ────────────────────────────────────────────────────────────

/// A test register's gateway that accepts everything.
#[derive(Default)]
struct Fake {
    posted: Vec<Value>,
}

impl Fake {
    /// What was sent: the command and the client frame its key names.
    fn sent(&self) -> Vec<(String, u64)> {
        self.posted
            .iter()
            .map(|command| {
                let key = command["idempotency_key"].as_str().unwrap();
                let frame = key
                    .strip_prefix(&format!("m304mirror:{FILE}:{LINK}:"))
                    .unwrap_or_else(|| panic!("{key}"));
                (
                    command["command_type"].as_str().unwrap().to_owned(),
                    frame.parse().unwrap(),
                )
            })
            .collect()
    }
}

impl Gateway for Fake {
    fn post(&mut self, _register: &str, command: &Value) -> Result<Reply, String> {
        self.posted.push(command.clone());
        let totals = &command["payload"]["totals"];
        Ok(Reply {
            status: 200,
            body: json!({"ok": true, "document_state": "ACK", "fiscal_id": "F",
                         "sale_total_kopecks": totals["sale_kopecks"].as_i64().unwrap_or(0),
                         "return_total_kopecks": totals["return_kopecks"].as_i64().unwrap_or(0)}),
            retry_after: None,
        })
    }

    fn status(&mut self, _register: &str) -> Result<Reply, String> {
        Ok(Reply {
            status: 200,
            body: json!({"fiscal_mode": "test"}),
            retry_after: None,
        })
    }
}

fn sent(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
    expected
        .iter()
        .map(|(kind, frame)| ((*kind).to_owned(), *frame))
        .collect()
}

struct Stand {
    dir: tempfile::TempDir,
    gateway: Fake,
    heartbeat: Heartbeat,
}

impl Stand {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("spool")).unwrap();
        let heartbeat = Heartbeat::new(&dir.path().join("companions")).unwrap();
        Self {
            dir,
            gateway: Fake::default(),
            heartbeat,
        }
    }

    fn write(&self, lines: &[String]) {
        let path = self.dir.path().join("spool").join(FILE);
        std::fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    }

    fn files(&self) -> Vec<PathBuf> {
        mirror_spool::spool_files(&self.dir.path().join("spool")).unwrap()
    }

    fn with_runner<T>(&mut self, act: impl FnOnce(&mut Runner<'_, Fake>, &[PathBuf]) -> T) -> T {
        let config = Config {
            devices: BTreeMap::from([(PORT.to_owned(), REGISTER.to_owned())]),
            cashiers: BTreeMap::from([("Касир 1".to_owned(), "csh-1".to_owned())]),
            maps: Maps {
                tax: BTreeMap::from([("А".to_owned(), 1)]),
                payment: BTreeMap::from([(0, PaymentTarget::Cash)]),
            },
        };
        let files = self.files();
        let mut runner = Runner {
            gateway: &mut self.gateway,
            config: &config,
            retry: Retry {
                attempts: 1,
                pause: Duration::ZERO,
            },
            state_path: &self.dir.path().join("mirror.state.json"),
            journal_path: &self.dir.path().join("mirror.journal.jsonl"),
            verified: &mut BTreeSet::new(),
            heartbeat: Some(&self.heartbeat),
            stop_requested: &run::never_stopped,
        };
        act(&mut runner, &files)
    }

    /// A pass over what the tap has written so far.
    fn pass(&mut self, tap: &Tap) -> Counts {
        self.write(&tap.lines);
        self.with_runner(|runner, files| runner.pass(files).expect("a pass"))
    }

    /// The journal's lines that are not a match: their code and client frame.
    fn not_matched(&self) -> Vec<(String, u64)> {
        std::fs::read_to_string(self.dir.path().join("mirror.journal.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["result"] != json!("match"))
            .map(|line| {
                let code = line["code"].as_str().unwrap_or("?").to_owned();
                (code, line["frame"].as_u64().unwrap())
            })
            .collect()
    }
}

// ── (a) … (h) ────────────────────────────────────────────────────────────

#[test]
fn a_live_link_with_no_close_in_it_has_every_operation_sent() {
    limited("a live link", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.sale(17);
        tap.cash_in();
        stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SELL", 4), ("SERVICE_IN", 5)]),
            "the link is open and every line of it is there"
        );
        // The next operation goes on the next pass, once.
        tap.event(
            "line_error",
            json!({"side": "device", "port": PORT, "framing": 1}),
        );
        tap.cash_in();
        stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SELL", 4), ("SERVICE_IN", 5), ("SERVICE_IN", 6)])
        );
        assert_eq!(stand.not_matched(), sent(&[]));
    });
}

#[test]
fn b_a_day_file_that_begins_in_the_middle_of_a_link_is_mirrored() {
    limited("a day file", || {
        let mut stand = Stand::new();
        // Midnight fell into an answer: this file has its second half only. The program opens
        // the port in the morning; nothing in the file says the link began, or ended.
        let mut tap = Tap::bare(true, 312_406);
        tap.read("d2c", &encode_frame("READY", true).unwrap()[4..]);
        tap.program_opens();
        tap.probe();
        tap.login();
        tap.sale(17);
        tap.cash_in();
        let counts = stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SELL", 4), ("SERVICE_IN", 5)]),
            "a first line with a large number is where the file begins, not a hole"
        );
        assert_eq!(pass_line(&counts)["pass"]["spool_gaps"], Value::Null);
        assert_eq!(stand.not_matched(), sent(&[]));
    });
}

#[test]
fn c_an_answer_after_the_program_closed_its_port_is_still_the_answer() {
    limited("an answer after `close`", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.open_receipt();
        tap.send_close();
        tap.program_closes();
        stand.pass(&tap);
        assert_eq!(
            stand.not_matched(),
            sent(&[]),
            "`close` does not end the link: the register may still answer"
        );
        assert_eq!(stand.gateway.sent(), sent(&[]));
        tap.answer_close(17);
        tap.program_opens();
        tap.probe();
        tap.login(); // client frames 5, 6
        tap.cash_in();
        stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SELL", 4), ("SERVICE_IN", 7)])
        );
        assert_eq!(stand.not_matched(), sent(&[]));
    });
}

#[test]
fn c_the_answer_to_a_probe_is_not_the_answer_to_the_command_before_it() {
    limited("a command never answered", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.send(CASH_IN);
        tap.program_closes();
        tap.program_opens();
        tap.probe();
        stand.pass(&tap);
        assert_eq!(
            stand.not_matched(),
            sent(&[]),
            "no later command yet: not judged unanswered"
        );
        assert_eq!(stand.gateway.sent(), sent(&[]), "READY answered the probe");
        tap.login();
        stand.pass(&tap);
        assert_eq!(stand.gateway.sent(), sent(&[]));
        assert_eq!(stand.not_matched(), sent(&[("DEVICE_NO_ANSWER", 2)]));
    });
}

#[test]
fn d_frames_after_a_probe_are_cut_without_crc_until_csin1() {
    limited("a probe", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.cash_in();
        tap.probe();
        tap.call("CONF", &["CONF0000".to_owned(), "READY".to_owned()]);
        tap.cash_in();
        tap.login();
        tap.cash_in();
        stand.pass(&tap);

        let spool = mirror_spool::read(&stand.files()).unwrap();
        let frames = assemble(&spool.connections[0]).frames;
        let of = |dir| -> Vec<(&str, Crc)> {
            frames
                .iter()
                .filter(|frame| frame.dir == dir)
                .map(|frame| (frame.text.as_str(), frame.crc))
                .collect()
        };
        const LOGIN: &str = "UPAS**********Касир 1";
        assert_eq!(
            of(mirror_spool::Dir::C2d),
            [
                ("CSIN1", Crc::None),
                (LOGIN, Crc::Hidden),
                (CASH_IN, Crc::Ok),
                ("CONF", Crc::None),
                (CASH_IN, Crc::None),
                ("CSIN1", Crc::None),
                (LOGIN, Crc::Hidden),
                (CASH_IN, Crc::Ok),
            ]
        );
        assert_eq!(
            of(mirror_spool::Dir::D2c),
            [
                ("READY", Crc::None), // the first probe's
                ("READY", Crc::None),
                ("DONE", Crc::Ok),
                ("READY", Crc::Ok),
                ("DONE", Crc::Ok),
                ("READY", Crc::Ok),
                ("READY", Crc::None), // the second probe's
                ("CONF0000", Crc::None),
                ("READY", Crc::None),
                ("DONE", Crc::None),
                ("READY", Crc::None),
                ("READY", Crc::None),
                ("DONE", Crc::Ok),
                ("READY", Crc::Ok),
                ("DONE", Crc::Ok),
                ("READY", Crc::Ok),
            ]
        );
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SERVICE_IN", 2), ("SERVICE_IN", 4), ("SERVICE_IN", 7)])
        );
    });
}

#[test]
fn e_a_hole_costs_the_operation_open_across_it_and_nothing_after() {
    limited("a hole", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.sale(17); // client frames 2, 3, 4
        tap.open_receipt(); // 5, 6
        let hole = tap.n;
        tap.lose(2);
        tap.send_close(); // 7: a close whose PREP is before the hole
        tap.answer_close(18);
        tap.sale(19); // 8, 9, 10
        tap.cash_in(); // 11
        let counts = stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SELL", 4), ("SELL", 10), ("SERVICE_IN", 11)]),
            "everything outside the hole is mirrored"
        );
        assert_eq!(
            stand.not_matched(),
            sent(&[("SPOOL_GAP", 6), ("PARTIAL_RECEIPT", 7)])
        );
        // The line `run` prints and the service logs names the hole; the heartbeat counts it.
        assert_eq!(
            pass_line(&counts)["pass"]["spool_gaps"],
            json!([{"file": FILE, "conn": LINK, "from": hole, "to": hole + 1}])
        );
        assert_eq!(stand.heartbeat.counters().get("spool_gaps"), Some(&1));
        // Once: not again at every pass.
        let again = stand.pass(&tap);
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(stand.heartbeat.counters().get("spool_gaps"), Some(&1));
    });
}

#[test]
fn e_a_line_still_on_its_way_to_the_file_is_waited_for_and_is_no_hole() {
    limited("a late line", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.cash_in(); // its request's line comes after the two of its answer
        let whole = tap.lines.clone();
        let late = tap.lines.len() - 3;
        tap.lines.remove(late);
        stand.pass(&tap);
        assert_eq!(stand.gateway.sent(), sent(&[]));
        tap.lines = whole;
        let counts = stand.pass(&tap);
        assert_eq!(stand.gateway.sent(), sent(&[("SERVICE_IN", 2)]));
        assert_eq!(pass_line(&counts)["pass"]["spool_gaps"], Value::Null);
        assert_eq!(stand.not_matched(), sent(&[]));
    });
}

#[test]
fn f_from_now_in_the_middle_of_a_link_reads_its_beginning_and_sends_what_ends_later() {
    limited("--from-now", || {
        let mut stand = Stand::new();
        let mut tap = Tap::logged_in();
        tap.sale(17);
        tap.open_receipt(); // 5, 6: open at the mirror's start, CRC on
        stand.write(&tap.lines);
        let left_out = stand.with_runner(|runner, files| {
            runner.start_from_now(files).expect("the state is written")
        });
        assert_eq!(left_out, Some(1), "the first sale");
        stand.pass(&tap);
        assert_eq!(stand.gateway.sent(), sent(&[]));
        tap.send_close();
        tap.answer_close(18);
        tap.cash_in();
        stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SELL", 7), ("SERVICE_IN", 8)]),
            "the cashier, the CRC and the open receipt are known from before the start"
        );
        assert_eq!(stand.not_matched(), sent(&[]));
    });
}

#[test]
fn g_the_end_of_a_port_session_completes_the_last_frame_without_crc() {
    limited("the last frame without CRC", || {
        for ports_closed in [false, true] {
            let mut stand = Stand::new();
            let mut tap = Tap::logged_in();
            tap.cash_in(); // 2
            tap.probe();
            tap.cash_in(); // 3: no CRC — its two next bytes would say so, and none come
            stand.pass(&tap);
            assert_eq!(stand.gateway.sent(), sent(&[("SERVICE_IN", 2)]));
            if ports_closed {
                tap.event("ports_closed", json!({"reason": "device_error"}));
            } else {
                tap.program_closes();
            }
            stand.pass(&tap);
            assert_eq!(
                stand.gateway.sent(),
                sent(&[("SERVICE_IN", 2), ("SERVICE_IN", 3)]),
                "ports_closed: {ports_closed}"
            );
        }
    });
}

#[test]
fn g_a_link_ends_with_ports_closed_or_with_the_tap() {
    limited("the end of a link", || {
        for end in ["ports_closed", "stop", "start"] {
            let mut stand = Stand::new();
            let mut tap = Tap::logged_in();
            tap.open_receipt();
            tap.program_closes();
            stand.pass(&tap);
            assert_eq!(stand.not_matched(), sent(&[]), "{end}: the link goes on");
            if end == "ports_closed" {
                tap.event(end, json!({"reason": "device_error"}));
            } else {
                // The tap stopped, or came back after a power cut that left no `stop`.
                tap.own(end, json!({"mode": "serial"}));
            }
            stand.pass(&tap);
            assert_eq!(
                stand.not_matched(),
                sent(&[("RECEIPT_NOT_CLOSED", 3)]),
                "{end}"
            );
        }
    });
}

#[test]
fn h_a_tcp_recording_is_read_as_before() {
    limited("a TCP recording", || {
        let mut stand = Stand::new();
        let mut tap = Tap::bare(false, 0);
        tap.own("start", json!({"mode": "tcp"}));
        tap.event("open", json!({"peer": "127.0.0.1:50000", "device": PORT}));
        tap.login();
        tap.cash_in(); // 2
        tap.open_receipt(); // 3, 4
        stand.pass(&tap);
        assert_eq!(stand.gateway.sent(), sent(&[("SERVICE_IN", 2)]));
        // A read missing from an open connection holds everything after it back.
        tap.lose(1);
        tap.cash_in(); // 5
        tap.cash_in(); // 6
        tap.send(CASH_IN); // 7: never answered
        stand.pass(&tap);
        assert_eq!(stand.gateway.sent(), sent(&[("SERVICE_IN", 2)]));
        assert_eq!(stand.not_matched(), sent(&[]));
        // Its `close` is the end: the streams restart after the hole, nothing more is waited for.
        tap.event("close", json!({"reason": "client_closed"}));
        let counts = stand.pass(&tap);
        assert_eq!(
            stand.gateway.sent(),
            sent(&[("SERVICE_IN", 2), ("SERVICE_IN", 5), ("SERVICE_IN", 6)])
        );
        assert_eq!(
            stand.not_matched(),
            sent(&[("RECEIPT_NOT_CLOSED", 4), ("DEVICE_NO_ANSWER", 7)])
        );
        assert_eq!(pass_line(&counts)["pass"]["spool_gaps"], Value::Null);
    });
}

// ── One stream, two readers ──────────────────────────────────────────────

#[test]
fn the_mirror_cuts_a_serial_stream_into_the_frames_the_taps_own_reader_does() {
    limited("two readers", || {
        let mut tap = Tap::logged_in();
        tap.sale(17);
        // A logo: after the register's LBMP frame the program's bytes are raw data, whatever
        // they look like, until the register speaks again.
        tap.call("LBMP0001", &["LBMP0001".to_owned()]);
        tap.read("c2d", &[0x55, 0x01, 0x02, 0xFD]);
        let looks_like_a_frame = tap.frame("CAIOI0000099999");
        tap.read("c2d", &looks_like_a_frame);
        tap.answer(&ok());
        tap.cash_in();
        // An empty packet, a packet too short for a frame, bytes of no frame.
        tap.read("c2d", &[0xFD, 0x01, 0xFE]);
        tap.read("c2d", &[0xFD, b'A', b'B', 0xFE]);
        tap.read("d2c", &[0x00, 0x41]);
        tap.cash_in();
        // An answer damaged on the line: a CRC that does not check out.
        tap.send(CASH_IN);
        let mut damaged = tap.frame("DONE");
        let last = damaged.len() - 1;
        damaged[last] ^= 0x01;
        tap.read("d2c", &damaged);
        tap.answer(&["READY".to_owned()]);
        // The session starts over, first with the port closed between, then without; a probe
        // right behind a frame without CRC.
        tap.program_closes();
        tap.program_opens();
        tap.probe();
        tap.call("SYNC", &["READY".to_owned()]);
        tap.cash_in();
        tap.probe();
        tap.login();
        tap.cash_in();
        // Lines lost in the middle of a frame.
        let request = tap.frame(CASH_IN);
        tap.read("c2d", &request[..6]);
        tap.lose(3);
        tap.answer(&ok());
        tap.cash_in();
        tap.event("ports_closed", json!({"reason": "stop"}));

        let stand = Stand::new();
        stand.write(&tap.lines);
        let files = stand.files();
        let theirs: Vec<(String, String, String, u64, String)> = tap_reader::read_files(&files)
            .unwrap()
            .lines
            .into_iter()
            .filter_map(|line| match &line.entry {
                tap_reader::Entry::Frame { dir, payload, crc } => Some((
                    dir.as_str().to_owned(),
                    tap_reader::cp866(payload),
                    crc.as_str().to_owned(),
                    line.n.unwrap(),
                    line.ts.clone(),
                )),
                _ => None,
            })
            .collect();
        let spool = mirror_spool::read(&files).unwrap();
        let ours: Vec<(String, String, String, u64, String)> = assemble(&spool.connections[0])
            .frames
            .into_iter()
            .map(|frame| {
                let dir = match frame.dir {
                    mirror_spool::Dir::C2d => "c2d",
                    mirror_spool::Dir::D2c => "d2c",
                };
                let crc = match frame.crc {
                    Crc::Ok => "ok",
                    Crc::Bad => "bad",
                    Crc::None => "none",
                    Crc::Hidden => "redacted",
                };
                (
                    dir.to_owned(),
                    frame.text,
                    crc.to_owned(),
                    frame.n,
                    frame.ts,
                )
            })
            .collect();
        assert!(theirs.len() > 40, "{theirs:?}");
        assert_eq!(ours, theirs);
    });
}
