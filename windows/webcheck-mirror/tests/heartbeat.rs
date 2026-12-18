//! The heartbeat file itself: its shape (the contract in
//! `docs/operations/companion-heartbeat.md`), the kept errors, and that a reader never sees a
//! half-written file.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use prro_webcheck_mirror::heartbeat::{self, kind, Heartbeat};
use serde_json::Value;

fn read(heartbeat: &Heartbeat) -> Value {
    serde_json::from_slice(&std::fs::read(heartbeat.path()).unwrap()).unwrap()
}

fn is_rfc3339_utc_second(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'Z'
        && b.iter()
            .enumerate()
            .all(|(i, c)| [4, 7, 10, 13, 16, 19].contains(&i) || c.is_ascii_digit())
}

#[test]
fn the_file_has_the_shape_of_the_contract_and_nothing_else_is_left_in_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(dir.path()).unwrap();
    heartbeat.add("match", 187);
    heartbeat.add("diverged", 2);
    heartbeat.set("spool_lines_pending", 4);
    heartbeat.error(kind::GATEWAY_UNREACHABLE, "connection refused");

    let file = read(&heartbeat);

    assert_eq!(
        heartbeat.path(),
        dir.path().join("webcheck-mirror.heartbeat.json")
    );
    let keys: BTreeSet<&str> = file
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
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
        ])
    );
    assert_eq!(file["schema_version"], 1);
    assert_eq!(file["component"], "webcheck-mirror");
    // The package's version and which build of it (`<version>+<build>`, src/build_info.rs).
    assert_eq!(file["version"], prro_webcheck_mirror::build_info::VERSION);
    assert!(file["version"]
        .as_str()
        .unwrap()
        .starts_with(concat!(env!("CARGO_PKG_VERSION"), "+")));
    assert_eq!(file["pid"], std::process::id());
    assert!(is_rfc3339_utc_second(file["started_at"].as_str().unwrap()));
    assert!(is_rfc3339_utc_second(file["updated_at"].as_str().unwrap()));
    assert!(file["updated_at"].as_str() >= file["started_at"].as_str());
    if cfg!(target_os = "linux") {
        assert!(file["rss_bytes"].as_u64().unwrap() > 0, "{file}");
    } else {
        assert!(file["rss_bytes"].is_null() || file["rss_bytes"].is_u64());
    }
    assert_eq!(file["host"]["os_family"], std::env::consts::OS);
    assert_eq!(file["host"]["arch"], std::env::consts::ARCH);
    assert!(file["host"]["os_version"].is_string() || file["host"]["os_version"].is_null());
    assert_eq!(
        file["counters"],
        serde_json::json!({"match": 187, "diverged": 2, "spool_lines_pending": 4, "stopped": 0})
    );
    let errors = file["last_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["kind"], "gateway_unreachable");
    assert_eq!(errors[0]["text"], "connection refused");
    assert!(is_rfc3339_utc_second(errors[0]["at"].as_str().unwrap()));
    assert_eq!(errors[0].as_object().unwrap().len(), 3);

    // The temporary file is gone: only the heartbeat is in the folder.
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["webcheck-mirror.heartbeat.json"]);

    // A clean stop says so.
    heartbeat.stop();
    assert_eq!(read(&heartbeat)["counters"]["stopped"], 1);
}

#[test]
fn the_newest_twenty_errors_are_kept_oldest_first_and_long_texts_are_cut() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(dir.path()).unwrap();
    for i in 0..25 {
        heartbeat.error(kind::SPOOL_UNREADABLE_LINE, &format!("#{i}"));
    }
    heartbeat.error(kind::GATEWAY_5XX, &"x".repeat(2000));

    let errors = read(&heartbeat)["last_errors"].as_array().unwrap().clone();

    assert_eq!(errors.len(), heartbeat::ERRORS_KEPT);
    assert_eq!(errors[0]["text"], "#6");
    assert_eq!(errors[18]["text"], "#24");
    assert_eq!(
        errors[19]["text"].as_str().unwrap().chars().count(),
        heartbeat::TEXT_MAX_CHARS
    );
}

#[test]
fn every_error_kind_is_short_stable_snake_case_and_listed_once() {
    let kinds: BTreeSet<&str> = kind::ALL.into_iter().collect();
    assert_eq!(kinds.len(), kind::ALL.len());
    for k in kind::ALL {
        assert!(
            k.len() <= 32
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit()),
            "{k}"
        );
    }
}

#[test]
fn timestamps_are_rfc3339_utc() {
    let at = |seconds: u64| heartbeat::rfc3339_utc(UNIX_EPOCH + Duration::from_secs(seconds));
    assert_eq!(at(0), "1970-01-01T00:00:00Z");
    assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(at(1_700_000_000), "2023-11-14T22:13:20Z");
    assert_eq!(at(1_796_983_260), "2026-12-11T10:01:00Z");
}

#[test]
fn a_reader_never_sees_a_half_written_file() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(dir.path()).unwrap();
    heartbeat.write().unwrap();
    let path = heartbeat.path().to_path_buf();
    let done = Arc::new(AtomicBool::new(false));

    let writer = {
        let heartbeat = heartbeat.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            // Long texts make a file of ~10 KB: a rewrite in place would be caught mid-way.
            for i in 0..600 {
                heartbeat.add("match", 1);
                heartbeat.error(kind::GATEWAY_5XX, &format!("{i} {}", "y".repeat(480)));
            }
            done.store(true, Ordering::SeqCst);
        })
    };
    let (mut whole, mut torn, mut not_opened) = (0u64, 0u64, 0u64);
    while !done.load(Ordering::SeqCst) {
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(_) => whole += 1,
                Err(_) => torn += 1,
            },
            // A rename racing an open may fail the open for an instant on some systems; the
            // contract tells readers to try again next time. What must never happen is a file
            // that opens and is not whole.
            Err(_) => not_opened += 1,
        }
    }
    writer.join().unwrap();

    assert_eq!(
        torn, 0,
        "{torn} torn reads ({whole} whole, {not_opened} not opened)"
    );
    assert!(whole > 0);
    // (On Windows a rename may lose to the reader even after its retries; that write is
    // counted and the next one — here, uncontended — carries everything.)
    heartbeat.write().unwrap();
    assert_eq!(read(&heartbeat)["counters"]["match"], 600);
}
