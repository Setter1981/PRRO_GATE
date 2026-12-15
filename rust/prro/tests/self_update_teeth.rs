//! Self-update U1 — what the running service tells the update, pinned through behaviour:
//! the update's probe counts an operator action for exactly as long as it runs (so no update
//! is installed under one, and one that has ended holds nothing up); `prro admin update …`
//! tells an answer lost on the way back ("may have been done") from a service it could not
//! reach ("nothing was done"); a start that finds the database held refuses at once (only a
//! start that awaits an update's confirmation waits for the lock). Mutation-gate teeth for
//! #486. Loopback only; nothing goes to the tax service.

mod admin_ui_common;
mod operator_actions_common;

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use operator_actions_common::{stand, Service, FN};
use prro::operator_actions::{Entry, OperatorAction};
use prro::runtime::control;
use prro::update::controller::{run_command, QuietProbe, ServiceProbe, UpdateRequest};
use prro::update::decision::{decide, Busy, Decision};
use prro::update::serve::{serve_gateway, ServeOptions};
use prro::update::{Trust, Urgency};

/// An operator action is counted by the update's probe from its start to its end: while it
/// waits for the register's write lease (held here) an urgent release waits for it; once it
/// has ended, nothing is counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_update_probe_counts_an_operator_action_while_it_runs() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;
    let probe = ServiceProbe::new(&service.app, &service.runner);
    assert_eq!(probe.snapshot().await.unwrap().operator_actions_running, 0);

    let held = service.app.acquire_fn_gate(FN).await;
    let runner = Arc::clone(&service.runner);
    let action = tokio::spawn(async move {
        runner
            .run_in_service(
                OperatorAction::ResetStopMode {
                    fiscal_number: FN.into(),
                    reason: "test".into(),
                },
                Entry::ControlChannel,
            )
            .await
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let during = loop {
        let s = probe.snapshot().await.unwrap();
        if s.operator_actions_running > 0 {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "the running action is not counted"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(during.operator_actions_running, 1);
    assert_eq!(
        decide(Urgency::Urgent, &during),
        Decision::WaitForQuiet(vec![Busy::OperatorActions(1)])
    );

    drop(held);
    let _ = action.await.unwrap();
    let after = probe.snapshot().await.unwrap();
    assert_eq!(
        after.operator_actions_running, 0,
        "an ended action still counted"
    );
    assert_eq!(decide(Urgency::Urgent, &after), Decision::InstallNow);
    service.stop().await;
}

/// A local server that reads one whole HTTP request, then closes the connection without an
/// answer. Returns its address and the request it read.
fn silent_server() -> (SocketAddr, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
            if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                if got.len() >= end + 4 + len {
                    break;
                }
            }
        }
        let _ = stream.flush();
        String::from_utf8_lossy(&got).into_owned()
    });
    (addr, handle)
}

/// The service runs (its mark held) and its key file names `addr`.
fn point_the_key_file_at(stand: &operator_actions_common::Stand, addr: SocketAddr) {
    std::fs::write(
        control::key_file_path(&stand.cfg.database.db_path),
        format!(
            r#"{{"listen":"{addr}","key":"{}","pid":1}}"#,
            "ab".repeat(32)
        ),
    )
    .unwrap();
}

/// `prro admin update install` whose request reached the service but whose answer was lost:
/// exit 75, "the service may have done it" — never 69 ("nothing was done"). A service it could
/// not reach at all: exit 69, nothing claimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_command_whose_answer_is_lost_may_have_been_done() {
    let stand = stand(false).await;
    let service = Service::start(&stand, false).await;

    let (addr, server) = silent_server();
    point_the_key_file_at(&stand, addr);
    let report = run_command(&stand.config_path, UpdateRequest::Install).await;
    let seen = server.join().unwrap();
    assert!(
        seen.starts_with(&format!("POST {} ", control::UPDATE_PATH)),
        "{seen}"
    );
    assert_eq!(report.exit_code, 75, "{report:?}");
    assert!(
        report.stderr[0].contains("The service may have done it"),
        "{report:?}"
    );

    // Nothing listens there any more: the request never reached a service.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    point_the_key_file_at(&stand, closed);
    let report = run_command(&stand.config_path, UpdateRequest::Install).await;
    assert_eq!(report.exit_code, 69, "{report:?}");
    assert!(!report.stderr[0].contains("may have done it"), "{report:?}");
    service.stop().await;
}

/// A start that awaits no confirmation and cannot boot (its database is damaged) fails with
/// the boot's error — it is not handed over to a fresh process (that is only for a NEW
/// program's failed start, one attempt of its confirmation): a hand-over here would start the
/// same failing program again and again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_cannot_boot_fails_and_is_not_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("prro.toml");
    std::fs::write(
        &config_path,
        operator_actions_common::config_toml(dir.path(), false),
    )
    .unwrap();
    std::fs::write(dir.path().join("main.db"), vec![0x5Au8; 8192]).unwrap();
    let options = ServeOptions {
        exe: dir.path().join("bin").join("prro"),
        trust: Trust::production(),
        start_lock_wait: Duration::from_secs(2),
    };
    let served = tokio::time::timeout(
        Duration::from_secs(30),
        serve_gateway(&config_path, std::future::pending::<()>(), options),
    )
    .await
    .expect("the start ends");
    match served {
        Err((code, message)) => {
            assert!(message.contains("boot failed"), "{message}");
            assert_ne!(code, 0);
        }
        Ok(after) => panic!("a failed boot was answered with {after:?}"),
    }
}

/// A start that finds the database held by another process refuses at once, as it always
/// did — only a start that awaits an update's confirmation (none here: no state file beside
/// the program) waits for the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_finds_the_database_held_refuses_at_once() {
    let stand = stand(false).await;
    let held = prro::runtime::singleton::acquire_without_update_gate(&stand.cfg.database.db_path)
        .expect("the lock, held by another process");
    let options = ServeOptions {
        exe: stand.dir.path().join("bin").join("prro"),
        trust: Trust::production(),
        // A start that waited would wait this long.
        start_lock_wait: Duration::from_secs(20),
    };
    let started = Instant::now();
    let served = tokio::time::timeout(
        Duration::from_secs(10),
        serve_gateway(&stand.config_path, std::future::pending::<()>(), options),
    )
    .await
    .expect("refused at once, not after waiting for the lock");
    match served {
        Err((_, message)) => assert!(
            message.contains("boot failed") && message.contains("singleton lock"),
            "{message}"
        ),
        Ok(_) => panic!("served over a held database"),
    }
    assert!(started.elapsed() < Duration::from_secs(10));
    drop(held);
}

/// The patient lock waits for its holder: a lock released well inside the wait is taken, not
/// refused on the first busy answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_patient_lock_is_taken_once_its_holder_lets_go() {
    let stand = stand(false).await;
    let db_path = stand.cfg.database.db_path.clone();
    let held = prro::runtime::singleton::acquire_without_update_gate(&db_path)
        .expect("the lock, held by another process");
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        drop(held);
    });
    let taken = tokio::time::timeout(
        Duration::from_secs(30),
        prro::update::apply::lock_patiently(&db_path, Duration::from_secs(20)),
    )
    .await
    .expect("the wait ends");
    release.await.unwrap();
    assert!(
        taken.is_ok(),
        "a lock released inside the wait was refused: {:?}",
        taken.err()
    );
}

/// The patient lock gives up when its wait has run out: a lock held throughout is refused
/// soon after the wait, not waited for without end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_patient_lock_gives_up_when_its_wait_has_run_out() {
    let stand = stand(false).await;
    let db_path = stand.cfg.database.db_path.clone();
    let held = prro::runtime::singleton::acquire_without_update_gate(&db_path)
        .expect("the lock, held by another process");
    let started = Instant::now();
    let refused = tokio::time::timeout(
        Duration::from_secs(15),
        prro::update::apply::lock_patiently(&db_path, Duration::from_millis(700)),
    )
    .await
    .expect("a held lock is refused once the wait has run out, not waited for without end");
    assert!(refused.is_err(), "a held lock was taken");
    assert!(
        started.elapsed() >= Duration::from_millis(700),
        "refused before the wait ran out: {:?}",
        started.elapsed()
    );
    drop(held);
}

/// The serving process makes the database's parent directory before it binds or migrates
/// (`serve_gateway`: `db.parent().filter(|p| !p.as_os_str().is_empty())` → `create_dir_all`).
/// When a REAL (non-empty) parent cannot be made — here a regular file sits where the
/// directory would be — that is reported as its own failure, "creating db parent dir …"
/// (exit 70), before the process lock is even reached. Without that step the same
/// un-makeable directory surfaces later and differently, as the lock's own "creating lock
/// dir …" boot failure; this pins the earlier, clearer diagnostic. (Teeth for the `!` at
/// `update::serve` line 128: dropping it skips the create for a real parent, so this error
/// is never produced.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_db_parent_that_cannot_be_made_is_reported_before_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    // A regular file occupies the path the db's parent directory would need.
    let occupied = dir.path().join("occupied");
    std::fs::write(&occupied, b"not a directory").unwrap();
    let config_path = dir.path().join("prro.toml");
    // db_path = <occupied>/main.db, so its parent is the file above and cannot be made.
    std::fs::write(
        &config_path,
        operator_actions_common::config_toml(&occupied, false),
    )
    .unwrap();
    let options = ServeOptions {
        exe: dir.path().join("bin").join("prro"),
        trust: Trust::production(),
        start_lock_wait: Duration::from_secs(2),
    };
    let served = tokio::time::timeout(
        Duration::from_secs(30),
        serve_gateway(&config_path, std::future::pending::<()>(), options),
    )
    .await
    .expect("the start ends");
    match served {
        Err((code, message)) => {
            assert_eq!(code, 70, "{message}");
            assert!(
                message.contains("creating db parent dir"),
                "a db parent that could not be made was not reported as such: {message}"
            );
        }
        Ok(after) => panic!("a db whose parent cannot be made was answered with {after:?}"),
    }
}
