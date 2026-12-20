//! What the service runs, whole, with the real HTTP gateway client: a gateway that is not
//! there is tried again and again — the service does not end — what `run` would print goes
//! to the day's log file, the heartbeat keeps working, and the stop ends it cleanly. A file of
//! its own: with a heartbeat folder the service installs the heartbeat's panic hook, which is
//! process-wide.
//!
//! All data is invented.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use prro_webcheck_mirror::run::{Retry, Settings};
use prro_webcheck_mirror::service::{self, DailyLog, StopSignal, Timing};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000162280";
const CASHIER: &str = "3123456789";

fn line(n: u64, verb: &str, xml: &str) -> String {
    json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
        "verb": verb, "args": [xml], "ret": "true", "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

#[test]
fn the_service_keeps_trying_a_gateway_that_is_not_there_logs_it_beats_and_stops_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("spool");
    std::fs::create_dir_all(&folder).unwrap();
    let open = format!(
        "<InputParameters><Parameters FN='{PROD_FN}' OperatorID='{CASHIER}'/></InputParameters>"
    );
    let sale = format!("<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"SecretBread\" price=\"68.50\" sum=\"68.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"68.50\"/></payments></check>");
    std::fs::write(
        folder.join("calls-20261207.jsonl"),
        format!(
            "{}\n{}\n",
            line(1, "OpenShift", &open),
            line(2, "FiscalReceipt", &sale)
        ),
    )
    .unwrap();
    let mut config = Config::new();
    config.fn_map.insert(PROD_FN.to_owned(), TEST_FN.to_owned());
    let settings = Settings {
        // Nothing listens there: every call is refused at once.
        gateway: "http://127.0.0.1:1".to_owned(),
        gateway_by_register: Default::default(),
        config,
        folder,
        state: dir.path().join("mirror.state.json"),
        journal: dir.path().join("mirror.journal.jsonl"),
        heartbeat_dir: Some(dir.path().join("companions")),
    };
    let timing = Timing {
        retry: Retry {
            attempts: 2,
            pause: Duration::ZERO,
        },
        http_timeout: Duration::from_secs(5),
        between_passes: Duration::from_millis(10),
        after_failure: Duration::from_secs(3),
    };
    let logs = dir.path().join("logs");
    let log = DailyLog::new(&logs, service::LOG_PREFIX, service::LOG_KEEP_DAYS);
    let stop = StopSignal::new();
    // The stop is asked for when the second failed pass is logged — at the start of the
    // second 3 s wait — whatever a refused connection costs on this system (Windows takes
    // about 2 s to refuse one on the loopback, Linux refuses at once).
    let failed_passes = AtomicUsize::new(0);
    let asked_at: Mutex<Option<Instant>> = Mutex::new(None);

    let code = service::serve(
        "PrroWebCheckMirror",
        Ok(settings),
        &timing,
        &stop,
        &|text: &str| {
            log.line(text);
            if text.ends_with("; trying again in 3 s")
                && failed_passes.fetch_add(1, Ordering::SeqCst) == 1
            {
                *asked_at.lock().unwrap() = Some(Instant::now());
                stop.request();
            }
        },
    );
    let after_the_stop = asked_at
        .lock()
        .unwrap()
        .expect("two failed passes were logged")
        .elapsed();

    assert_eq!(code, 0);
    // It ran until the stop — a gateway that is not there did not end it (two passes failed
    // before the stop was asked for) — and the stop, which came at the start of a 3 s wait,
    // was not waited out.
    assert!(
        after_the_stop < Duration::from_millis(1500),
        "{after_the_stop:?}"
    );

    // One file, named by the day (UTC) of the time each of its lines begins with.
    let files: Vec<_> = std::fs::read_dir(&logs)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let text = std::fs::read_to_string(logs.join(&files[0])).unwrap();
    assert_eq!(
        files[0],
        format!("webcheck-mirror-service-{}.log", &text[..10])
    );
    assert!(text.lines().all(|l| l.starts_with(&text[..10])), "{text}");
    let lines: Vec<&str> = text.lines().map(|l| l.split_once(' ').unwrap().1).collect();
    assert!(
        lines[0].starts_with(concat!(
            "service PrroWebCheckMirror started (prro-webcheck-mirror ",
            env!("CARGO_PKG_VERSION"),
            "): gateway http://127.0.0.1:1, spool "
        )),
        "{text}"
    );
    assert_eq!(
        *lines.last().unwrap(),
        "service PrroWebCheckMirror stopped (exit code 0)"
    );
    // What the counters started from: the first start, so none kept yet.
    assert!(
        lines[1].starts_with("counters since installation: no ")
            && lines[1].ends_with("webcheck-mirror.counters.json yet, they start from zero"),
        "{text}"
    );
    // A pass at once and another after the 3 s wait: tried again, not given up.
    let failures = &lines[2..lines.len() - 1];
    assert_eq!(failures.len(), 2, "{text}");
    for failure in failures {
        assert!(
            failure.starts_with(
                "the gateway did not answer for call 2026-12-07T10:30:15.1230000+02:00:4242:1: "
            ),
            "{text}"
        );
        assert!(failure.ends_with("; trying again in 3 s"), "{text}");
    }
    // What `run` prints carries no receipt content; neither does the log.
    for secret in ["SecretBread", CASHIER, PROD_FN, TEST_FN, "68.50"] {
        assert!(!text.contains(secret), "the log has {secret:?}: {text}");
    }

    // The heartbeat: a pass and an error for every failure, the retries inside each, and the
    // clean stop.
    let beat: Value = serde_json::from_slice(
        &std::fs::read(
            dir.path()
                .join("companions")
                .join("webcheck-mirror.heartbeat.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let passes = failures.len() as u64;
    assert_eq!(beat["counters"]["passes"], passes, "{beat}");
    assert_eq!(beat["counters"]["commands_posted"], 2 * passes, "{beat}");
    assert_eq!(beat["counters"]["spool_lines_pending"], 2, "{beat}");
    assert_eq!(beat["counters"]["stopped"], 1, "{beat}");
    let errors = beat["last_errors"].as_array().unwrap();
    assert_eq!(errors.len() as u64, passes, "{beat}");
    assert!(
        errors.iter().all(|e| e["kind"] == "gateway_unreachable"),
        "{beat}"
    );
    // Nothing was sent, so nothing is done: the next start begins with the shift open.
    assert!(!dir.path().join("mirror.state.json").exists());
    assert!(!dir.path().join("mirror.journal.jsonl").exists());
}
