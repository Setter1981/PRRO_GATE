//! The REAL `prro` binary serving: it comes up, answers over HTTP, stops gracefully when
//! asked, and comes up again after its process was killed.
//!
//! Before this file nothing on Linux ran `prro serve` from the compiled binary: the serving
//! entry point in `main.rs` could be replaced by "return at once" and the suite stayed green
//! (the Windows smoke runs it, but only on Windows and only with a hard stop). The service
//! on Windows runs the same entry point; this is its Linux twin.
//!
//! Loopback only: the example config, pointed at a closed local port instead of the tax
//! service; one TEST register; no key, no fiscal document.
#![cfg(unix)]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const FN: &str = "4000000001";
const EXAMPLE: &str = include_str!("../etc/prro.example.toml");

fn prro(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .current_dir(dir)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

/// A loopback port reserved for the rest of this test process.
///
/// The service binds the port itself, from the config, well after this returns — and binds it
/// AGAIN after its process was killed. Picking a port with a listener and dropping it left a
/// window in which another test could take it; the restarted service then failed `RS-2 ingress
/// bind …: Address already in use` (CI, 2026-12-11). The reservation is a socket bound with
/// `SO_REUSEADDR` and never listening: the kernel hands the port to no other port-0 bind, while
/// the service's own bind (also `SO_REUSEADDR`, `supervisor.rs` RS-2) and `listen` still
/// succeed on it, before and after the kill. A `tokio::net::TcpSocket` is a plain OS socket
/// until it listens or connects: no runtime is needed.
fn reserved_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    // Held, not listening, until the test process exits.
    std::mem::forget(socket);
    port
}

/// A folder with the example config on a reserved loopback port, migrated, with one register.
fn stand() -> (tempfile::TempDir, u16) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("var")).unwrap();
    let port = reserved_port();
    let placeholder = "endpoint = \"https://dps.example.invalid:9443\"";
    assert!(
        EXAMPLE.contains("port = 8080"),
        "the example config changed"
    );
    assert!(EXAMPLE.contains(placeholder), "the example config changed");
    let text = EXAMPLE
        .replace("port = 8080", &format!("port = {port}"))
        // A TEST register works with the demo server or a local address only; a closed
        // local port is unreachable but of the right kind.
        .replace(placeholder, "endpoint = \"http://127.0.0.1:9\"");
    std::fs::write(dir.path().join("prro.toml"), text).unwrap();

    let migrated = prro(dir.path(), &["migrate", "--config", "prro.toml"]);
    assert!(migrated.status.success(), "{migrated:?}");
    let added = prro(
        dir.path(),
        &[
            "admin",
            "add-fn",
            "--config",
            "prro.toml",
            "--fn",
            FN,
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
    (dir, port)
}

/// A running `prro serve`; ended for certain when dropped.
struct Serving {
    child: Child,
    log: PathBuf,
}

impl Serving {
    fn start(dir: &Path, log_name: &str) -> Self {
        let log = dir.join(log_name);
        let out = File::create(&log).unwrap();
        let err = out.try_clone().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_prro"))
            .args(["serve", "--config", "prro.toml"])
            .current_dir(dir)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("the prro binary must start");
        Serving { child, log }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .expect("kill");
        assert!(sent.success(), "kill {signal}");
    }

    /// The register's status, once the gateway answers.
    fn status(&mut self, port: u16) -> serde_json::Value {
        let url = format!("http://127.0.0.1:{port}/v1/status/{FN}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(exited) = self.child.try_wait().unwrap() {
                panic!("serve exited by itself ({exited}):\n{}", self.log());
            }
            let answer = ureq::get(&url).timeout(Duration::from_secs(2)).call();
            if let Ok(response) = answer {
                let body = response.into_string().expect("body");
                return serde_json::from_str(&body).expect("the status is JSON");
            }
            assert!(
                Instant::now() < deadline,
                "serve never answered:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(exited) = self.child.try_wait().unwrap() {
                return exited;
            }
            assert!(
                Instant::now() < deadline,
                "serve did not exit:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn answers(port: u16) -> bool {
    ureq::get(&format!("http://127.0.0.1:{port}/v1/status/{FN}"))
        .timeout(Duration::from_secs(2))
        .call()
        .is_ok()
}

#[test]
fn the_binary_serves_and_stops_gracefully_when_asked() {
    let (dir, port) = stand();
    let mut serving = Serving::start(dir.path(), "serve.log");

    let status = serving.status(port);
    assert_eq!(status["fiscal_number"], FN);
    assert_eq!(status["node_mode"], "ONLINE");
    assert_eq!(status["shift_state"], "CLOSED");
    assert!(status["attention"].is_array(), "{status}");

    serving.signal("-TERM");
    let exited = serving.wait_for_exit();

    assert_eq!(
        exited.code(),
        Some(0),
        "a graceful stop:\n{}",
        serving.log()
    );
    assert!(serving.log().contains("shutting down"), "{}", serving.log());
    assert!(!answers(port), "nothing listens after the stop");
    // The database is free again.
    let migrated = prro(dir.path(), &["migrate", "--config", "prro.toml"]);
    assert!(migrated.status.success(), "{migrated:?}");
}

#[test]
fn a_second_copy_does_not_start_beside_a_serving_one() {
    let (dir, port) = stand();
    let mut serving = Serving::start(dir.path(), "serve.log");
    serving.status(port);

    let second = prro(dir.path(), &["serve", "--config", "prro.toml"]);

    assert!(!second.status.success(), "{second:?}");
    assert!(answers(port), "the first copy is still serving");
}

#[test]
fn after_its_process_was_killed_the_gateway_comes_up_again() {
    let (dir, port) = stand();
    let mut first = Serving::start(dir.path(), "first.log");
    first.status(port);

    first.signal("-KILL");
    let exited = first.wait_for_exit();
    assert_eq!(exited.code(), None, "killed, not exited: {exited}");

    let mut second = Serving::start(dir.path(), "second.log");
    let status = second.status(port);
    assert_eq!(status["fiscal_number"], FN);
    assert_eq!(status["node_mode"], "ONLINE");

    second.signal("-TERM");
    assert_eq!(second.wait_for_exit().code(), Some(0), "{}", second.log());
}
