//! The REAL `prro serve`: a stop request (SIGTERM) that arrives while the service is still
//! starting — its ingress port already accepting connections, the rest of the start (the
//! background loops, the control channel's key file, the admin page) still under way — is a
//! GRACEFUL stop: the service logs `shutting down`, stops its tasks and exits 0
//! (invariant #9). It is never the system's default for SIGTERM (the process killed on the
//! spot, no shutdown at all).
//!
//! The handlers for SIGINT/SIGTERM are installed by `prro serve` before the service starts
//! (`main.rs`, `shutdown_signal`); the supervisor polls the stop future only once every
//! listener is serving. When the handlers were installed by that first poll, a SIGTERM in
//! between killed the process (CI: `admin_ui_binary.rs` got 200 from the ingress, sent SIGTERM
//! and the service died with no shutdown line in its log).
//!
//! Each round sends SIGTERM the moment the ingress port accepts a TCP connection — the
//! earliest point a client (or a test) can tell the service is up. Rounds:
//! `PRRO_STOP_RACE_ROUNDS` (default 3).
//!
//! Loopback only: the example config, pointed at a closed local port instead of the tax
//! service; one TEST register; no key, no fiscal document.
#![cfg(unix)]

use std::fs::File;
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const EXAMPLE: &str = include_str!("../etc/prro.example.toml");
const CONTROL_ON: &str = "[control]\n# The control channel.";

fn prro(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .current_dir(dir)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

/// A loopback port RESERVED for this test process: bound with `SO_REUSEADDR`, never
/// listening (the reservation of `admin_ui_binary.rs`). A connect to it is refused until the
/// service's own listener is up.
fn free_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    std::mem::forget(socket);
    port
}

/// A migrated folder with one TEST register; the control channel on or off.
fn stand(control: bool) -> (tempfile::TempDir, u16) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("var")).unwrap();
    let ingress = free_port();
    let placeholder = "endpoint = \"https://dps.example.invalid:9443\"";
    for must in ["port = 8080", placeholder, CONTROL_ON] {
        assert!(EXAMPLE.contains(must), "the example config changed: {must}");
    }
    let at = EXAMPLE.find(CONTROL_ON).unwrap();
    let (head, tail) = EXAMPLE.split_at(at);
    let tail = tail.replacen("enabled = true", &format!("enabled = {control}"), 1);
    let text = format!("{head}{tail}")
        .replace("port = 8080", &format!("port = {ingress}"))
        .replace(placeholder, "endpoint = \"http://127.0.0.1:9\"");
    std::fs::write(dir.path().join("prro.toml"), text).unwrap();
    assert!(prro(dir.path(), &["migrate", "--config", "prro.toml"])
        .status
        .success());
    let added = prro(
        dir.path(),
        &[
            "admin",
            "add-fn",
            "--config",
            "prro.toml",
            "--fn",
            "4000000001",
            "--tax-number",
            "12345678",
            "--fiscal-mode",
            "test",
            "--org-name",
            "ТОВ Тест",
            "--point-name",
            "Магазин 1",
            "--org-address",
            "м. Київ",
        ],
    );
    assert!(added.status.success(), "{added:?}");
    (dir, ingress)
}

/// Start `prro serve`, send SIGTERM the moment the ingress port accepts a connection, and
/// wait for the exit: (exit status, the service's log).
fn stop_as_soon_as_it_listens(dir: &Path, ingress: u16, round: u32) -> (ExitStatus, String) {
    let log_path = dir.join(format!("serve-{round}.log"));
    let out = File::create(&log_path).unwrap();
    let err = out.try_clone().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(["serve", "--config", "prro.toml"])
        .current_dir(dir)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .expect("the prro binary must start");
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let addr = format!("127.0.0.1:{ingress}").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(exited) = child.try_wait().unwrap() {
            panic!("serve exited by itself ({exited}):\n{}", log());
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "serve never listened:\n{}",
            log()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let sent = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill");
    assert!(sent.success());
    let deadline = Instant::now() + Duration::from_secs(90);
    let exited = loop {
        if let Some(exited) = child.try_wait().unwrap() {
            break exited;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve did not exit after SIGTERM:\n{}", log());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    (exited, log())
}

fn rounds() -> u32 {
    std::env::var("PRRO_STOP_RACE_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

fn every_early_stop_is_graceful(control: bool) {
    let (dir, ingress) = stand(control);
    let rounds = rounds();
    let mut abrupt = Vec::new();
    for round in 0..rounds {
        let (exited, log) = stop_as_soon_as_it_listens(dir.path(), ingress, round);
        if !(exited.success() && log.contains("shutting down")) {
            abrupt.push(format!("round {round}: {exited}\n{log}"));
        }
    }
    assert!(
        abrupt.is_empty(),
        "{} of {rounds} early SIGTERMs were not a graceful stop:\n{}",
        abrupt.len(),
        abrupt.join("\n---\n")
    );
}

#[test]
fn sigterm_while_starting_with_the_control_channel_is_a_graceful_stop() {
    every_early_stop_is_graceful(true);
}

#[test]
fn sigterm_while_starting_without_the_control_channel_is_a_graceful_stop() {
    every_early_stop_is_graceful(false);
}
