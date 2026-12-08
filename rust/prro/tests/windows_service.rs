//! The gateway as a Windows service — the platform-neutral half (`runtime::service`): the
//! service's name, where it lives, how the service manager starts it, the stop signal the
//! serving code waits on, and the day-per-file log a service writes instead of a console.
//!
//! The half that talks to the Windows service manager runs on a real one in the Windows
//! smoke (`scripts/windows/gateway-smoke.ps1`).

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDate;
use prro::runtime::service::log::DailyLog;
use prro::runtime::service::{
    check_name, launch_arguments, layout, stop_channel, ServiceError, DEFAULT_SERVICE_NAME,
};

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

// ── the name ───────────────────────────────────────────────────────────────

#[test]
fn a_service_name_is_plain_latin_and_not_too_long() {
    for good in [
        DEFAULT_SERVICE_NAME,
        "a",
        "Prro-Gateway_2.test",
        &"n".repeat(80),
    ] {
        assert_eq!(check_name(good), Ok(()), "{good}");
    }
    for bad in [
        "",
        "two words",
        "Шлюз",
        "a/b",
        "a\\b",
        "quote\"d",
        &"n".repeat(81),
    ] {
        assert_eq!(
            check_name(bad),
            Err(ServiceError::BadName(bad.to_string())),
            "{bad}"
        );
    }
}

// ── where it lives, how it is started ──────────────────────────────────────

#[test]
fn the_service_lives_in_the_configs_folder_and_logs_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("prro.toml");
    std::fs::write(&config, "").unwrap();

    let found = layout(&config).expect("layout");

    assert_eq!(found.config, config);
    assert_eq!(found.home, dir.path());
    assert_eq!(found.log_dir, dir.path().join("logs"));
    assert!(found.config.is_absolute());
}

#[test]
fn a_config_that_is_not_there_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such.toml");

    assert_eq!(
        layout(&missing),
        Err(ServiceError::ConfigMissing(missing.clone()))
    );
    // A folder is not a config either.
    assert_eq!(
        layout(dir.path()),
        Err(ServiceError::ConfigMissing(dir.path().to_path_buf()))
    );
}

#[test]
fn the_service_manager_starts_the_run_command_with_the_config_and_the_name() {
    let arguments = launch_arguments(Path::new("/srv/prro/prro.toml"), "PrroGateway2");

    let expected: Vec<OsString> = [
        "service",
        "run",
        "--config",
        "/srv/prro/prro.toml",
        "--name",
        "PrroGateway2",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    assert_eq!(arguments, expected);
}

// ── the stop signal ────────────────────────────────────────────────────────

#[tokio::test]
async fn nothing_stops_until_a_stop_is_asked_for() {
    let (handle, signal) = stop_channel();

    assert!(!signal.is_stopped());
    let waited = tokio::time::timeout(Duration::from_millis(150), signal.clone().wait()).await;
    assert!(waited.is_err(), "the wait must not resolve by itself");

    handle.stop();
    assert!(signal.is_stopped());
    tokio::time::timeout(Duration::from_secs(5), signal.wait())
        .await
        .expect("the wait resolves after the stop");
}

#[tokio::test]
async fn a_stop_that_came_before_anybody_waited_is_still_seen() {
    let (handle, signal) = stop_channel();
    handle.stop();
    handle.stop();

    tokio::time::timeout(Duration::from_secs(5), signal.wait())
        .await
        .expect("a stop during boot is not lost");
}

#[tokio::test]
async fn a_stop_wakes_a_waiter_that_is_already_waiting() {
    let (handle, signal) = stop_channel();
    let waiter = tokio::spawn(signal.wait());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished());

    handle.stop();

    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("woken")
        .expect("joined");
}

#[tokio::test]
async fn with_nobody_left_to_ask_the_gateway_stops_rather_than_serve_on_unstoppable() {
    let (handle, signal) = stop_channel();
    drop(handle);

    tokio::time::timeout(Duration::from_secs(5), signal.wait())
        .await
        .expect("the wait resolves when the handle is gone");
}

// ── the log ────────────────────────────────────────────────────────────────

fn log_on(dir: &Path, keep: usize, today: Arc<Mutex<NaiveDate>>) -> DailyLog {
    DailyLog::with_clock(dir, "prro-service", keep, move || *today.lock().unwrap())
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn lines_go_to_the_days_file_and_a_new_day_starts_a_new_file() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs"); // not there yet: the log makes it
    let today = Arc::new(Mutex::new(day(2026, 12, 8)));
    let log = log_on(&logs, 30, today.clone());

    (&log).write_all(b"first\n").unwrap();
    (&log).write_all(b"second\n").unwrap();
    *today.lock().unwrap() = day(2026, 12, 9);
    (&log).write_all(b"third\n").unwrap();
    (&log).flush().unwrap();

    assert_eq!(
        names(&logs),
        vec!["prro-service-2026-12-08.log", "prro-service-2026-12-09.log"]
    );
    assert_eq!(
        std::fs::read_to_string(log.file_for(day(2026, 12, 8))).unwrap(),
        "first\nsecond\n"
    );
    assert_eq!(
        std::fs::read_to_string(log.file_for(day(2026, 12, 9))).unwrap(),
        "third\n"
    );
    assert_eq!(
        log.file_for(day(2026, 1, 5)),
        logs.join("prro-service-2026-01-05.log")
    );
}

#[test]
fn a_restarted_service_adds_to_the_days_file() {
    let dir = tempfile::tempdir().unwrap();
    let today = Arc::new(Mutex::new(day(2026, 12, 8)));

    (&log_on(dir.path(), 30, today.clone()))
        .write_all(b"before the restart\n")
        .unwrap();
    let again = log_on(dir.path(), 30, today);
    (&again).write_all(b"after it\n").unwrap();

    assert_eq!(
        std::fs::read_to_string(again.file_for(day(2026, 12, 8))).unwrap(),
        "before the restart\nafter it\n"
    );
}

#[test]
fn only_the_newest_days_are_kept_and_nothing_that_is_not_ours_is_touched() {
    let dir = tempfile::tempdir().unwrap();
    for old in 1..=5 {
        std::fs::write(
            dir.path().join(format!("prro-service-2026-12-0{old}.log")),
            "old",
        )
        .unwrap();
    }
    let foreign = [
        "prro-service-notes.txt",
        "prro-service-2026-12-01.log.bak",
        "other-2026-12-01.log",
        "prro-service-2026-1-5.log",
        "prro-service-2026-13-40.log",
        "prro-service2026-12-01.log",
    ];
    for name in foreign {
        std::fs::write(dir.path().join(name), "not ours").unwrap();
    }
    let today = Arc::new(Mutex::new(day(2026, 12, 8)));
    let log = log_on(dir.path(), 3, today);

    (&log).write_all(b"today\n").unwrap();

    let mut expected: Vec<String> = foreign.iter().map(|n| n.to_string()).collect();
    // Three days stay, the day being written among them.
    expected.extend(
        ["04", "05", "08"]
            .iter()
            .map(|d| format!("prro-service-2026-12-{d}.log")),
    );
    expected.sort();
    assert_eq!(names(dir.path()), expected);
}

#[test]
fn old_days_are_dropped_when_a_day_starts_not_on_every_line() {
    let dir = tempfile::tempdir().unwrap();
    let today = Arc::new(Mutex::new(day(2026, 12, 8)));
    let log = log_on(dir.path(), 1, today.clone());
    (&log).write_all(b"a\n").unwrap();
    // Somebody puts an older day's file back while the service runs.
    let returned = dir.path().join("prro-service-2026-12-01.log");
    std::fs::write(&returned, "returned").unwrap();

    (&log).write_all(b"b\n").unwrap();
    assert!(returned.exists(), "the same day: nothing is dropped");

    *today.lock().unwrap() = day(2026, 12, 9);
    (&log).write_all(b"c\n").unwrap();
    assert_eq!(names(dir.path()), vec!["prro-service-2026-12-09.log"]);
}

#[test]
fn a_log_that_cannot_be_written_says_so_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    // The log's folder is a FILE: nothing can be created in it.
    let blocked = dir.path().join("logs");
    std::fs::write(&blocked, "in the way").unwrap();
    let today = Arc::new(Mutex::new(day(2026, 12, 8)));
    let log = log_on(&blocked, 30, today);

    assert!((&log).write_all(b"lost\n").is_err());
    (&log).flush().expect("nothing open: nothing to flush");

    std::fs::remove_file(&blocked).unwrap();
    (&log)
        .write_all(b"kept\n")
        .expect("the next line opens the file");
    assert_eq!(
        std::fs::read_to_string(log.file_for(day(2026, 12, 8))).unwrap(),
        "kept\n"
    );
}

#[test]
fn the_gateways_own_log_lines_land_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let today = Arc::new(Mutex::new(day(2026, 12, 8)));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log_on(dir.path(), 30, today))
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(register = "4000000001", "the service is serving");
    });

    let text = std::fs::read_to_string(dir.path().join("prro-service-2026-12-08.log")).unwrap();
    assert!(text.contains("the service is serving"), "{text}");
    assert!(text.contains("4000000001"), "{text}");
    assert!(
        !text.contains('\u{1b}'),
        "no colour codes in a file: {text}"
    );
}

// ── the command line off Windows ───────────────────────────────────────────

#[cfg(not(windows))]
#[test]
fn off_windows_the_service_commands_say_so_and_do_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("prro.toml");
    std::fs::write(&config, "").unwrap();
    let config = config.to_str().unwrap();

    for arguments in [
        vec!["service", "install", "--config", config],
        vec!["service", "uninstall"],
        vec!["service", "run", "--config", config],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_prro"))
            .args(&arguments)
            .output()
            .expect("the prro binary must start");
        assert_eq!(out.status.code(), Some(1), "{arguments:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("only on Windows"),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(names(dir.path()), vec!["prro.toml"], "nothing was created");
}

#[test]
fn the_help_lists_the_service_command() {
    let out = Command::new(env!("CARGO_BIN_EXE_prro"))
        .arg("--help")
        .output()
        .expect("the prro binary must start");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(
        text.lines().any(|l| l.trim_start().starts_with("service ")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.trim_start().starts_with("serve ")),
        "{text}"
    );
}
