//! The program from outside: `status`, refusals of bad settings, and (Linux) `run` stopped by
//! SIGTERM the graceful way.

mod common;

use std::process::{Command, Output};

use common::*;
use maria304_tap::tap::Hooks;

fn tap_command(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_maria304-tap"))
        .args(args)
        .output()
        .expect("run maria304-tap")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn status_tells_alive_stopped_and_never_ran() {
    let spool = tempfile::tempdir().unwrap();
    let dir = spool.path().to_str().unwrap();

    let output = tap_command(&["status", "--spool", dir]);
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stdout(&output).contains("NOT RUNNING"),
        "{}",
        stdout(&output)
    );

    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    wait_until("the heartbeat shows the listener", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["listening"] == addr.to_string())
    });
    let output = tap_command(&["status", "--spool", dir]);
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    let text = stdout(&output);
    let expectations = [
        "ALIVE".to_owned(),
        format!("listening on {addr}"),
        format!("device:        {}", device.addr),
        "none connected".to_owned(),
        "0 served, 0 refused".to_owned(),
        ", 0 dropped".to_owned(),
        "last error:    none".to_owned(),
    ];
    for expected in &expectations {
        assert!(
            text.contains(expected.as_str()),
            "{expected:?} not in:\n{text}"
        );
    }
    let output = tap_command(&["status", "--json", "--spool", dir]);
    let value: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["component"], "maria304-tap");

    tap.stop();
    let output = tap_command(&["status", "--spool", dir]);
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stdout(&output).contains("STOPPED cleanly"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn status_calls_an_old_heartbeat_not_running() {
    let spool = tempfile::tempdir().unwrap();
    let beat = serde_json::json!({
        "schema_version": 1, "component": "maria304-tap", "version": "0.1.0", "pid": 1,
        "started_at": "2026-12-13T07:00:00Z", "updated_at": "2026-12-13T08:00:00Z",
        "listen": "127.0.0.1:9104", "listening": "127.0.0.1:9104", "device": "10.0.0.5:9100",
        "spool": "x", "connected": true, "current_conn": 4,
        "counters": {"connections": 4, "stopped": 0},
        "last_errors": [{"at": "2026-12-13T07:59:00Z", "kind": "device_unreachable", "text": "refused"}]
    });
    std::fs::write(
        maria304_tap::heartbeat::path(spool.path()),
        beat.to_string(),
    )
    .unwrap();
    let output = tap_command(&["status", "--spool", spool.path().to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(3));
    let text = stdout(&output);
    assert!(text.contains("NOT RUNNING - last heartbeat"), "{text}");
    assert!(text.contains("device_unreachable: refused"), "{text}");
}

#[test]
fn bad_settings_are_refused_before_anything_starts() {
    let spool = tempfile::tempdir().unwrap();
    let dir = spool.path().to_str().unwrap();
    for (args, expected) in [
        (
            vec!["run", "--spool", dir],
            "--device HOST:PORT is required",
        ),
        (
            vec!["run", "--device", "127.0.0.1:9104", "--spool", dir],
            "talk to itself",
        ),
        (
            vec!["run", "--device", "no-port", "--spool", dir],
            "expected HOST:PORT",
        ),
        (
            vec![
                "run",
                "--device",
                "10.0.0.5:9100",
                "--listen",
                "localhost",
                "--spool",
                dir,
            ],
            "expected IP:PORT",
        ),
        (
            vec!["run", "--device", "10.0.0.5:9100"],
            "exactly one --spool DIR",
        ),
        (
            vec![
                "run",
                "--device",
                "10.0.0.5:9100",
                "--spool",
                dir,
                "--connect-timeout-ms",
                "0",
            ],
            "--connect-timeout-ms 0",
        ),
        (vec!["frames"], "frames needs --spool FILE"),
        (vec!["status"], "status needs exactly one --spool DIR"),
        (vec![], "usage:"),
    ] {
        let output = tap_command(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains(expected),
            "{args:?}: {expected:?} not in {}",
            stderr(&output)
        );
    }
    // Nothing was started: no heartbeat, no spool.
    assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
}

/// What cmd hands over for `--spool "C:\ProgramData\PrroMaria304Tap\spool\" --listen …`: the
/// backslash before the closing quote escapes it, so the folder ends in a quote (and the rest
/// of the line joins it). Refused, with the reason — never a folder of that name.
#[test]
fn a_folder_cmd_left_a_quote_in_is_refused_with_the_reason() {
    let spool = tempfile::tempdir().unwrap();
    let dir = spool.path().to_str().unwrap();
    let quoted = format!("{dir}\" --listen 127.0.0.1:9104");
    for (flag, args) in [
        (
            "--spool",
            vec!["run", "--device", "10.0.0.5:9100", "--spool", &quoted],
        ),
        (
            "--heartbeat-dir",
            vec![
                "run",
                "--device",
                "10.0.0.5:9100",
                "--spool",
                dir,
                "--heartbeat-dir",
                &quoted,
            ],
        ),
        (
            "--heartbeat-dir",
            vec![
                "service",
                "install",
                "--device",
                "10.0.0.5:9100",
                "--spool",
                dir,
                "--heartbeat-dir",
                &quoted,
            ],
        ),
    ] {
        let output = tap_command(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let err = stderr(&output);
        assert!(
            err.contains(flag) && err.contains("leave that last backslash out"),
            "{args:?}: {err}"
        );
    }
    assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
}

#[cfg(not(windows))]
#[test]
fn the_service_commands_say_they_are_for_windows() {
    let spool = tempfile::tempdir().unwrap();
    let output = tap_command(&[
        "service",
        "install",
        "--device",
        "10.0.0.5:9100",
        "--spool",
        spool.path().to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("only on Windows"));
}

#[cfg(unix)]
#[test]
fn sigterm_stops_run_gracefully() {
    use std::io::Write;
    use std::time::Instant;

    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let mut child = Command::new(env!("CARGO_BIN_EXE_maria304-tap"))
        .args([
            "run",
            "--listen",
            "127.0.0.1:0",
            "--device",
            &device.addr.to_string(),
            "--spool",
            spool.path().to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut address = None;
    wait_until("the program listens", DEADLINE, || {
        address = heartbeat(spool.path()).and_then(|h| h["listening"].as_str().map(str::to_owned));
        address.is_some()
    });
    let addr: std::net::SocketAddr = address.unwrap().parse().unwrap();
    let mut one_c = client(addr);
    let mut dev = device.accept();
    one_c.write_all(b"PREP1").unwrap();
    assert_eq!(read_exact(&mut dev, 5), b"PREP1");
    dev.write_all(b"DONE").unwrap();
    assert_eq!(read_exact(&mut one_c, 4), b"DONE");

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let until = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "the tap did not stop on SIGTERM");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(status.success(), "{status:?}");
    assert_closed(&mut one_c);
    assert_eq!(read_to_end(&mut dev), b"");

    let lines = spool_lines(spool.path());
    let close = events(&lines, "close");
    assert_eq!(close.len(), 1);
    assert_eq!(close[0]["detail"]["reason"], "stop");
    assert_eq!(lines.last().unwrap()["ev"], "stop");
    assert_eq!(heartbeat(spool.path()).unwrap()["counters"]["stopped"], 1);
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
    assert!(
        err.contains("stopped (connection closed: true, spool flushed: true)"),
        "{err}"
    );
}

#[test]
fn serial_settings_are_refused_before_anything_starts() {
    let spool = tempfile::tempdir().unwrap();
    let dir = spool.path().to_str().unwrap();
    let serial = ["--listen-serial", "COM11", "--device-serial", "COM1"];
    for (args, expected) in [
        (
            [
                &["run"][..],
                &serial,
                &["--device", "10.0.0.5:9100", "--spool", dir],
            ]
            .concat(),
            "cannot be mixed",
        ),
        (
            [
                &["run"][..],
                &serial,
                &["--listen", "127.0.0.1:9104", "--spool", dir],
            ]
            .concat(),
            "cannot be mixed",
        ),
        (
            vec![
                "run",
                "--device",
                "10.0.0.5:9100",
                "--serial-rate",
                "9600",
                "--spool",
                dir,
            ],
            "belong to the serial mode",
        ),
        (
            vec!["run", "--listen-serial", "COM11", "--spool", dir],
            "--device-serial COMy is required",
        ),
        (
            vec![
                "run",
                "--listen-serial",
                "COM3",
                "--device-serial",
                "com3",
                "--spool",
                dir,
            ],
            "talk to itself",
        ),
        (
            vec![
                "run",
                "--listen-serial",
                "COM11",
                "--device-serial",
                "COM0",
                "--spool",
                dir,
            ],
            "expected a COM port",
        ),
        (
            [
                &["run"][..],
                &serial,
                &["--serial-rate", "fast", "--spool", dir],
            ]
            .concat(),
            "--serial-rate fast",
        ),
        (
            [
                &["service", "install"][..],
                &serial,
                &["--connect-timeout-ms", "9", "--spool", dir],
            ]
            .concat(),
            "cannot be mixed",
        ),
    ] {
        let output = tap_command(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains(expected),
            "{args:?}: {expected:?} not in {}",
            stderr(&output)
        );
    }
    assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
}

#[cfg(not(windows))]
#[test]
fn the_serial_mode_says_it_is_for_windows() {
    let spool = tempfile::tempdir().unwrap();
    let output = tap_command(&[
        "run",
        "--listen-serial",
        "COM11",
        "--device-serial",
        "COM1",
        "--spool",
        spool.path().to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("Windows only"),
        "{}",
        stderr(&output)
    );
    assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
}

#[test]
fn status_shows_a_serial_tap_waiting_for_its_register_port() {
    let spool = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let beat = serde_json::json!({
        "schema_version": 1, "component": "maria304-tap", "version": "0.1.0", "pid": 1,
        "started_at": now, "updated_at": now, "mode": "serial",
        "listen": "COM11", "listening": "COM11", "device": "COM1", "spool": "x",
        "connected": false, "current_conn": null,
        "serial": {
            "settings": "115200 8E2",
            "client": {"port": "COM11", "open": true, "error": null, "lines": null, "outputs": null},
            "device": {"port": "COM1", "open": false,
                       "error": "COM1: Access is denied. (os error 5) - in use by another program",
                       "lines": null, "outputs": null}
        },
        "counters": {"connections": 0, "stopped": 0, "port_open_failures": 12, "parity_errors": 3},
        "last_errors": []
    });
    std::fs::write(
        maria304_tap::heartbeat::path(spool.path()),
        beat.to_string(),
    )
    .unwrap();
    let output = tap_command(&["status", "--spool", spool.path().to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    for expected in [
        "mode:          serial, 115200 8E2",
        "ports:         COM11 open; COM1 NOT open: COM1: Access is denied",
        "listen:        COM11 - COM11 open",
        "3 parity",
        "12 failed opens",
    ] {
        assert!(text.contains(expected), "{expected:?} not in:\n{text}");
    }
}

/// A serial heartbeat, as a service (`service` = its name) or a console run (`null`).
fn serial_heartbeat(dir: &std::path::Path, mode: &str, service: serde_json::Value) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let beat = serde_json::json!({
        "schema_version": 1, "component": "maria304-tap", "version": "0.1.0", "pid": 1,
        "started_at": now, "updated_at": now, "mode": mode, "service": service,
        "listen": "COM11", "listening": "COM11", "device": "COM1", "spool": "x",
        "connected": true, "current_conn": 2,
        "serial": {
            "settings": "115200 8E2",
            "client": {"port": "COM11", "open": true, "error": null, "lines": null, "outputs": null},
            "device": {"port": "COM1", "open": true, "error": null, "lines": null, "outputs": null}
        },
        "counters": {"connections": 1, "stopped": 0},
        "last_errors": []
    });
    std::fs::write(maria304_tap::heartbeat::path(dir), beat.to_string()).unwrap();
}

#[test]
fn status_tells_a_serial_service_to_uninstall_before_the_library_is_pointed_back() {
    let spool = tempfile::tempdir().unwrap();
    let dir = spool.path().to_str().unwrap();
    // No service of this name exists anywhere (on Windows the service manager is asked).
    let absent = ["--name", "PrroMaria304TapTestNoSuchService"];
    let warning = format!("rollback:      {}", maria304_tap::serial::ROLLBACK_ORDER);

    serial_heartbeat(spool.path(), "serial", "PrroMaria304Tap".into());
    let output = tap_command(&[&["status", "--spool", dir][..], &absent].concat());
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert!(text.contains(&warning), "{warning:?} not in:\n{text}");
    assert!(text.contains("uninstall the service FIRST"), "{text}");

    // A console run with no service installed: nothing to warn about.
    serial_heartbeat(spool.path(), "serial", serde_json::Value::Null);
    let text = stdout(&tap_command(
        &[&["status", "--spool", dir][..], &absent].concat(),
    ));
    assert!(!text.contains("rollback:"), "{text}");

    // The TCP mode's rollback is repointing 1C: never this line.
    serial_heartbeat(spool.path(), "tcp", "PrroMaria304Tap".into());
    let text = stdout(&tap_command(&["status", "--spool", dir]));
    assert!(!text.contains("rollback:"), "{text}");

    // A service name status cannot ask about is refused, as everywhere else.
    let output = tap_command(&["status", "--spool", dir, "--name", "no spaces"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn the_readme_rollback_section_of_the_serial_mode_opens_with_the_rollback_order() {
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"))
        .expect("the README");
    let mut lines = readme.lines();
    lines
        .by_ref()
        .find(|line| *line == "### Rollback in the serial mode")
        .expect("a rollback section for the serial mode");
    let first = lines.find(|line| !line.trim().is_empty());
    assert_eq!(first, Some(maria304_tap::serial::ROLLBACK_ORDER));
}
