//! What the service runs, whole, with the real HTTP gateway client: a gateway that is not
//! there is tried again and again — the service does not end — what `run` would print goes
//! to the day's log file, the heartbeat keeps working, and the stop ends it cleanly. A file of
//! its own: with a heartbeat folder the service installs the heartbeat's panic hook, which is
//! process-wide. (As `windows/webcheck-mirror/tests/service_serve.rs`.)
//!
//! All data is invented.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use maria304_driver::session::canonical::Maps;
use maria304_driver::wire::encode_frame;
use maria304_mirror::run::{Config, Retry, Settings};
use maria304_mirror::service::{self, DailyLog, StopSignal, Timing};
use serde_json::{json, Value};

const DEVICE: &str = "192.0.2.10:9100";
const REGISTER: &str = "4000000001";
const CASHIER: &str = "Касир Таємний";

/// The most the service may run here; past it the test FAILS. (Two passes and one 2 s pause; a
/// refused connection costs about 2 s on Windows.)
const LIMIT: Duration = Duration::from_secs(10);

/// A login and a shift open, both accepted.
fn spool() -> String {
    let mut text = format!(
        "{}\n",
        json!({"v": 1, "ts": "2026-12-16T10:00:00.000+02:00", "conn": 1, "ev": "open",
               "detail": {"peer": "127.0.0.1:50000", "device": DEVICE}})
    );
    let login = format!("UPAS1234567890{CASHIER}");
    let frames = [
        ("c2d", "CSIN1"),
        ("d2c", "READY"),
        ("c2d", login.as_str()),
        ("d2c", "READY"),
        ("c2d", "nrep"),
        ("d2c", "READY"),
    ];
    for (n, (dir, frame)) in frames.into_iter().enumerate() {
        // CRC after `CSIN1`, as on a real device: without one the last frame of an open
        // connection is never complete, and there is nothing to send.
        let hex: String = encode_frame(frame, frame != "CSIN1")
            .expect("a frame")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        text.push_str(&format!(
            "{}\n",
            json!({"v": 1, "ts": "2026-12-16T10:00:01.000+02:00", "conn": 1, "n": n,
                   "dir": dir, "hex": hex})
        ));
    }
    text
}

#[test]
fn the_service_keeps_trying_a_gateway_that_is_not_there_logs_it_beats_and_stops_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("spool");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("frames-20261216.jsonl"), spool()).unwrap();
    let settings = Settings {
        // Nothing listens there: every request is refused at once.
        gateways: BTreeMap::from([(REGISTER.to_owned(), "http://127.0.0.1:1".to_owned())]),
        config: Config {
            devices: BTreeMap::from([(DEVICE.to_owned(), REGISTER.to_owned())]),
            cashiers: BTreeMap::from([(CASHIER.to_owned(), "3123456789".to_owned())]),
            maps: Maps::default(),
        },
        folder,
        state: dir.path().join("mirror.state.json"),
        journal: dir.path().join("mirror.journal.jsonl"),
        heartbeat_dir: Some(dir.path().join("companions")),
        from_now: false,
    };
    let timing = Timing {
        retry: Retry {
            attempts: 2,
            pause: Duration::ZERO,
        },
        http_timeout: Duration::from_secs(5),
        stop_grace: Duration::from_secs(1),
        between_passes: Duration::from_millis(10),
        after_failure: Duration::from_secs(2),
    };
    let logs = dir.path().join("logs");
    let stop = StopSignal::new();
    let (ended, end) = mpsc::channel();
    let (until, log_dir) = (stop.clone(), logs.clone());
    std::thread::spawn(move || {
        let log = DailyLog::new(log_dir, service::LOG_PREFIX, service::LOG_KEEP_DAYS);
        // The stop is asked for when the second failed pass is logged — at the start of the
        // second 2 s wait — whatever a refused connection costs on this system.
        let failed_passes = AtomicUsize::new(0);
        let asked_at: Mutex<Option<Instant>> = Mutex::new(None);
        let code = service::serve(
            "PrroMaria304Mirror",
            Ok(settings),
            &timing,
            &until,
            &|text: &str| {
                log.line(text);
                if text.ends_with("; trying again in 2 s")
                    && failed_passes.fetch_add(1, Ordering::SeqCst) == 1
                {
                    *asked_at.lock().unwrap() = Some(Instant::now());
                    until.request();
                }
            },
        );
        let asked_at = *asked_at.lock().unwrap();
        let _ = ended.send((code, asked_at.map(|at| at.elapsed())));
    });
    let Ok((code, after_the_stop)) = end.recv_timeout(LIMIT) else {
        stop.request();
        panic!(
            "the service did not end within {} s of trying a gateway that is not there",
            LIMIT.as_secs()
        );
    };
    let after_the_stop = after_the_stop.expect("two failed passes were logged");

    assert_eq!(code, 0);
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
        format!("maria304-mirror-service-{}.log", &text[..10])
    );
    let lines: Vec<&str> = text.lines().map(|l| l.split_once(' ').unwrap().1).collect();
    assert!(
        lines[0].starts_with(
            "service PrroMaria304Mirror started: gateway 4000000001=http://127.0.0.1:1, spool "
        ) && lines[0].ends_with(&format!(
            "; build {} {}",
            maria304_mirror::BUILD_IDENTITY,
            maria304_mirror::BUILD_TARGET
        )),
        "{text}"
    );
    assert_eq!(
        *lines.last().unwrap(),
        "service PrroMaria304Mirror stopped (exit code 0)"
    );
    // A pass at once and another after the 2 s wait: tried again, not given up.
    let failures = &lines[1..lines.len() - 1];
    assert_eq!(failures.len(), 2, "{text}");
    for failure in failures {
        assert!(
            failure.starts_with("the gateway did not answer for GET /v1/status/4000000001: ")
                && failure.ends_with("; trying again in 2 s"),
            "{text}"
        );
    }
    // Nor the cashier of the recording and of the map.
    for secret in [CASHIER, "Таємний", "3123456789", "1234567890"] {
        assert!(!text.contains(secret), "the log has {secret:?}: {text}");
    }

    // The heartbeat: a pass and an error for every failure, and the clean stop.
    let beat: Value = serde_json::from_slice(
        &std::fs::read(
            dir.path()
                .join("companions")
                .join("maria304-mirror.heartbeat.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(beat["counters"]["passes"], 2, "{beat}");
    assert_eq!(beat["counters"]["stopped"], 1, "{beat}");
    let errors = beat["last_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{beat}");
    assert!(
        errors.iter().all(|e| e["kind"] == "gateway_unreachable"),
        "{beat}"
    );
    // Nothing was sent, so nothing is done: the next start begins with the shift open.
    assert!(!dir.path().join("mirror.journal.jsonl").exists());
}
