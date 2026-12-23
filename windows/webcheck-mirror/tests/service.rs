//! The mirror as a Windows service — every part that does not need Windows: the `service`
//! command line and its round trip through the command line the service manager keeps, the
//! service's log, and the loop the service runs (a stop seen between two calls; a pass that
//! fails tried again after a pause instead of ending the service).
//!
//! All data is invented.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prro_webcheck_mirror::run::{pass_line, Counts, Gateway, Reply, Retry, Settings};
use prro_webcheck_mirror::service::{self, Command, DailyLog, Follow, Runs, StopSignal, Timing};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

// ── the `service` command line ───────────────────────────────────────────────────────────────

#[test]
fn the_service_options_come_before_the_separator_and_everything_after_it_is_runs() {
    let command = service::parse(&strings(&[
        "install",
        "--name",
        "PrroWebCheckMirror",
        "--log-dir",
        r"C:\PRRO Rig\logs",
        "--",
        "--gateway",
        "http://127.0.0.1:18080",
        "--name",
        "not the service's",
        "--",
        "x",
    ]))
    .unwrap();
    assert_eq!(
        command,
        Command::Install {
            runs: Runs::Follow,
            name: "PrroWebCheckMirror".to_owned(),
            log_dir: Some(PathBuf::from(r"C:\PRRO Rig\logs")),
            run_args: strings(&[
                "--gateway",
                "http://127.0.0.1:18080",
                "--name",
                "not the service's",
                "--",
                "x",
            ]),
        }
    );
    assert_eq!(
        service::parse(&strings(&["run", "--name", "M", "--", "--follow"])).unwrap(),
        Command::Run {
            runs: Runs::Follow,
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
    // `--answer` before the separator: the other command. After it, it is that command's.
    for (own, runs) in [(&["--answer"][..], Runs::Answer), (&[], Runs::Follow)] {
        let mut args = vec!["install", "--name", "A"];
        args.extend(own);
        args.extend(["--", "--answer"]);
        assert_eq!(
            service::parse(&strings(&args)).unwrap(),
            Command::Install {
                runs,
                name: "A".to_owned(),
                log_dir: None,
                run_args: strings(&["--answer"]),
            }
        );
    }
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
    let cases: [(&[&str], &str); 16] = [
        (
            &["install", "--answer", "--name", "M"],
            "service install: put `--` between --name NAME and the arguments of `answer`",
        ),
        (
            &["uninstall", "--answer", "--name", "M"],
            "service uninstall: unexpected argument --answer",
        ),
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
            &[
                "install",
                "--name",
                "M",
                "--gateway",
                "http://127.0.0.1:1",
                "--",
            ],
            "service install: unexpected argument --gateway",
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
        escape(r#"hello \\\"quote\\\""#),
        r#""hello \\\\\\\"quote\\\\\\\"""#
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

#[test]
fn paths_with_spaces_come_back_from_the_service_command_line_exactly_as_install_was_given_them() {
    let exe = r"C:\Program Files\PRRO Rig\prro-webcheck-mirror.exe";
    let log_dir = PathBuf::from(r"C:\PRRO Rig\logs");
    let run_args = strings(&[
        "--gateway",
        "http://127.0.0.1:18080",
        "--state",
        r"C:\PRRO Rig\mirror state.json",
        "--journal",
        r"C:\PRRO Rig\журнал каси.jsonl",
        "--fn-map",
        "4000000011=4000000012",
        "--heartbeat-dir",
        r"C:\ProgramData\PrroWebCheckTee\companions",
        "--follow",
        r"C:\ProgramData\PrroWebCheckTee\spool folder\",
        // No path looks like these — but nothing on the way may change them either.
        r#"a "quoted" \"#,
        "",
        "--name",
        "--",
    ]);
    let line = |runs| {
        let arguments = service::launch_arguments(runs, "PrroWebCheckMirror", &log_dir, &run_args);
        std::iter::once(escape(exe))
            .chain(arguments.iter().map(|a| escape(a.to_str().unwrap())))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let answering = split(&line(Runs::Answer));
    let line = line(Runs::Follow);
    // The spaces really are in the line, inside quotes.
    assert!(
        line.starts_with(
            r#""C:\Program Files\PRRO Rig\prro-webcheck-mirror.exe" service run --name PrroWebCheckMirror --log-dir "C:\PRRO Rig\logs" -- --gateway "#
        ),
        "{line}"
    );
    assert!(
        line.contains(r#" --state "C:\PRRO Rig\mirror state.json" "#),
        "{line}"
    );

    let started_with = split(&line);
    assert_eq!(started_with[0], exe);
    // `main` hands the `service` command what follows the program and `service`.
    assert_eq!(started_with[1], "service");
    assert_eq!(
        service::parse(&started_with[2..]).unwrap(),
        Command::Run {
            runs: Runs::Follow,
            name: "PrroWebCheckMirror".to_owned(),
            log_dir: Some(log_dir.clone()),
            run_args: run_args.clone(),
        }
    );
    assert_eq!(
        service::parse(&answering[2..]).unwrap(),
        Command::Run {
            runs: Runs::Answer,
            name: "PrroWebCheckMirror".to_owned(),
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

// ── the log ──────────────────────────────────────────────────────────────────────────────────

#[test]
fn the_log_has_a_file_a_day_each_line_after_its_time_and_keeps_only_the_newest_days() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("logs");
    std::fs::create_dir_all(&folder).unwrap();
    // Older days of ours, and files that only look alike.
    for name in [
        "webcheck-mirror-service-2026-12-10.log",
        "webcheck-mirror-service-2026-12-11.log",
        "webcheck-mirror-service-2026-12-12.log",
        "webcheck-mirror-service-2026-12-1.log",
        "webcheck-mirror-service-2026-12-09.log.bak",
        "prro-service-2026-12-01.log",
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
            "notes.txt",
            "prro-service-2026-12-01.log",
            "webcheck-mirror-service-2026-12-09.log.bak",
            "webcheck-mirror-service-2026-12-1.log",
            "webcheck-mirror-service-2026-12-12.log",
            "webcheck-mirror-service-2026-12-18.log",
            "webcheck-mirror-service-2026-12-19.log",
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

// ── the loop the service runs ────────────────────────────────────────────────────────────────

fn line(n: u64, verb: &str, xml: &str) -> String {
    json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
        "verb": verb, "args": [xml], "ret": "true", "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn open_shift(n: u64) -> String {
    line(
        n,
        "OpenShift",
        &format!("<InputParameters><Parameters FN='{PROD_FN}' OperatorID='{CASHIER}'/></InputParameters>"),
    )
}

fn sale(n: u64) -> String {
    line(
        n,
        "FiscalReceipt",
        &format!("<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"SecretBread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>"),
    )
}

fn key(n: u64) -> String {
    format!("wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:{n}")
}

/// A gateway that answers from a function and remembers when it was sent what.
struct Fake<F: FnMut(&Value) -> Result<Reply, String>> {
    answer: F,
    sent: Vec<(Instant, Value)>,
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Fake<F> {
    fn new(answer: F) -> Self {
        Self {
            answer,
            sent: Vec::new(),
        }
    }
    fn keys(&self) -> Vec<String> {
        self.sent
            .iter()
            .map(|(_, c)| c["idempotency_key"].as_str().unwrap().to_owned())
            .collect()
    }
}

impl<F: FnMut(&Value) -> Result<Reply, String>> Gateway for Fake<F> {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        self.sent.push((Instant::now(), command.clone()));
        (self.answer)(command)
    }
}

fn accepted() -> Result<Reply, String> {
    Ok(Reply {
        status: 200,
        body: json!({"ok": true, "document_state": "ACK", "fiscal_id": "F-1"}),
        retry_after: None,
    })
}

fn matched(n: u64) -> String {
    pass_line(&Counts {
        matched: n,
        ..Counts::default()
    })
    .to_string()
}

/// The service's pauses, short; one POST per call (no retries inside a pass).
fn quick(after_failure: Duration) -> Timing {
    Timing {
        retry: Retry {
            attempts: 1,
            pause: Duration::ZERO,
        },
        http_timeout: Duration::from_secs(5),
        between_passes: Duration::from_millis(10),
        after_failure,
    }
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
    fn folder(&self) -> PathBuf {
        self.dir.path().join("spool")
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("mirror.state.json")
    }
    fn journal(&self) -> PathBuf {
        self.dir.path().join("mirror.journal.jsonl")
    }
    fn write(&self, lines: &[String]) {
        std::fs::create_dir_all(self.folder()).unwrap();
        std::fs::write(
            self.folder().join("calls-20261207.jsonl"),
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
    }
    /// Follow until `stop`; what went to the log.
    fn follow<G: Gateway>(
        &self,
        gateway: &mut G,
        timing: &Timing,
        stop: &StopSignal,
    ) -> Vec<String> {
        let log = Mutex::new(Vec::new());
        Follow {
            gateway,
            config: &self.config,
            folder: &self.folder(),
            state: &self.state(),
            journal: &self.journal(),
            heartbeat: None,
            timing,
        }
        .until_stopped(stop, &|line: &str| {
            log.lock().unwrap().push(line.to_owned())
        });
        log.into_inner().unwrap()
    }
    fn journal_keys(&self) -> Vec<Value> {
        std::fs::read_to_string(self.journal())
            .unwrap_or_default()
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["steps"][0]["idempotency_key"].clone()
            })
            .collect()
    }
    fn lines_done(&self) -> Value {
        let state: Value =
            serde_json::from_str(&std::fs::read_to_string(self.state()).unwrap()).unwrap();
        state["done"]["calls-20261207.jsonl"].clone()
    }
}

#[test]
fn a_stop_ends_the_loop_after_the_call_in_progress_with_that_call_journalled_and_saved() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2), sale(3)]);
    let stop = StopSignal::new();
    let asked = stop.clone();
    // The stop arrives while the gateway is working on the first sale.
    let mut gateway = Fake::new(move |command: &Value| {
        if command["idempotency_key"] == key(2).as_str() {
            asked.request();
        }
        accepted()
    });
    let started = Instant::now();

    let log = rig.follow(&mut gateway, &quick(service::RETRY_AFTER), &stop);

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // The sale in progress was finished; the next one was not sent.
    assert_eq!(gateway.keys(), [key(1), key(2)]);
    assert_eq!(rig.journal_keys(), [json!(key(1)), json!(key(2))]);
    assert_eq!(rig.lines_done(), 2);
    // What the pass did, as `run --follow` prints it.
    assert_eq!(log, [matched(2)]);

    // The next start begins with the call the stop left.
    let stop = StopSignal::new();
    let asked = stop.clone();
    let mut gateway = Fake::new(move |_: &Value| {
        asked.request();
        accepted()
    });
    let log = rig.follow(&mut gateway, &quick(service::RETRY_AFTER), &stop);
    assert_eq!(gateway.keys(), [key(3)]);
    assert_eq!(rig.lines_done(), 3);
    assert_eq!(log, [matched(1)]);
}

#[test]
fn a_gateway_that_cannot_be_reached_is_tried_again_after_the_pause_and_the_service_goes_on() {
    let rig = Rig::new();
    rig.write(&[open_shift(1), sale(2)]);
    let stop = StopSignal::new();
    let asked = stop.clone();
    let mut refusals = 2;
    let mut gateway = Fake::new(move |command: &Value| {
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

    let log = rig.follow(&mut gateway, &quick(pause), &stop);

    // The shift open was asked again and again under the same key, then the sale once.
    assert_eq!(gateway.keys(), [key(1), key(1), key(1), key(2)]);
    // ...after the pause each time.
    let at: Vec<Instant> = gateway.sent.iter().map(|(at, _)| *at).collect();
    assert!(at[1] - at[0] >= pause, "{:?}", at[1] - at[0]);
    assert!(at[2] - at[1] >= pause, "{:?}", at[2] - at[1]);
    // Each failure went to the log with what happens next; then the pass that sent both.
    assert_eq!(log.len(), 3, "{log:?}");
    for failure in &log[..2] {
        assert!(
            failure.starts_with(
                "the gateway did not answer for call 2026-12-07T10:30:15.1230000+02:00:4242:1: connection refused"
            ),
            "{failure}"
        );
        assert!(failure.ends_with("; trying again in 1 s"), "{failure}");
    }
    assert_eq!(log[2], matched(2));
    assert_eq!(rig.journal_keys(), [json!(key(1)), json!(key(2))]);
}

#[test]
fn a_stop_while_the_service_waits_after_a_failure_ends_the_wait_at_once() {
    let rig = Rig::new();
    rig.write(&[open_shift(1)]);
    let stop = StopSignal::new();
    let mut gateway = Fake::new(|_: &Value| Err("connection refused".to_owned()));
    let asker = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        asker.request();
    });
    let started = Instant::now();

    // The service's own pause: 20 s.
    let log = rig.follow(&mut gateway, &quick(service::RETRY_AFTER), &stop);

    stopper.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(gateway.keys(), [key(1)]);
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].ends_with("; trying again in 20 s"), "{}", log[0]);
    // Nothing done: the shift open is still to be sent.
    assert!(!rig.state().exists());
}

#[test]
fn a_spool_folder_that_is_not_there_yet_is_waited_for_and_is_not_the_end_of_the_service() {
    let rig = Rig::new();
    let stop = StopSignal::new();
    let asked = stop.clone();
    let mut gateway = Fake::new(move |_: &Value| {
        asked.request();
        accepted()
    });
    let folder = rig.folder();
    let text = format!("{}\n", open_shift(1));
    // The tee makes the folder a moment after the service started.
    let tee = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("calls-20261207.jsonl"), text).unwrap();
    });

    let log = rig.follow(&mut gateway, &quick(Duration::from_secs(1)), &stop);

    tee.join().unwrap();
    assert_eq!(gateway.keys(), [key(1)]);
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].starts_with(&rig.folder().display().to_string()),
        "{}",
        log[0]
    );
    assert!(log[0].ends_with("; trying again in 1 s"), "{}", log[0]);
    assert_eq!(log[1], matched(1));
}

// ── what the service does with its settings ──────────────────────────────────────────────────

#[test]
fn a_service_whose_run_arguments_are_refused_says_why_in_its_log_and_stops_with_an_error() {
    let log = Mutex::new(Vec::new());
    let code = service::serve(
        "PrroWebCheckMirror",
        Err("run needs --state FILE\n\nusage: prro-webcheck-mirror ...".to_owned()),
        &Timing::default(),
        &StopSignal::new(),
        &|line: &str| log.lock().unwrap().push(line.to_owned()),
    );
    assert_eq!(code, service::EXIT_REFUSED);
    assert_eq!(
        log.into_inner().unwrap(),
        ["service PrroWebCheckMirror: its run arguments are refused, it stops: run needs --state FILE"]
    );
}

#[test]
fn a_service_whose_heartbeat_folder_cannot_be_made_stops_with_an_error_before_anything_is_sent() {
    let rig = Rig::new();
    rig.write(&[open_shift(1)]);
    let blocker = rig.dir.path().join("blocker");
    std::fs::write(&blocker, "a file").unwrap();
    let settings = Settings {
        gateway: "http://127.0.0.1:1".to_owned(),
        gateway_by_register: Default::default(),
        config: rig.config.clone(),
        folder: rig.folder(),
        state: rig.state(),
        journal: rig.journal(),
        heartbeat_dir: Some(blocker.join("companions")),
    };
    let log = Mutex::new(Vec::new());
    let code = service::serve(
        "M",
        Ok(settings),
        &quick(service::RETRY_AFTER),
        &StopSignal::new(),
        &|line: &str| log.lock().unwrap().push(line.to_owned()),
    );
    assert_eq!(code, service::EXIT_REFUSED);
    let log = log.into_inner().unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[0].starts_with("service M started"), "{}", log[0]);
    assert!(log[1].starts_with("--heartbeat-dir "), "{}", log[1]);
    assert_eq!(log[2], "service M stopped (exit code 2)");
    assert!(!rig.state().exists());
    assert!(!rig.journal().exists());
}
