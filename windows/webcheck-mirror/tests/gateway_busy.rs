//! The gateway's "come back" — HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING` with a
//! `Retry-After`, answered on every route while it installs a new version of itself or while a
//! new process of it starts, with nothing recorded — is NOT an answer: the mirror waits as asked
//! and sends the same command, under the same key, again; up to ten minutes of waiting for one
//! command, then the run stops there as for a gateway that does not answer. Any other 503 is the
//! gateway's answer, as before. The stand-in notes the waits; it sleeps none of them.
//!
//! All data is invented.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use prro_webcheck_mirror::heartbeat::Heartbeat;
use prro_webcheck_mirror::run::{
    self, Counts, Gateway, HttpGateway, Reply, Retry, Runner, State, Stop,
};
use prro_webcheck_mirror::service::{Follow, StopSignal, Timing};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000000002";
const CASHIER: &str = "3123456789";
const SPOOL: &str = "calls-20261207.jsonl";
const UPDATING: &str = "GATEWAY_UPDATING";
const STARTING: &str = "GATEWAY_STARTING";

fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The gateway's "come back", as its listener fronts answer it.
fn come_back(code: &str, retry_after: Option<&str>) -> Reply {
    Reply {
        status: 503,
        body: json!({"ok": false, "error_code": code,
                     "error_message": "the gateway is busy; repeat the same request"}),
        retry_after: retry_after.map(str::to_owned),
    }
}

fn refusal(status: u16, code: &str, retry_after: Option<&str>) -> Reply {
    Reply {
        status,
        body: json!({"ok": false, "error_code": code, "error_message": "refused"}),
        retry_after: retry_after.map(str::to_owned),
    }
}

fn accepted(command: &Value) -> Reply {
    Reply {
        status: 200,
        body: json!({"ok": true, "document_state": "ACK",
                     "fiscal_id": format!("F-{}", command["command_type"].as_str().unwrap())}),
        retry_after: None,
    }
}

/// A gateway that answers a command with the first entry of `script` for its type (each entry
/// once) and accepts everything else. It notes every command it was sent and every wait it was
/// asked for, and sleeps none — unless `stop_during_wait` is set: then, while waiting, it asks
/// for that stop and waits the real way ([`run::sleep_unless_stopped`]), which must end at once.
#[derive(Default)]
struct Stub {
    script: Vec<(&'static str, Reply)>,
    sent: Vec<Value>,
    waits: Vec<Duration>,
    stop_during_wait: Option<StopSignal>,
}

impl Stub {
    fn scripted(script: Vec<(&'static str, Reply)>) -> Self {
        Self {
            script,
            ..Self::default()
        }
    }

    fn keys(&self) -> Vec<String> {
        self.sent
            .iter()
            .map(|c| c["idempotency_key"].as_str().unwrap().to_owned())
            .collect()
    }
}

impl Gateway for Stub {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        self.sent.push(command.clone());
        let kind = command["command_type"].as_str().unwrap_or_default();
        Ok(match self.script.iter().position(|(k, _)| *k == kind) {
            Some(at) => self.script.remove(at).1,
            None => accepted(command),
        })
    }

    fn wait_busy(&mut self, pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
        self.waits.push(pause);
        match &self.stop_during_wait {
            Some(stop) => {
                stop.request();
                run::sleep_unless_stopped(pause, stop_requested)
            }
            None => true,
        }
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
        let rig = Self {
            dir: tempfile::tempdir().unwrap(),
            config,
        };
        // A shift open, then a sale in it.
        std::fs::write(
            rig.dir.path().join(SPOOL),
            format!("{}\n{}\n", open_shift(1), sale(2)),
        )
        .unwrap();
        rig
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("mirror.state.json")
    }
    fn journal(&self) -> PathBuf {
        self.dir.path().join("mirror.journal.jsonl")
    }
    fn pass(&self, gateway: &mut Stub, heartbeat: Option<&Heartbeat>) -> Result<Counts, Stop> {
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
        .pass(&[self.dir.path().join(SPOOL)])
    }
    fn journal_lines(&self) -> Vec<Value> {
        std::fs::read_to_string(self.journal())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    /// The saved state; the default one when there is no state file yet.
    fn saved_state(&self) -> State {
        std::fs::read_to_string(self.state())
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap_or_default()
    }
    fn lines_done(&self) -> Option<u64> {
        self.saved_state().done.get(SPOOL).copied()
    }
}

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
        &format!("<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"Bread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>"),
    )
}

fn key(n: u64) -> String {
    format!("wcmirror:2026-12-07T10:30:15.1230000+02:00:4242:{n}")
}

// ── the "come back" is waited for ────────────────────────────────────────────────────────────

#[test]
fn updating_twice_then_an_answer_is_one_command_sent_three_times_under_the_same_key() {
    let rig = Rig::new();
    let beat_dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(beat_dir.path()).unwrap();
    let mut gateway = Stub::scripted(vec![
        ("SHIFT_OPEN", come_back(UPDATING, Some("30"))),
        ("SHIFT_OPEN", come_back(UPDATING, Some("30"))),
    ]);

    let counts = rig.pass(&mut gateway, Some(&heartbeat)).expect("pass");

    // The same command, the same key, three times; the sale after it once.
    assert_eq!(gateway.keys(), [key(1), key(1), key(1), key(2)]);
    assert_eq!(gateway.sent[0], gateway.sent[2]);
    assert_eq!(gateway.waits, [seconds(30), seconds(30)]);
    // One call journalled once, as matched: the "come back" is no divergence.
    assert_eq!(
        counts,
        Counts {
            matched: 2,
            ..Counts::default()
        }
    );
    let journal = rig.journal_lines();
    assert_eq!(journal.len(), 2);
    assert_eq!(journal[0]["result"], "match");
    assert_eq!(journal[0]["steps"].as_array().unwrap().len(), 1);
    assert_eq!(journal[0]["steps"][0]["http"], 200);
    assert_eq!(rig.lines_done(), Some(2));

    let counters = heartbeat.counters();
    assert_eq!(counters.get("gateway_busy_waits"), Some(&2), "{counters:?}");
    assert_eq!(counters.get("commands_posted"), Some(&4), "{counters:?}");
    for not_counted in ["gateway_5xx", "diverged", "retries"] {
        assert_eq!(
            counters.get(not_counted),
            None,
            "{not_counted}: {counters:?}"
        );
    }
    assert!(heartbeat.errors().is_empty(), "{:?}", heartbeat.errors());
}

#[test]
fn starting_without_a_retry_after_or_with_one_that_is_not_seconds_waits_five_seconds() {
    let rig = Rig::new();
    let mut gateway = Stub::scripted(vec![
        ("SHIFT_OPEN", come_back(STARTING, None)),
        ("SHIFT_OPEN", come_back(STARTING, Some("soon"))),
    ]);

    let counts = rig.pass(&mut gateway, None).expect("pass");

    assert_eq!(gateway.waits, [seconds(5), seconds(5)]);
    assert_eq!(gateway.keys(), [key(1), key(1), key(1), key(2)]);
    assert_eq!((counts.matched, counts.diverged), (2, 0));
}

#[test]
fn a_retry_after_is_taken_within_one_and_sixty_seconds() {
    let rig = Rig::new();
    let mut gateway = Stub::scripted(vec![
        ("SHIFT_OPEN", come_back(UPDATING, Some("0"))),
        ("SHIFT_OPEN", come_back(UPDATING, Some("9999"))),
        ("SHIFT_OPEN", come_back(UPDATING, Some("61"))),
        ("SHIFT_OPEN", come_back(UPDATING, Some("7"))),
    ]);

    rig.pass(&mut gateway, None).expect("pass");

    assert_eq!(
        gateway.waits,
        [seconds(1), seconds(60), seconds(60), seconds(7)]
    );
}

#[test]
fn a_gateway_that_says_come_back_for_ten_minutes_stops_the_run_and_the_next_run_sends_it_again() {
    let rig = Rig::new();
    let beat_dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(beat_dir.path()).unwrap();
    // Far longer than the cap; it would accept after that.
    let mut gateway = Stub::scripted(
        (0..100)
            .map(|_| ("SHIFT_OPEN", come_back(UPDATING, Some("60"))))
            .collect(),
    );

    let stop = rig
        .pass(&mut gateway, Some(&heartbeat))
        .expect_err("must stop");

    match &stop {
        Stop::GatewayUnreachable { call, reason } => {
            assert_eq!(call, "2026-12-07T10:30:15.1230000+02:00:4242:1");
            assert_eq!(
                reason,
                "it still answers HTTP 503 GATEWAY_UPDATING after 600 s of waiting"
            );
        }
        other => panic!("{other:?}"),
    }
    // Ten waits of a minute are the ten minutes; the eleventh "come back" stops the run.
    assert_eq!(gateway.waits, vec![seconds(60); 10]);
    assert_eq!(gateway.waits.iter().sum::<Duration>(), run::BUSY_WAIT_CAP);
    assert_eq!(gateway.keys(), vec![key(1); 11]);
    // Not done, not journalled, nobody has a shift; nothing after it was sent.
    assert_eq!(rig.saved_state(), State::default());
    assert!(rig.journal_lines().is_empty());
    assert_eq!(heartbeat.counters().get("gateway_busy_waits"), Some(&10));
    let kinds: Vec<String> = heartbeat.errors().into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, ["gateway_unreachable"]);

    // The next run sends the same call again, under the same key, and goes on.
    let mut back = Stub::default();
    let counts = rig.pass(&mut back, None).expect("resumed pass");
    assert_eq!(back.keys(), [key(1), key(2)]);
    assert_eq!(counts.matched, 2);
    assert_eq!(rig.lines_done(), Some(2));
}

// ── any other 503 is an answer ───────────────────────────────────────────────────────────────

#[test]
fn another_503_or_a_busy_code_under_another_status_is_the_gateways_answer_as_before() {
    for answer in [
        refusal(503, "NODE_BLOCKED", Some("30")),
        refusal(503, "FN_NOT_PROVISIONED", None),
        refusal(503, "DPS_UNREACHABLE", None),
        refusal(500, UPDATING, Some("30")),
        refusal(502, STARTING, None),
    ] {
        let rig = Rig::new();
        let beat_dir = tempfile::tempdir().unwrap();
        let heartbeat = Heartbeat::new(beat_dir.path()).unwrap();
        let mut gateway = Stub::scripted(vec![("SELL", answer.clone())]);

        let counts = rig.pass(&mut gateway, Some(&heartbeat)).expect("pass");

        let case = format!("{} {}", answer.status, answer.body["error_code"]);
        assert_eq!(gateway.keys(), [key(1), key(2)], "{case}");
        assert!(gateway.waits.is_empty(), "{case}");
        assert_eq!((counts.matched, counts.diverged), (1, 1), "{case}");
        let journal = rig.journal_lines();
        assert_eq!(journal[1]["result"], "diverged", "{case}");
        assert_eq!(journal[1]["steps"][0]["http"], answer.status, "{case}");
        assert_eq!(
            journal[1]["steps"][0]["error_code"], answer.body["error_code"],
            "{case}"
        );
        assert_eq!(rig.lines_done(), Some(2), "{case}");
        let counters = heartbeat.counters();
        assert_eq!(counters.get("gateway_5xx"), Some(&1), "{case}");
        assert_eq!(counters.get("gateway_busy_waits"), None, "{case}");
    }
}

// ── a stop while waiting ─────────────────────────────────────────────────────────────────────

#[test]
fn a_stop_of_the_service_while_waiting_ends_the_wait_at_once_and_leaves_the_line_not_done() {
    let rig = Rig::new();
    let stop = StopSignal::new();
    let mut gateway = Stub::scripted(vec![("SHIFT_OPEN", come_back(UPDATING, Some("60")))]);
    gateway.stop_during_wait = Some(stop.clone());
    let timing = Timing {
        retry: Retry {
            attempts: 3,
            pause: Duration::ZERO,
        },
        http_timeout: seconds(5),
        between_passes: Duration::from_millis(10),
        after_failure: seconds(60),
    };
    let log = Mutex::new(Vec::new());
    let started = Instant::now();
    // Should the stop never reach the wait, the loop would follow for ever: a late stop of
    // its own ends it (and the time below says the wait did not end it).
    let watchdog = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(seconds(10));
        watchdog.request();
    });

    Follow {
        gateway: &mut gateway,
        config: &rig.config,
        folder: rig.dir.path(),
        state: &rig.state(),
        journal: &rig.journal(),
        heartbeat: None,
        timing: &timing,
    }
    .until_stopped(&stop, &|line: &str| {
        log.lock().unwrap().push(line.to_owned())
    });

    // The minute's wait ended at once; a stop is not a failure of the pass.
    assert!(started.elapsed() < seconds(5), "{:?}", started.elapsed());
    assert_eq!(gateway.waits, [seconds(60)]);
    assert_eq!(gateway.keys(), [key(1)]);
    assert!(log.into_inner().unwrap().is_empty());
    // Nothing done, nothing journalled, nobody has a shift.
    assert_eq!(rig.saved_state(), State::default());
    assert!(rig.journal_lines().is_empty());

    // The next start sends that call again, under the same key.
    let mut back = Stub::default();
    rig.pass(&mut back, None).expect("pass");
    assert_eq!(back.keys(), [key(1), key(2)]);
    assert_eq!(rig.lines_done(), Some(2));
}

#[test]
fn the_real_wait_sleeps_the_whole_pause_or_ends_as_soon_as_a_stop_is_asked_for() {
    let started = Instant::now();
    assert!(run::sleep_unless_stopped(
        Duration::from_millis(150),
        &|| false
    ));
    assert!(started.elapsed() >= Duration::from_millis(150));

    let started = Instant::now();
    assert!(!run::sleep_unless_stopped(seconds(5), &|| true));
    assert!(started.elapsed() < seconds(1), "{:?}", started.elapsed());

    // A stop asked for in the middle of the wait.
    let asked = Cell::new(0);
    let started = Instant::now();
    let stopped = !run::sleep_unless_stopped(seconds(5), &|| {
        asked.set(asked.get() + 1);
        asked.get() > 3
    });
    assert!(stopped);
    assert!(started.elapsed() < seconds(2), "{:?}", started.elapsed());
}

// ── the real HTTP client ─────────────────────────────────────────────────────────────────────

#[test]
fn the_http_gateway_reads_the_retry_after_of_an_answer() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let body = r#"{"ok":false,"error_code":"GATEWAY_UPDATING","error_message":"busy"}"#;
    let server = std::thread::spawn(move || {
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
        let response = format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nRetry-After: 30\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });

    let reply = HttpGateway::new(&base, seconds(5))
        .post(&json!({"command_type": "SELL", "idempotency_key": "k-1"}))
        .expect("an answer");
    server.join().unwrap();

    assert_eq!(reply.status, 503);
    assert_eq!(reply.retry_after.as_deref(), Some("30"));
    assert!(run::is_gateway_busy(&reply));
    assert_eq!(run::busy_wait(reply.retry_after.as_deref()), seconds(30));
}
