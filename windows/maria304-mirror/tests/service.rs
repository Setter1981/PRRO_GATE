//! The mirror as a Windows service — every part that does not need Windows: the `service`
//! command line and its round trip through the command line the service manager keeps, the
//! service's log, and the loop the service runs (a stop seen between two operations, in a wait
//! and in a request; a pass that fails tried again after a pause; what cannot mend by itself
//! ending the service). The first half mirrors `windows/webcheck-mirror/tests/service.rs`.
//!
//! All data is invented.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use maria304_driver::session::canonical::{Maps, PaymentTarget};
use maria304_driver::wire::encode_frame;
use maria304_mirror::run::{
    from_now_line, pass_line, Config, Counts, Gateway, Reply, Retry, Settings,
};
use maria304_mirror::service::{self, Command, DailyLog, Follow, StopSignal, Timing, Unhurried};
use serde_json::{json, Value};

const DEVICE: &str = "192.0.2.10:9100";
const REGISTER: &str = "4000000001";
const FILE: &str = "frames-20261216.jsonl";

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

// ── the `service` command line ───────────────────────────────────────────

#[test]
fn the_service_options_come_before_the_separator_and_everything_after_it_is_runs() {
    let command = service::parse(&strings(&[
        "install",
        "--name",
        "PrroMaria304Mirror",
        "--log-dir",
        r"C:\PRRO Rig\logs",
        "--",
        "--state",
        "s",
        "--name",
        "not the service's",
        "--",
        "x",
    ]))
    .unwrap();
    assert_eq!(
        command,
        Command::Install {
            name: "PrroMaria304Mirror".to_owned(),
            log_dir: Some(PathBuf::from(r"C:\PRRO Rig\logs")),
            run_args: strings(&["--state", "s", "--name", "not the service's", "--", "x"]),
        }
    );
    assert_eq!(
        service::parse(&strings(&["run", "--name", "M", "--", "--follow"])).unwrap(),
        Command::Run {
            name: "M".to_owned(),
            log_dir: None,
            run_args: strings(&["--follow"]),
        }
    );
    assert_eq!(
        service::parse(&strings(&["uninstall", "--name", "M"])).unwrap(),
        Command::Uninstall {
            name: "M".to_owned(),
            wait: Duration::from_secs(90),
        }
    );
    assert_eq!(
        service::parse(&strings(&[
            "uninstall",
            "--wait-seconds",
            "15",
            "--name",
            "M"
        ]))
        .unwrap(),
        Command::Uninstall {
            name: "M".to_owned(),
            wait: Duration::from_secs(15),
        }
    );
}

#[test]
fn a_service_command_that_is_incomplete_or_wrong_is_refused_saying_what_is_wrong() {
    let too_long = "x".repeat(81);
    let cases: [(&[&str], &str); 14] = [
        (&[], "service needs install | uninstall | run"),
        (
            &["start", "--name", "M"],
            "service start: expected install | uninstall | run",
        ),
        (
            &["install", "--", "--follow"],
            "service install needs --name NAME",
        ),
        (&["uninstall"], "service uninstall needs --name NAME"),
        (
            &["install", "--name"],
            "service install: --name needs a value",
        ),
        (
            &["install", "--name", "M"],
            "service install: put `--` between --name NAME and the arguments of `run`",
        ),
        (&["run", "--name", "M"], "service run: put `--`"),
        // `run`'s options without the separator are not taken for the service's.
        (
            &["install", "--name", "M", "--state", "s", "--"],
            "service install: unexpected argument --state",
        ),
        (
            &["install", "--name", "two words", "--"],
            "service name \"two words\": 1-80 latin letters",
        ),
        (
            &["install", "--name", too_long.as_str(), "--"],
            "service name \"xxxxxxxxxx",
        ),
        (
            &["uninstall", "--name", "M", "--log-dir", "x"],
            "service uninstall: unexpected argument --log-dir",
        ),
        (
            &["uninstall", "--name", "M", "--wait-seconds", "0"],
            "--wait-seconds 0: a number of seconds, 1..3600",
        ),
        (
            &["uninstall", "--name", "M", "--wait-seconds", "soon"],
            "--wait-seconds soon: a number of seconds",
        ),
        (
            &["uninstall", "--name", "M", "--", "x"],
            "service uninstall takes no `--`",
        ),
    ];
    for (args, expected) in cases {
        let error = service::parse(&strings(args)).unwrap_err();
        assert!(error.starts_with(expected), "{args:?}: {error}");
    }
}

/// How each launch argument is written into the service's command line: windows-service
/// 0.8.1, `shell_escape::escape` (src/shell_escape.rs), the crate `service_windows` registers
/// the service with. Quoted only when needed; backslashes doubled only before a quote and at
/// the end of a quoted argument.
fn escape(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains(['"', ' ', '\n', '\t', '\x0B']) {
        return arg.to_owned();
    }
    let mut escaped = String::from('"');
    let mut chars = arg.chars().peekable();
    loop {
        let mut slashes = 0;
        while chars.next_if_eq(&'\\').is_some() {
            slashes += 1;
        }
        match chars.next() {
            Some('"') => {
                escaped.push_str(&"\\".repeat(slashes * 2 + 1));
                escaped.push('"');
            }
            Some(c) => {
                escaped.push_str(&"\\".repeat(slashes));
                escaped.push(c);
            }
            None => {
                escaped.push_str(&"\\".repeat(slashes * 2));
                break;
            }
        }
    }
    escaped.push('"');
    escaped
}

/// How a Rust program on Windows splits its command line into `std::env::args()`: the
/// standard library's `parse_lp_cmd_line` (library/std/src/sys/args/windows.rs), the rules of
/// the Microsoft C runtime. The program's name first, by rules of its own (no escapes).
fn split(line: &str) -> Vec<String> {
    let mut chars = line.chars().peekable();
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for c in chars.by_ref() {
        match c {
            '"' => in_quotes = !in_quotes,
            ' ' | '\t' if !in_quotes => break,
            _ => current.push(c),
        }
    }
    args.push(std::mem::take(&mut current));
    while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' if !in_quotes => {
                args.push(std::mem::take(&mut current));
                while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
            }
            '\\' => {
                let mut count = 1;
                while chars.next_if_eq(&'\\').is_some() {
                    count += 1;
                }
                if chars.peek() == Some(&'"') {
                    current.push_str(&"\\".repeat(count / 2));
                    if count % 2 == 1 {
                        chars.next();
                        current.push('"');
                    }
                } else {
                    current.push_str(&"\\".repeat(count));
                }
            }
            '"' if in_quotes => match chars.peek() {
                Some('"') => {
                    current.push('"');
                    chars.next();
                }
                Some(_) => in_quotes = false,
                // The end of the line inside quotes: the argument is kept, even when empty.
                None => break,
            },
            '"' => in_quotes = true,
            _ => current.push(c),
        }
    }
    if !current.is_empty() || in_quotes {
        args.push(current);
    }
    args
}

#[test]
fn the_command_line_model_gives_what_the_two_libraries_and_microsoft_pin() {
    // windows-service's own tests of `escape`.
    assert_eq!(escape("--aaa=bbb-ccc"), "--aaa=bbb-ccc");
    assert_eq!(escape(""), r#""""#);
    assert_eq!(
        escape("linker=gcc -L/foo -Wl,bar"),
        r#""linker=gcc -L/foo -Wl,bar""#
    );
    assert_eq!(
        escape(r#"--features="default""#),
        r#""--features=\"default\"""#
    );
    assert_eq!(
        escape(r"\some\directory with\spaces\"),
        r#""\some\directory with\spaces\\""#
    );
    // Microsoft's table in "Parsing C command-line arguments", after the program's name.
    assert_eq!(split(r#"prog "abc" d e"#), ["prog", "abc", "d", "e"]);
    assert_eq!(
        split(r#"prog a\\b d"e f"g h"#),
        ["prog", r"a\\b", "de fg", "h"]
    );
    assert_eq!(split(r#"prog a\\\"b c d"#), ["prog", r#"a\"b"#, "c", "d"]);
    assert_eq!(
        split(r#"prog a\\\\"b c" d e"#),
        ["prog", r"a\\b c", "d", "e"]
    );
    assert_eq!(split(r#"prog a"b"" c d"#), ["prog", r#"ab" c d"#]);
    // The program's name: the quotes taken away, a backslash is a backslash.
    assert_eq!(
        split(r#""C:\Program Files\x.exe" a"#),
        [r"C:\Program Files\x.exe", "a"]
    );
}

/// This mirror's arguments carry Cyrillic by their nature: the cashier's name and the tax
/// letters.
#[test]
fn cyrillic_and_spaces_come_back_from_the_service_command_line_exactly_as_install_was_given_them() {
    let exe = r"C:\Program Files\PRRO Rig\maria304-mirror.exe";
    let log_dir = PathBuf::from(r"C:\Каса 1\журнали");
    let run_args = strings(&[
        "--state",
        r"C:\Каса 1\mirror state.json",
        "--journal",
        r"C:\Каса 1\журнал каси.jsonl",
        "--device-map",
        "192.0.2.10:9100=4000000001",
        "--gateway-map",
        "4000000001=http://127.0.0.1:18081",
        "--cashier-map",
        "Касир Їжакевич Ґалина=1234567890",
        "--tax-map",
        "А=1",
        "--tax-map",
        "БА=4",
        "--from-now",
        "--follow",
        r"C:\ProgramData\PrroMaria304Tap\spool folder\",
        // No argument looks like these — but nothing on the way may change them either.
        r#"a "quoted" \"#,
        "",
        "--name",
        "--",
    ]);
    let arguments = service::launch_arguments("PrroMaria304Mirror", &log_dir, &run_args);
    let line = std::iter::once(escape(exe))
        .chain(
            arguments
                .iter()
                .map(|a| escape(a.to_str().expect("valid Unicode"))),
        )
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        line.starts_with(
            r#""C:\Program Files\PRRO Rig\maria304-mirror.exe" service run --name PrroMaria304Mirror --log-dir "C:\Каса 1\журнали" -- --state "C:\Каса 1\mirror state.json" "#
        ),
        "{line}"
    );
    // The service manager keeps the line in UTF-16: nothing is lost there either.
    let kept: Vec<u16> = line.encode_utf16().collect();
    let started_with = split(&String::from_utf16(&kept).expect("the same text"));
    assert_eq!(started_with[0], exe);
    // `main` hands the `service` command what follows the program and `service`.
    assert_eq!(started_with[1], "service");
    assert_eq!(
        service::parse(&started_with[2..]).unwrap(),
        Command::Run {
            name: "PrroMaria304Mirror".to_owned(),
            log_dir: Some(log_dir),
            run_args,
        }
    );
}

#[test]
fn the_default_log_folder_is_logs_beside_the_journal() {
    let journal = std::env::temp_dir()
        .join("rig")
        .join("mirror.journal.jsonl");
    assert_eq!(
        service::default_log_dir(&journal),
        std::env::temp_dir().join("rig").join("logs")
    );
}

// ── the log ──────────────────────────────────────────────────────────────

#[test]
fn the_log_has_a_file_a_day_each_line_after_its_time_and_keeps_only_the_newest_days() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("logs");
    std::fs::create_dir_all(&folder).unwrap();
    // Older days of ours, and files that only look alike.
    for name in [
        "maria304-mirror-service-2026-12-10.log",
        "maria304-mirror-service-2026-12-11.log",
        "maria304-mirror-service-2026-12-12.log",
        "maria304-mirror-service-2026-12-1.log",
        "maria304-mirror-service-2026-12-09.log.bak",
        "webcheck-mirror-service-2026-12-01.log",
        "notes.txt",
    ] {
        std::fs::write(folder.join(name), "old\n").unwrap();
    }
    let now = Arc::new(Mutex::new("2026-12-18T09:00:00Z".to_owned()));
    let clock = Arc::clone(&now);
    let log = DailyLog::with_clock(&folder, service::LOG_PREFIX, 3, move || {
        clock.lock().unwrap().clone()
    });

    log.line("first");
    log.line(r#"{"pass":{"match":1}}"#);
    *now.lock().unwrap() = "2026-12-19T00:00:01Z".to_owned();
    log.line("the next day");

    let read = |day: &str| std::fs::read_to_string(log.file_for(day)).unwrap();
    assert_eq!(
        read("2026-12-18"),
        "2026-12-18T09:00:00Z first\n2026-12-18T09:00:00Z {\"pass\":{\"match\":1}}\n"
    );
    assert_eq!(read("2026-12-19"), "2026-12-19T00:00:01Z the next day\n");
    // Three of ours stay, the newest; nothing else in the folder is touched.
    let mut names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "maria304-mirror-service-2026-12-09.log.bak",
            "maria304-mirror-service-2026-12-1.log",
            "maria304-mirror-service-2026-12-12.log",
            "maria304-mirror-service-2026-12-18.log",
            "maria304-mirror-service-2026-12-19.log",
            "notes.txt",
            "webcheck-mirror-service-2026-12-01.log",
        ]
    );
}

#[test]
fn a_log_that_cannot_be_written_loses_the_line_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    // The "folder" is a file.
    let blocker = dir.path().join("a file");
    std::fs::write(&blocker, "").unwrap();
    let log = DailyLog::new(
        blocker.join("logs"),
        service::LOG_PREFIX,
        service::LOG_KEEP_DAYS,
    );
    log.line("nowhere to go");
    assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "");
}

// ── the loop the service runs ────────────────────────────────────────────

/// The most a test of the loop may take. Every one ends by itself well before; one that does not
/// FAILS here — it must never hang the machine it runs on.
const LIMIT: Duration = Duration::from_secs(5);

/// `body` on a thread of its own, for [`LIMIT`] at most; past it the test fails, saying `what`
/// did not end (`stop` is asked for then, so that the thread left behind ends if it can).
fn within_limit<T: Send + 'static>(
    what: &str,
    stop: &StopSignal,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (result, ended) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _ = result.send(body());
    });
    match ended.recv_timeout(LIMIT) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            stop.request();
            panic!("{what}: did not end within {} s", LIMIT.as_secs())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            match thread.join() {
                Err(panicked) => std::panic::resume_unwind(panicked),
                Ok(()) => unreachable!("it ended without a result"),
            }
        }
    }
}

/// A spool of one connection still open: `CSIN1` (client frame 0), the login (1), then
/// `commands` (2, 3, …), each accepted by the device. As on a real device, everything after
/// `CSIN1` carries a CRC: without one the last frame of an open connection waits for the two
/// bytes that would say whether it has one, and its command is never finished.
fn spool(commands: &[&str]) -> String {
    let mut lines = vec![json!({
        "v": 1, "ts": "2026-12-16T10:00:00.000+02:00", "conn": 1, "ev": "open",
        "detail": {"peer": "127.0.0.1:50000", "device": DEVICE},
    })
    .to_string()];
    let mut n = 0;
    for command in ["CSIN1", "UPAS1234567890Касир 1"].iter().chain(commands) {
        for (dir, text) in [("c2d", *command), ("d2c", "DONE"), ("d2c", "READY")] {
            let hex: String = encode_frame(text, text != "CSIN1")
                .expect("a frame")
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            lines.push(
                json!({"v": 1, "ts": "2026-12-16T10:00:01.000+02:00", "conn": 1, "n": n,
                       "dir": dir, "hex": hex})
                .to_string(),
            );
            n += 1;
        }
    }
    format!("{}\n", lines.join("\n"))
}

/// Service cash in.
const CASH_IN: &str = "CAIOI0000010000";

/// The key of the `command`-th command of [`spool`], from 1.
fn key(command: u64) -> String {
    format!("m304mirror:{FILE}:1:{}", command + 1)
}

fn accepted() -> Result<Reply, String> {
    Ok(Reply {
        status: 200,
        body: json!({"ok": true, "document_state": "ACK", "fiscal_id": "F-1"}),
        retry_after: None,
    })
}

fn mode(status: u16, body: Value) -> Reply {
    Reply {
        status,
        body,
        retry_after: None,
    }
}

/// A gateway that answers from a function and remembers when it was sent what.
struct Fake<F: FnMut(&Value) -> Result<Reply, String>> {
    status: Reply,
    answer: F,
    sent: Vec<(Instant, String)>,
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Fake<F> {
    fn new(answer: F) -> Self {
        Self {
            status: mode(200, json!({"fiscal_mode": "test"})),
            answer,
            sent: Vec::new(),
        }
    }
}

/// What a [`Fake`] was sent, whatever its function.
trait Sent {
    fn keys(&self) -> Vec<String>;
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Sent for Fake<F> {
    fn keys(&self) -> Vec<String> {
        self.sent.iter().map(|(_, key)| key.clone()).collect()
    }
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Gateway for Fake<F> {
    fn post(&mut self, _register: &str, command: &Value) -> Result<Reply, String> {
        let key = command["idempotency_key"].as_str().unwrap().to_owned();
        self.sent.push((Instant::now(), key));
        (self.answer)(command)
    }
    fn status(&mut self, _register: &str) -> Result<Reply, String> {
        Ok(self.status.clone())
    }
}

fn did(matched: u64, ignored: u64) -> String {
    pass_line(&Counts {
        matched,
        ignored,
        ..Counts::default()
    })
    .to_string()
}

/// The service's pauses, short; one POST per command (no retries inside a pass).
fn quick(after_failure: Duration) -> Timing {
    Timing {
        retry: Retry {
            attempts: 1,
            pause: Duration::ZERO,
        },
        http_timeout: Duration::from_secs(5),
        stop_grace: Duration::from_millis(300),
        between_passes: Duration::from_millis(10),
        after_failure,
    }
}

struct Rig {
    dir: tempfile::TempDir,
    config: Config,
    from_now: bool,
}

impl Rig {
    fn new(commands: &[&str]) -> Self {
        let rig = Self {
            dir: tempfile::tempdir().unwrap(),
            config: Config {
                devices: BTreeMap::from([(DEVICE.to_owned(), REGISTER.to_owned())]),
                cashiers: BTreeMap::from([("Касир 1".to_owned(), "csh-1".to_owned())]),
                maps: Maps {
                    tax: BTreeMap::new(),
                    payment: BTreeMap::from([(0, PaymentTarget::Cash)]),
                },
            },
            from_now: false,
        };
        rig.write(commands);
        rig
    }
    fn folder(&self) -> PathBuf {
        self.dir.path().join("spool")
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("mirror.state.json")
    }
    fn journal(&self) -> PathBuf {
        self.dir.path().join("mirror.journal.jsonl")
    }
    fn write(&self, commands: &[&str]) {
        std::fs::create_dir_all(self.folder()).unwrap();
        std::fs::write(self.folder().join(FILE), spool(commands)).unwrap();
    }
    /// Follow until `stop` (or until it ends by itself), within [`LIMIT`] — `what` is waited for:
    /// the gateway back, the exit code and the log.
    fn follow<G: Gateway + Send + 'static>(
        &self,
        what: &str,
        mut gateway: G,
        timing: Timing,
        stop: &StopSignal,
    ) -> (G, u32, Vec<String>) {
        let config = self.config.clone();
        let (folder, state, journal) = (self.folder(), self.state(), self.journal());
        let from_now = self.from_now;
        let until = stop.clone();
        within_limit(what, stop, move || {
            let log = Mutex::new(Vec::new());
            let code = Follow {
                gateway: &mut gateway,
                config: &config,
                folder: &folder,
                state: &state,
                journal: &journal,
                from_now,
                heartbeat: None,
                timing: &timing,
            }
            .until_stopped(&until, &|line: &str| {
                log.lock().unwrap().push(line.to_owned())
            });
            (gateway, code, log.into_inner().unwrap())
        })
    }
    /// A start whose first answered command asks for the stop.
    fn follow_until_one_is_answered(&self) -> (impl Sent, u32, Vec<String>) {
        let stop = StopSignal::new();
        let asked = stop.clone();
        let gateway = Fake::new(move |_: &Value| {
            asked.request();
            accepted()
        });
        self.follow(
            "a start with a command to send",
            gateway,
            quick(service::RETRY_AFTER),
            &stop,
        )
    }
    fn journal_keys(&self) -> Vec<String> {
        std::fs::read_to_string(self.journal())
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let line: Value = serde_json::from_str(l).unwrap();
                line["idempotency_key"].as_str().unwrap().to_owned()
            })
            .collect()
    }
    /// Client frames dealt with, as the state file says.
    fn done(&self) -> Value {
        let text = std::fs::read_to_string(self.state()).expect("the state file");
        let state: Value = serde_json::from_str(&text).unwrap();
        state["done"][format!("{FILE}:1")].clone()
    }
}

/// `stop` asked for after `delay`, from another thread.
fn stop_after(stop: &StopSignal, delay: Duration) -> std::thread::JoinHandle<()> {
    let stop = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        stop.request();
    })
}

#[test]
fn a_stop_ends_the_loop_after_the_request_in_progress_with_that_operation_journalled_and_saved() {
    let rig = Rig::new(&["nrep", CASH_IN, CASH_IN]);
    let stop = StopSignal::new();
    let asked = stop.clone();
    // The stop arrives while the gateway is working on the first cash-in.
    let gateway = Fake::new(move |command: &Value| {
        if command["idempotency_key"] == key(2).as_str() {
            asked.request();
        }
        accepted()
    });

    let (gateway, code, log) = rig.follow(
        "a stop during a request that is answered",
        gateway,
        quick(service::RETRY_AFTER),
        &stop,
    );

    assert_eq!(code, 0);
    // The one in progress was finished; the next one was not sent.
    assert_eq!(gateway.keys(), [key(1), key(2)]);
    assert_eq!(rig.journal_keys(), [key(1), key(2)]);
    assert_eq!(rig.done(), 4, "CSIN1, UPAS and the two commands");
    // What the pass did, as `run --follow` prints it.
    assert_eq!(log, [did(2, 0)]);

    // The next start begins with the operation the stop left.
    let (gateway, code, log) = rig.follow_until_one_is_answered();
    assert_eq!((code, gateway.keys()), (0, vec![key(3)]));
    assert_eq!(rig.done(), 5);
    assert_eq!(log, [did(1, 0)]);
}

#[test]
fn a_stop_while_the_gateway_is_waited_for_ends_the_wait_at_once() {
    let rig = Rig::new(&["nrep"]);
    let stop = StopSignal::new();
    // Installing a new version of itself: "come back in 8 s" — past the test's limit, so a wait
    // that does not look at the stop fails there.
    let gateway = Fake::new(|_: &Value| {
        Ok(Reply {
            status: 503,
            body: json!({"ok": false, "error_code": "GATEWAY_UPDATING"}),
            retry_after: Some("8".to_owned()),
        })
    });
    let stopper = stop_after(&stop, Duration::from_millis(300));

    let (gateway, code, _) = rig.follow(
        "a stop during the gateway's \"come back in 8 s\"",
        gateway,
        quick(service::RETRY_AFTER),
        &stop,
    );

    stopper.join().unwrap();
    assert_eq!(code, 0);
    assert_eq!(gateway.keys(), [key(1)], "not asked again after the stop");
    // Not done, not journalled: the next start sends it under the same key.
    assert!(rig.journal_keys().is_empty());
    assert_eq!(rig.done(), Value::Null);
    let (gateway, ..) = rig.follow_until_one_is_answered();
    assert_eq!(gateway.keys(), [key(1)]);
    assert_eq!(rig.journal_keys(), [key(1)]);
}

/// A gateway that takes the request and answers only after 2 s.
#[derive(Clone)]
struct Silent {
    sent: Arc<Mutex<Vec<String>>>,
}

impl Gateway for Silent {
    fn post(&mut self, _register: &str, command: &Value) -> Result<Reply, String> {
        let key = command["idempotency_key"].as_str().unwrap().to_owned();
        self.sent.lock().unwrap().push(key);
        std::thread::sleep(Duration::from_secs(2));
        accepted()
    }
    fn status(&mut self, _register: &str) -> Result<Reply, String> {
        Ok(mode(200, json!({"fiscal_mode": "test"})))
    }
}

#[test]
fn a_stop_during_a_request_never_answered_leaves_it_after_the_grace_and_the_operation_undone() {
    let rig = Rig::new(&["nrep", CASH_IN]);
    let stop = StopSignal::new();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let silent = Silent {
        sent: Arc::clone(&sent),
    };
    let timing = quick(service::RETRY_AFTER);
    let gateway = Unhurried::new(silent, stop.clone(), timing.stop_grace);
    let started = Instant::now();
    let stopper = stop_after(&stop, Duration::from_millis(300));

    let (_, code, log) = rig.follow(
        "a stop during a request that is not answered",
        gateway,
        timing,
        &stop,
    );

    stopper.join().unwrap();
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(600), "the grace: {took:?}");
    assert!(
        took < Duration::from_secs(2),
        "the answer was waited for: {took:?}"
    );
    assert_eq!(code, 0);
    assert_eq!(*sent.lock().unwrap(), [key(1)]);
    assert!(rig.journal_keys().is_empty());
    assert_eq!(rig.done(), Value::Null);
    assert!(log.is_empty(), "a stop is not a failure: {log:?}");
    // The service manager is told a stop may take longer than the grace.
    assert!(service::STOP_GRACE + Duration::from_secs(5) <= service::STOP_WAIT_HINT);
}

#[test]
fn a_gateway_that_cannot_be_reached_is_tried_again_after_the_pause_and_the_service_goes_on() {
    let rig = Rig::new(&["nrep", CASH_IN]);
    let stop = StopSignal::new();
    let asked = stop.clone();
    let mut refusals = 1;
    let gateway = Fake::new(move |command: &Value| {
        if refusals > 0 {
            refusals -= 1;
            return Err("connection refused".to_owned());
        }
        if command["idempotency_key"] == key(2).as_str() {
            asked.request();
        }
        accepted()
    });
    let pause = Duration::from_secs(1);

    let (gateway, code, log) = rig.follow(
        "the pause after a gateway not reached",
        gateway,
        quick(pause),
        &stop,
    );

    assert_eq!(code, 0);
    // The shift open was asked again under the same key, then the cash-in once.
    assert_eq!(gateway.keys(), [key(1), key(1), key(2)]);
    // ...after the pause.
    let waited = gateway.sent[1].0 - gateway.sent[0].0;
    assert!(waited >= pause, "{waited:?}");
    // The failure went to the log with what happens next; then the pass that sent both.
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].starts_with(&format!(
            "the gateway did not answer for {}: connection refused",
            key(1)
        )),
        "{}",
        log[0]
    );
    assert!(log[0].ends_with("; trying again in 1 s"), "{}", log[0]);
    assert_eq!(rig.journal_keys(), [key(1), key(2)]);
}

#[test]
fn a_stop_while_the_service_waits_after_a_failure_ends_the_wait_at_once() {
    let rig = Rig::new(&["nrep"]);
    let stop = StopSignal::new();
    let gateway = Fake::new(|_: &Value| Err("connection refused".to_owned()));
    let stopper = stop_after(&stop, Duration::from_millis(300));

    // The service's own pause, 20 s: past the test's limit.
    let (gateway, code, log) = rig.follow(
        "a stop during the 20 s pause after a failure",
        gateway,
        quick(service::RETRY_AFTER),
        &stop,
    );

    stopper.join().unwrap();
    assert_eq!((code, gateway.keys()), (0, vec![key(1)]));
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].ends_with("; trying again in 20 s"), "{}", log[0]);
    assert!(rig.journal_keys().is_empty());
}

#[test]
fn a_spool_folder_that_is_not_there_yet_is_waited_for_and_is_not_the_end_of_the_service() {
    let rig = Rig::new(&[]);
    std::fs::remove_dir_all(rig.folder()).unwrap();
    let stop = StopSignal::new();
    let asked = stop.clone();
    let gateway = Fake::new(move |_: &Value| {
        asked.request();
        accepted()
    });
    let folder = rig.folder();
    // The tap makes the folder a moment after the service started.
    let tap = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(FILE), spool(&["nrep"])).unwrap();
    });

    let (gateway, code, log) = rig.follow(
        "the wait for a spool folder that appears after 0.3 s",
        gateway,
        quick(Duration::from_secs(1)),
        &stop,
    );

    tap.join().unwrap();
    assert_eq!((code, gateway.keys()), (0, vec![key(1)]));
    assert!(log[0].ends_with("; trying again in 1 s"), "{}", log[0]);
}

#[test]
fn from_now_leaves_out_what_is_recorded_once_and_a_restart_goes_on_from_the_state_file() {
    let mut rig = Rig::new(&["nrep", CASH_IN]);
    rig.from_now = true;
    let stop = StopSignal::new();
    let stopper = stop_after(&stop, Duration::from_millis(200));
    let gateway = Fake::new(|_: &Value| accepted());
    let (gateway, code, log) = rig.follow(
        "a stop with nothing to send",
        gateway,
        quick(service::RETRY_AFTER),
        &stop,
    );
    stopper.join().unwrap();
    assert_eq!((code, gateway.keys()), (0, vec![]));
    assert_eq!(log, [from_now_line(2).to_string()]);

    // Recorded while the service was stopped: the next start, with the same arguments, sends it.
    rig.write(&["nrep", CASH_IN, CASH_IN]);
    let (gateway, _, log) = rig.follow_until_one_is_answered();
    assert_eq!(gateway.keys(), [key(3)]);
    assert_eq!(log, [did(1, 0)]);
}

// ── what cannot mend by itself, and what can ─────────────────────────────

#[test]
fn a_register_its_gateway_says_is_not_a_test_one_stops_the_service_with_an_error() {
    let answers = [
        (
            mode(200, json!({"fiscal_mode": "production"})),
            "says fiscal_mode \"production\"",
        ),
        (
            mode(403, json!({"ok": false, "error_code": "FN_FORBIDDEN"})),
            "HTTP 403 FN_FORBIDDEN: the address of --gateway-map is another register's",
        ),
    ];
    for (status, says) in answers {
        let rig = Rig::new(&["nrep"]);
        let mut gateway = Fake::new(|_: &Value| accepted());
        gateway.status = status;
        // Nobody asks for a stop: the service ends by itself, or the test fails at its limit.
        let (gateway, code, log) = rig.follow(
            "a service whose register is not a test one",
            gateway,
            quick(service::RETRY_AFTER),
            &StopSignal::new(),
        );
        assert_eq!(code, service::EXIT_REFUSED);
        assert!(gateway.keys().is_empty(), "nothing is sent to it");
        assert_eq!(log.len(), 1, "one line: {log:?}");
        assert!(log[0].contains(says), "{}", log[0]);
        assert!(
            log[0].ends_with("; waiting would not mend it, the service stops"),
            "{}",
            log[0]
        );
    }
}

#[test]
fn a_gateway_that_does_not_say_the_mode_yet_is_asked_again() {
    let rig = Rig::new(&["nrep"]);
    let stop = StopSignal::new();
    let mut gateway = Fake::new(|_: &Value| accepted());
    // The register is not set up on the gateway yet.
    gateway.status = mode(
        404,
        json!({"ok": false, "error_code": "FN_NOT_PROVISIONED"}),
    );
    let stopper = stop_after(&stop, Duration::from_millis(300));
    let (gateway, code, log) = rig.follow(
        "a stop while the register's mode is waited for",
        gateway,
        quick(service::RETRY_AFTER),
        &stop,
    );
    stopper.join().unwrap();
    assert_eq!(code, 0);
    assert!(gateway.keys().is_empty());
    assert!(log[0].ends_with("; trying again in 20 s"), "{log:?}");
}

#[test]
fn a_damaged_state_file_stops_the_service_with_an_error_and_is_left_as_it_is() {
    for damaged in [&b"{\"done\":"[..], b"\xFF\xFE\x00"] {
        let rig = Rig::new(&["nrep"]);
        std::fs::write(rig.state(), damaged).unwrap();
        let gateway = Fake::new(|_: &Value| accepted());
        // Nobody asks for a stop here either.
        let (gateway, code, log) = rig.follow(
            "a service whose state file is damaged",
            gateway,
            quick(service::RETRY_AFTER),
            &StopSignal::new(),
        );
        assert_eq!(code, service::EXIT_REFUSED);
        assert!(gateway.keys().is_empty());
        assert_eq!(log.len(), 1, "one line: {log:?}");
        assert!(log[0].contains("the state file is damaged"), "{}", log[0]);
        assert_eq!(std::fs::read(rig.state()).unwrap(), damaged);
    }
}

/// `service::serve` of a service that is to end by itself, within [`LIMIT`]: its exit code, its
/// log.
fn serve(
    name: &'static str,
    settings: Result<Settings, String>,
    timing: Timing,
) -> (u32, Vec<String>) {
    let stop = StopSignal::new();
    let until = stop.clone();
    within_limit("a service refused at its start", &stop, move || {
        let log = Mutex::new(Vec::new());
        let code = service::serve(name, settings, &timing, &until, &|line: &str| {
            log.lock().unwrap().push(line.to_owned())
        });
        (code, log.into_inner().unwrap())
    })
}

#[test]
fn a_service_whose_run_arguments_are_refused_says_why_in_its_log_and_stops_with_an_error() {
    let (code, log) = serve(
        "PrroMaria304Mirror",
        Err("run needs --state FILE\n\nusage: maria304-mirror ...".to_owned()),
        Timing::default(),
    );
    assert_eq!(code, service::EXIT_REFUSED);
    assert_eq!(
        log,
        ["service PrroMaria304Mirror: its run arguments are refused, it stops: run needs --state FILE"]
    );
}

#[test]
fn a_service_whose_heartbeat_folder_cannot_be_made_stops_with_an_error_before_anything_is_sent() {
    let rig = Rig::new(&["nrep"]);
    let blocker = rig.dir.path().join("blocker");
    std::fs::write(&blocker, "a file").unwrap();
    let settings = Settings {
        gateways: BTreeMap::from([(REGISTER.to_owned(), "http://127.0.0.1:1".to_owned())]),
        config: rig.config.clone(),
        folder: rig.folder(),
        state: rig.state(),
        journal: rig.journal(),
        heartbeat_dir: Some(blocker.join("companions")),
        from_now: false,
    };
    let (code, log) = serve("M", Ok(settings), quick(service::RETRY_AFTER));
    assert_eq!(code, service::EXIT_REFUSED);
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[0].starts_with("service M started"), "{}", log[0]);
    assert!(log[1].starts_with("--heartbeat-dir "), "{}", log[1]);
    assert_eq!(log[2], "service M stopped (exit code 2)");
    assert!(!rig.state().exists());
    assert!(!rig.journal().exists());
}

// ── the program ──────────────────────────────────────────────────────────

fn program(args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_maria304-mirror"))
        .args(args)
        .output()
        .expect("the binary runs")
}

#[test]
fn service_install_refuses_what_run_refuses_with_runs_own_words_before_anything_is_registered() {
    let device = "192.0.2.10:9100=4000000001";
    let gateway = "4000000001=http://127.0.0.1:1";
    let cases: [&[&str]; 7] = [
        &["--journal", "j", "--device-map", device, "spool"],
        &["--state", "s", "--device-map", device, "spool"],
        &["--state", "s", "--journal", "j", "spool"],
        &[
            "--state",
            "s",
            "--journal",
            "j",
            "--device-map",
            device,
            "spool",
        ],
        &[
            "--state",
            "s",
            "--journal",
            "j",
            "--device-map",
            device,
            "--gateway-map",
            gateway,
        ],
        &["--device-map", "192.0.2.10:9100=", "spool"],
        &["--frobnicate", "spool"],
    ];
    let install: &[&str] = &["service", "install", "--name", "M", "--"];
    for run_args in cases {
        let as_run = program(&[&["run"][..], run_args].concat());
        let as_service = program(&[install, run_args].concat());
        assert_eq!(as_run.status.code(), Some(2), "{run_args:?}");
        assert_eq!(as_service.status.code(), Some(2), "{run_args:?}");
        assert!(as_service.stdout.is_empty(), "{run_args:?}");
        // Exactly what `run` says — not the service manager's (or the platform's) answer.
        assert_eq!(
            String::from_utf8_lossy(&as_service.stderr),
            String::from_utf8_lossy(&as_run.stderr),
            "{run_args:?}"
        );
    }
    // `run` takes spool files; the service follows one folder.
    let two_paths = program(
        &[
            install,
            &[
                "--state",
                "s",
                "--journal",
                "j",
                "--device-map",
                device,
                "--gateway-map",
                gateway,
                "spool",
                "spool",
            ],
        ]
        .concat(),
    );
    assert_eq!(two_paths.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&two_paths.stderr),
        "the service follows one spool folder, not files\n"
    );
}

#[test]
fn a_service_command_that_is_not_complete_is_refused_with_the_usage_text() {
    for args in [
        &["service"][..],
        &["service", "start", "--name", "M"],
        &["service", "install", "--", "--follow"],
        &["service", "install", "--name", "M", "--follow"],
        &["service", "uninstall", "--name", "two words"],
    ] {
        let output = program(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("usage:"), "{args:?}: {stderr}");
    }
}

#[cfg(not(windows))]
#[test]
fn the_service_commands_say_in_one_line_that_they_are_for_windows() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    let run_args = [
        "--device-map".to_owned(),
        "192.0.2.10:9100=4000000001".to_owned(),
        "--gateway-map".to_owned(),
        "4000000001=http://127.0.0.1:1".to_owned(),
        "--cashier-map".to_owned(),
        "Касир 1=1234567890".to_owned(),
        "--state".to_owned(),
        path("mirror state.json"),
        "--journal".to_owned(),
        path("mirror.journal.jsonl"),
        "--heartbeat-dir".to_owned(),
        path("companions"),
        path("spool"),
    ];
    let with = |service: &[&str]| -> Vec<String> {
        service
            .iter()
            .map(|a| (*a).to_owned())
            .chain(run_args.iter().cloned())
            .collect()
    };
    for args in [
        with(&["service", "install", "--name", "PrroMaria304Mirror", "--"]),
        with(&["service", "run", "--name", "PrroMaria304Mirror", "--"]),
        strings(&["service", "uninstall", "--name", "PrroMaria304Mirror"]),
    ] {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = program(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Windows services exist only on Windows; use `maria304-mirror run --follow` here\n",
            "{args:?}"
        );
    }
    // Nothing was made: no state, no journal, no heartbeat, no log.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
