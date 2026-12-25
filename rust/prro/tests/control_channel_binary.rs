//! The REAL binary: `prro admin go-offline` / `go-online` while `prro serve` runs are handed to
//! the service over its control channel (`[control]`, on in the example config) and print the
//! service's answer; with the channel off the command refuses (exit 69) and changes nothing —
//! it never writes the database beside the service; a non-loopback control address refuses the
//! start. The key file is removed when the service stops.
//!
//! Loopback only: the example config, pointed at a closed local port instead of the tax
//! service; one TEST register; no key, no fiscal document.
#![cfg(unix)]

use std::fs::File;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

const EXAMPLE: &str = include_str!("../etc/prro.example.toml");
const FN: &str = "4000000001";
const CONTROL_ON: &str = "[control]";

fn prro(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .current_dir(dir)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A migrated folder with one TEST register; `[control]` as given.
fn stand(control_enabled: bool, control_listen: &str) -> (tempfile::TempDir, u16) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("var")).unwrap();
    let ingress = free_port();
    let placeholder = "endpoint = \"https://dps.example.invalid:9443\"";
    let control_block = "[control]\n";
    for must in ["port = 8080", placeholder, control_block] {
        assert!(EXAMPLE.contains(must), "the example config changed: {must}");
    }
    let at = EXAMPLE.find(CONTROL_ON).unwrap();
    let (head, tail) = EXAMPLE.split_at(at);
    let tail = tail
        .replacen("enabled = true", &format!("enabled = {control_enabled}"), 1)
        .replacen(
            "listen = \"127.0.0.1:0\"",
            &format!("listen = \"{control_listen}\""),
            1,
        );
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

    /// Wait until the ingress answers (the service is up). Its `503 GATEWAY_STARTING` is the
    /// answer of a service still starting, not up yet.
    fn wait_up(&mut self, port: u16) {
        let url = format!("http://127.0.0.1:{port}/v1/status/{FN}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(exited) = self.child.try_wait().unwrap() {
                panic!("serve exited by itself ({exited}):\n{}", self.log());
            }
            match ureq::get(&url).timeout(Duration::from_secs(2)).call() {
                Ok(_) => return,
                Err(ureq::Error::Status(code, r)) => {
                    let body = r.into_string().unwrap_or_default();
                    let starting = code == 503
                        && serde_json::from_str::<serde_json::Value>(&body).is_ok_and(|v| {
                            v["error_code"] == prro_ingress_contract::GATEWAY_STARTING
                        });
                    if !starting {
                        return;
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

    /// Wait until `path` exists. The service binds its ingress BEFORE the control channel
    /// publishes its key file, so an answering ingress does not yet mean the key file is there.
    fn wait_for_file(&mut self, path: &Path, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.exists() {
            if let Some(exited) = self.child.try_wait().unwrap() {
                panic!("serve exited by itself ({exited}):\n{}", self.log());
            }
            assert!(Instant::now() < deadline, "{what}:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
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

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The register's mode, read with the service stopped.
fn mode_now(dir: &Path) -> String {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let pool = prro::db::open_pool(&dir.join("var/prro.sqlite3"))
            .await
            .expect("open");
        let m: String = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        m
    })
}

/// Offline codes as the tax service issues them, written with the service stopped: the
/// operator's go-offline needs one (an offline session cannot begin without it).
fn seed_codes(dir: &Path) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let pool = prro::db::open_pool(&dir.join("var/prro.sqlite3"))
            .await
            .expect("open");
        let codes: Vec<String> = (0..3).map(|i| format!("CC-CODE-{i}")).collect();
        prro::admin::seed_dps_offline_codes(&pool, FN, &codes)
            .await
            .expect("seed codes");
        pool.close().await;
    })
}

#[test]
fn ledger_commands_go_through_the_running_service() {
    let (dir, ingress) = stand(true, "127.0.0.1:0");
    seed_codes(dir.path());
    let mut s = Serving::start(dir.path());
    s.wait_up(ingress);
    let key_file = dir.path().join("var/prro.sqlite3.control");
    s.wait_for_file(&key_file, "the key file is written at start");

    let off = prro(
        dir.path(),
        &[
            "admin",
            "go-offline",
            "--config",
            "prro.toml",
            "--fn",
            FN,
            "--reason",
            "drill",
        ],
    );
    let (out, err) = text(&off);
    assert!(off.status.success(), "{out}\n{err}\n{}", s.log());
    assert!(
        out.contains(&format!("ADMIN_GO_OFFLINE OK fiscal_number={FN}")),
        "{out}"
    );
    let on = prro(
        dir.path(),
        &[
            "admin",
            "go-online",
            "--config",
            "prro.toml",
            "--fn",
            FN,
            "--reason",
            "drill over",
        ],
    );
    let (out, err) = text(&on);
    assert!(on.status.success(), "{out}\n{err}");
    assert_eq!(out.trim(), format!("ADMIN_GO_ONLINE OK fiscal_number={FN}"));
    // A refusal comes back the same way, with the command's exit code.
    let again = prro(
        dir.path(),
        &[
            "admin",
            "go-online",
            "--config",
            "prro.toml",
            "--fn",
            FN,
            "--reason",
            "twice",
        ],
    );
    assert_eq!(again.status.code(), Some(64), "{:?}", text(&again));
    assert!(text(&again).1.starts_with("prro admin go-online: "));

    assert!(s.stop().success(), "graceful stop:\n{}", s.log());
    assert!(
        !key_file.exists(),
        "the key file is removed on a clean stop"
    );
    assert_eq!(mode_now(dir.path()), "GOING_ONLINE");
}

#[test]
fn with_the_channel_off_a_ledger_command_refuses_and_changes_nothing() {
    let (dir, ingress) = stand(false, "127.0.0.1:0");
    seed_codes(dir.path());
    let mut s = Serving::start(dir.path());
    s.wait_up(ingress);
    let off = prro(
        dir.path(),
        &[
            "admin",
            "go-offline",
            "--config",
            "prro.toml",
            "--fn",
            FN,
            "--reason",
            "drill",
        ],
    );
    assert_eq!(off.status.code(), Some(69), "{:?}", text(&off));
    assert!(
        text(&off)
            .1
            .contains("control channel could not be reached"),
        "{:?}",
        text(&off)
    );
    assert!(s.stop().success());
    assert_eq!(mode_now(dir.path()), "ONLINE", "nothing changed");
    // Stopped: the command runs by itself, as before.
    let off = prro(
        dir.path(),
        &[
            "admin",
            "go-offline",
            "--config",
            "prro.toml",
            "--fn",
            FN,
            "--reason",
            "drill",
        ],
    );
    assert!(off.status.success(), "{:?}", text(&off));
    assert_eq!(mode_now(dir.path()), "OFFLINE");
}

#[test]
fn a_non_loopback_control_address_refuses_the_start() {
    let (dir, _) = stand(true, "0.0.0.0:0");
    let mut s = Serving::start(dir.path());
    let exited = s.wait_for_exit();
    assert!(!exited.success(), "must refuse to start:\n{}", s.log());
    assert!(s.log().contains("not a loopback address"), "{}", s.log());
}
