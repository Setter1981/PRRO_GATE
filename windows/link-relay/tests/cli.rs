//! The program from outside: refusals of bad settings, `ctl` against a running `run`, and
//! (Unix) `run` stopped by SIGTERM the graceful way, with its log checked.

mod common;

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Instant;

use common::*;

fn relay_command(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_link-relay"))
        .args(args)
        .output()
        .expect("run link-relay")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// `link-relay run` in a child process, on free loopback ports, in front of `upstream`.
struct Running {
    child: Child,
    /// The first stdout line (the start line).
    start: String,
    /// The following stdout lines, as they come.
    lines: mpsc::Receiver<String>,
    listen: SocketAddr,
    control: SocketAddr,
}

/// A test that fails half-way must not leave its relay running: the child would hold the
/// test's inherited stderr open and the harness reading it would wait forever.
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    fn start(upstream: SocketAddr, extra: &[&str]) -> Self {
        let upstream_text = upstream.to_string();
        let mut child = Command::new(env!("CARGO_BIN_EXE_link-relay"))
            .args([
                "run",
                "--upstream",
                &upstream_text,
                "--allow-loopback-upstream",
            ])
            .args(["--listen", "127.0.0.1:0", "--control", "127.0.0.1:0"])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start link-relay run");
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let start = lines.recv_timeout(DEADLINE).expect("the start line");
        let field = |name: &str| -> SocketAddr {
            start
                .split_whitespace()
                .find_map(|word| word.strip_prefix(name))
                .unwrap_or_else(|| panic!("no {name} in {start}"))
                .parse()
                .unwrap()
        };
        let listen = field("listen=");
        let control = field("control=");
        assert!(start.contains(&format!("-> {upstream_text} ")), "{start}");
        Self {
            child,
            start,
            lines,
            listen,
            control,
        }
    }

    fn ctl(&self, words: &[&str]) -> Output {
        let control = self.control.to_string();
        let mut args = vec!["ctl", "--control", control.as_str()];
        args.extend_from_slice(words);
        relay_command(&args)
    }

    /// The next log line containing `needle`.
    fn line_with(&self, needle: &str) -> String {
        let until = Instant::now() + DEADLINE;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no log line with {needle:?}"));
            if line.contains(needle) {
                return line;
            }
        }
    }

    /// Log lines read until each of `needles` has been seen, in whatever order the lines come;
    /// for each needle, the first line containing it.
    fn lines_with(&self, needles: &[&str]) -> Vec<String> {
        let until = Instant::now() + DEADLINE;
        let mut found: Vec<Option<String>> = vec![None; needles.len()];
        while found.iter().any(Option::is_none) {
            let left = until.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|_| {
                let missing: Vec<&str> = needles
                    .iter()
                    .zip(&found)
                    .filter(|(_, f)| f.is_none())
                    .map(|(n, _)| *n)
                    .collect();
                panic!("no log line with {missing:?}")
            });
            for (needle, slot) in needles.iter().zip(found.iter_mut()) {
                if slot.is_none() && line.contains(needle) {
                    *slot = Some(line.clone());
                }
            }
        }
        found.into_iter().flatten().collect()
    }
}

#[test]
fn bad_settings_are_refused_before_anything_starts() {
    let local = ["--listen", "127.0.0.1:0", "--control", "127.0.0.1:0"];
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec![
                "run",
                "--upstream",
                "10.0.0.1:9443",
                "--listen",
                "0.0.0.0:9443",
            ],
            "must be a loopback address",
        ),
        (
            vec![
                "run",
                "--upstream",
                "10.0.0.1:9443",
                "--listen",
                "192.168.1.10:9443",
            ],
            "must be a loopback address",
        ),
        (
            vec![
                "run",
                "--upstream",
                "10.0.0.1:9443",
                "--control",
                "0.0.0.0:9444",
            ],
            "must be a loopback address",
        ),
        (
            vec![
                "run",
                "--upstream",
                "10.0.0.1:9443",
                "--listen",
                "localhost:9443",
            ],
            "expected IP:PORT",
        ),
        (
            vec!["run", "--listen", "127.0.0.1:0"],
            "--upstream HOST:PORT is required",
        ),
        (vec!["run", "--upstream", "no-port"], "expected HOST:PORT"),
        (
            vec![
                "run",
                "--upstream",
                "10.0.0.1:9443",
                "--listen",
                "127.0.0.1:9443",
                "--control",
                "127.0.0.1:9443",
            ],
            "need two ports",
        ),
        // An upstream that reaches this computer: the hosts file already sends the name here.
        (
            [&["run", "--upstream", "127.0.0.1:9443"][..], &local].concat(),
            "THIS computer",
        ),
        (
            [&["run", "--upstream", "[::1]:9443"][..], &local].concat(),
            "THIS computer",
        ),
        (
            [&["run", "--upstream", "0.0.0.0:9443"][..], &local].concat(),
            "THIS computer",
        ),
        (
            [&["run", "--upstream", "localhost:9443"][..], &local].concat(),
            "THIS computer",
        ),
        // Loopback allowed, but it is the relay's own address.
        (
            vec![
                "run",
                "--upstream",
                "127.0.0.1:19443",
                "--allow-loopback-upstream",
                "--listen",
                "127.0.0.1:19443",
                "--control",
                "127.0.0.1:0",
            ],
            "connect to itself",
        ),
        (
            vec!["run", "--upstream", "10.0.0.1:9443", "--bogus"],
            "unexpected argument",
        ),
        (vec!["ctl"], "ctl needs a command"),
        (
            vec!["ctl", "--control", "nowhere", "status"],
            "expected IP:PORT",
        ),
        (vec![], "usage:"),
    ];
    for (args, expected) in cases {
        let output = relay_command(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains(expected),
            "{args:?}: {expected:?} not in {}",
            stderr(&output)
        );
        assert!(
            output.stdout.is_empty(),
            "{args:?} started something: {}",
            stdout(&output)
        );
    }
}

#[test]
fn ctl_talks_to_a_running_relay() {
    let server = FakeServer::start();
    let mut run = Running::start(server.addr, &[]);
    assert!(run.start.contains("[pass] start listen="), "{}", run.start);
    // Bytes through the real binary.
    let mut c = std::net::TcpStream::connect(run.listen).unwrap();
    c.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut up = server.accept();
    ping(&mut c, &mut up);

    let output = run.ctl(&["status"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json = stdout(&output);
    assert_eq!(json.lines().count(), 1, "{json}");
    assert_eq!(text(&json, "mode").as_deref(), Some("pass"), "{json}");
    assert_eq!(num(&json, "bytes_c2s"), Some(4), "{json}");
    assert_eq!(num(&json, "bytes_s2c"), Some(4), "{json}");
    assert_eq!(
        text(&json, "upstream"),
        Some(server.addr.to_string()),
        "{json}"
    );

    let output = run.ctl(&["delay", "250"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(num(&stdout(&output), "delay_ms"), Some(250));
    let line = run.line_with("mode pass -> delay 250ms");
    assert!(line.contains(" [delay 250ms] "), "{line}");
    assert!(is_utc_millis(&line[..24]), "{line}");

    let output = run.ctl(&["frobnicate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stdout(&output).starts_with("{\"ok\":false,"),
        "{}",
        stdout(&output)
    );

    run.child.kill().unwrap();
    run.child.wait().unwrap();
    let output = run.ctl(&["status"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("no answer"), "{output:?}");
}

#[test]
fn cut_after_through_ctl_logs_the_switch_the_one_let_through_and_the_refusal() {
    let server = FakeServer::start();
    let mut run = Running::start(server.addr, &[]);
    let mut open = std::net::TcpStream::connect(run.listen).unwrap();
    open.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut open_up = server.accept();
    ping(&mut open, &mut open_up);

    let output = run.ctl(&["cut-after", "1"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json = stdout(&output);
    assert_eq!(text(&json, "mode").as_deref(), Some("cut-after"), "{json}");
    assert_eq!(num(&json, "remaining"), Some(1), "{json}");
    assert_eq!(num(&json, "closed_connections"), Some(1), "{json}");
    assert_closed(&mut open, "the client open at the switch");

    // The next one is let through ...
    let mut c = std::net::TcpStream::connect(run.listen).unwrap();
    c.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut up = server.accept();
    ping(&mut c, &mut up);
    // ... the one after it is not.
    let mut late = std::net::TcpStream::connect(run.listen).unwrap();
    late.set_read_timeout(Some(DEADLINE)).unwrap();
    assert_closed(&mut late, "the client after the count was used up");

    // One line for the switch, one per connection, whatever order the threads wrote them in.
    let lines = run.lines_with(&[
        "mode pass -> cut-after (1 left): closed 1 open connection(s)",
        "conn 1 close reason=cut-after ",
        "conn 2 open peer=127.0.0.1:",
        "conn 3 refused peer=127.0.0.1:",
    ]);
    assert!(lines[0].contains(" [cut-after (1 left)] "), "{}", lines[0]);
    assert!(
        lines[2].contains("(cut-after: let through, 0 left)"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3].contains(": mode cut-after, none left (closed at once)"),
        "{}",
        lines[3]
    );
    let json = stdout(&run.ctl(&["status"]));
    assert_eq!(num(&json, "remaining"), Some(0), "{json}");
    assert_eq!(num(&json, "accepted"), Some(2), "{json}");

    let output = run.ctl(&["cut-after", "0"]);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    run.child.kill().unwrap();
    run.child.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn sigterm_stops_run_gracefully_and_the_log_holds_no_payload() {
    use std::io::Write;
    use std::time::Duration;

    const REQUEST: &[u8] = b"REQUEST-PAYLOAD-7f3a";
    const ANSWER: &[u8] = b"ANSWER-PAYLOAD-9c1e";
    const SWALLOWED: &[u8] = b"SWALLOWED-PAYLOAD-4b2d";

    let name = format!("link-relay-sigterm-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("relay.log");
    let _ = std::fs::remove_file(&log);
    let server = FakeServer::start();
    let mut run = Running::start(server.addr, &["--log", log.to_str().unwrap()]);

    let mut c = std::net::TcpStream::connect(run.listen).unwrap();
    c.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut up = server.accept();
    c.write_all(REQUEST).unwrap();
    assert_eq!(read_exact(&mut up, REQUEST.len()), REQUEST);
    up.write_all(ANSWER).unwrap();
    assert_eq!(read_exact(&mut c, ANSWER.len()), ANSWER);
    assert_eq!(run.ctl(&["mute-answers"]).status.code(), Some(0));
    up.write_all(SWALLOWED).unwrap();
    wait_until("the answer is dropped", || {
        num(&stdout(&run.ctl(&["status"])), "dropped_s2c") == Some(SWALLOWED.len() as u64)
    });

    let killed = Command::new("kill")
        .args(["-TERM", &run.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let until = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = run.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "the relay did not stop on SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status:?}");
    assert_closed(&mut c, "the client at the stop");
    assert_closed(&mut up, "the server side at the stop");

    // stdout ended with the process: every line it wrote.
    let mut lines = vec![run.start.clone()];
    lines.extend(run.lines.iter());
    let expected = [
        "mode pass -> mute-answers".to_owned(),
        "[pass] conn 1 open peer=127.0.0.1:".to_owned(),
        format!(
            "[mute-answers] conn 1 close reason=stop c2s={} s2c={} dropped_c2s=0 dropped_s2c={} ",
            REQUEST.len(),
            ANSWER.len(),
            SWALLOWED.len()
        ),
        "stopped (connections closed: true, listeners closed: true)".to_owned(),
    ];
    for needle in &expected {
        assert!(
            lines.iter().any(|line| line.contains(needle.as_str())),
            "{needle:?} not in the log:\n{}",
            lines.join("\n")
        );
    }
    assert!(lines.last().unwrap().contains("stopped"), "{lines:?}");
    for line in &lines {
        assert!(is_utc_millis(&line[..24]), "{line}");
    }
    // The --log file holds the same lines; no payload byte anywhere.
    let file = std::fs::read_to_string(&log).unwrap();
    assert_eq!(file.lines().collect::<Vec<_>>(), lines, "{file}");
    for payload in [REQUEST, ANSWER, SWALLOWED] {
        let payload = String::from_utf8_lossy(payload);
        assert!(!file.contains(payload.as_ref()), "{payload} in the log");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
