//! The REAL `prro serve` and the admin page: with `[admin_ui] enabled = true` on loopback
//! the page answers and stops with the service; disabled, nothing listens on its port; on a
//! non-loopback address the service refuses to start.
//!
//! Loopback only: the example config, pointed at a closed local port instead of the tax
//! service; one TEST register; no key, no fiscal document.
#![cfg(unix)]

use std::fs::File;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const EXAMPLE: &str = include_str!("../etc/prro.example.toml");
const ADMIN_LISTEN: &str = "listen = \"127.0.0.1:8443\"";

fn prro(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .current_dir(dir)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

/// A loopback port for one of the service's listeners (ingress or the admin page), RESERVED for
/// the rest of this test process (nextest runs each test in its own process) — the same
/// reservation as `hot_add_end_to_end.rs`.
///
/// The service binds the port itself, from the config, well after this returns. Picking a port
/// with a listener and dropping it left a window in which another process on the machine could
/// take it (CI once saw `/login` answer 200 and `/` answer 404 right after — not this
/// service). The reservation is a socket bound with `SO_REUSEADDR` and never listening: the
/// kernel hands the port to no other bind, while the service's own bind (also `SO_REUSEADDR`:
/// the admin page's `admin_ui::bind_if_enabled`, the ingress listener's `supervisor.rs` RS-2) and
/// `listen` still succeed on it; with nothing listening a connect is refused, so `listening`
/// still tells a bound port from a reserved one. A `tokio::net::TcpSocket` is a plain OS
/// socket until it listens or connects: no runtime is needed.
fn free_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    // Held, not listening, until the test process exits.
    std::mem::forget(socket);
    port
}

/// A migrated folder with one TEST register; the admin page `enabled` on `admin_listen`.
fn stand(enabled: bool, admin_listen: &str) -> (tempfile::TempDir, u16) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("var")).unwrap();
    let ingress = free_port();
    let placeholder = "endpoint = \"https://dps.example.invalid:9443\"";
    for must in ["port = 8080", placeholder, ADMIN_LISTEN, "[admin_ui]\n"] {
        assert!(EXAMPLE.contains(must), "the example config changed: {must}");
    }
    let admin_section = EXAMPLE.find("[admin_ui]").unwrap();
    let (head, tail) = EXAMPLE.split_at(admin_section);
    let tail = tail
        .replacen("enabled = false", &format!("enabled = {enabled}"), 1)
        .replacen(ADMIN_LISTEN, &format!("listen = \"{admin_listen}\""), 1);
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

struct Serving {
    child: Child,
    log: PathBuf,
}

impl Serving {
    fn start(dir: &Path) -> Self {
        let log = dir.join("serve.log");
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

    /// `GET http://127.0.0.1:{port}{path}` once the service answers there: (status, body). The
    /// ingress answers `503 GATEWAY_STARTING` until the service serves — not its answer yet.
    fn get(&mut self, port: u16, path: &str) -> (u16, String) {
        let url = format!("http://127.0.0.1:{port}{path}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(exited) = self.child.try_wait().unwrap() {
                panic!("serve exited by itself ({exited}):\n{}", self.log());
            }
            match ureq::get(&url).timeout(Duration::from_secs(2)).call() {
                Ok(r) => return (r.status(), r.into_string().unwrap()),
                Err(ureq::Error::Status(code, r)) => {
                    let body = r.into_string().unwrap();
                    if !starting(code, &body) {
                        return (code, body);
                    }
                }
                Err(_) => {}
            }
            assert!(
                Instant::now() < deadline,
                "serve never answered:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&mut self) -> ExitStatus {
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill");
        assert!(sent.success());
        self.wait_for_exit()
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
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The ingress's answer while the service is still starting (`prro_ingress_contract`).
fn starting(code: u16, body: &str) -> bool {
    code == 503
        && serde_json::from_str::<serde_json::Value>(body)
            .is_ok_and(|v| v["error_code"] == prro_ingress_contract::GATEWAY_STARTING)
}

fn listening(port: u16) -> bool {
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(300),
    )
    .is_ok()
}

#[test]
fn enabled_on_loopback_the_page_answers_and_stops_with_the_service() {
    let admin = free_port();
    let (dir, _) = stand(true, &format!("127.0.0.1:{admin}"));
    let mut s = Serving::start(dir.path());
    let (status, body) = s.get(admin, "/login");
    assert_eq!(status, 200, "{body}\nserve log:\n{}", s.log());
    assert!(
        body.contains("PIN адміністратора"),
        "{body}\nserve log:\n{}",
        s.log()
    );
    // Not signed in: the overview sends to the sign-in page (ureq follows the redirect).
    let (status, body) = s.get(admin, "/");
    assert_eq!(status, 200, "{body}\nserve log:\n{}", s.log());
    assert!(
        body.contains("PIN адміністратора"),
        "{body}\nserve log:\n{}",
        s.log()
    );
    assert!(s.stop().success(), "graceful stop:\n{}", s.log());
    assert!(
        !listening(admin),
        "nothing listens on the admin port after the stop\nserve log:\n{}",
        s.log()
    );
}

#[test]
fn disabled_nothing_listens_on_the_admin_port() {
    let admin = free_port();
    let (dir, ingress) = stand(false, &format!("127.0.0.1:{admin}"));
    let mut s = Serving::start(dir.path());
    // The service is up (its ingress answers) ...
    let (status, body) = s.get(ingress, "/v1/status/4000000001");
    assert_eq!(status, 200, "{body}\nserve log:\n{}", s.log());
    // ... and the admin page is not.
    assert!(
        !listening(admin),
        "the admin page must not be bound when disabled\nserve log:\n{}",
        s.log()
    );
    assert!(s.stop().success(), "graceful stop:\n{}", s.log());
}

#[test]
fn a_non_loopback_admin_address_refuses_the_start() {
    let (dir, _) = stand(true, "0.0.0.0:0");
    let mut s = Serving::start(dir.path());
    let exited = s.wait_for_exit();
    assert!(!exited.success(), "must refuse to start:\n{}", s.log());
    assert!(s.log().contains("not a loopback address"), "{}", s.log());
}
