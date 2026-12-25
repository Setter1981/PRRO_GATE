//! Self-update U1, review round 2 — the REAL command line while an update is not finished.
//!
//! * R2-1 (a): every command that takes the database to CHANGE it is refused while the
//!   update state of the program running it is `awaiting_confirmation`, `rolling_back` or
//!   `rollback_refused` (a rollback would silently undo what it changed); `doctor` and
//!   `admin update status` stay available.
//! * R2-2: `admin update resolve --retry | --confirm` — the way out of a refused rollback.
//! * The previous program refuses a ledger the new one migrated forward (sqlx: an applied
//!   migration it does not know).
//! * R2-3: a serving gateway whose update source stalls stops within seconds.
//!
//! The program is a COPY of this build's gateway in a temporary folder: its update state file
//! sits beside the copy, never beside the shared build output. Unix only.

#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const FN: &str = "4000000001";
const REFUSAL: &str = "an update of this program is not finished";

struct Kit {
    _dir: tempfile::TempDir,
    prro: PathBuf,
    cfg: PathBuf,
    db: PathBuf,
}

fn run(k: &Kit, args: &[&str]) -> Output {
    Command::new(&k.prro)
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("the program starts")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// A copy of the gateway, a config, migrated databases and one register.
fn kit(extra_config: &str, register: bool) -> Kit {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let prro = bin.join("prro");
    std::fs::copy(env!("CARGO_BIN_EXE_prro"), &prro).unwrap();
    let var = dir.path().join("var");
    std::fs::create_dir_all(&var).unwrap();
    let db = var.join("main.db");
    let cfg = dir.path().join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n{extra_config}",
            db.display(),
            var.join("secure.db").display()
        ),
    )
    .unwrap();
    let k = Kit {
        _dir: dir,
        prro,
        cfg,
        db,
    };
    let c = k.cfg.to_str().unwrap().to_string();
    let m = run(&k, &["migrate", "--config", &c]);
    assert!(m.status.success(), "migrate: {}", text(&m));
    if !register {
        return k;
    }
    let a = run(
        &k,
        &[
            "admin",
            "add-fn",
            "--config",
            &c,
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
            "--no-offline",
        ],
    );
    assert!(a.status.success(), "add-fn: {}", text(&a));
    k
}

fn set_state(k: &Kit, phase: &str, attempts: u32) {
    let st = serde_json::json!({
        "schema_version": 1, "phase": phase, "from_version": "0.0.1",
        "to_version": prro::update::RUNNING_VERSION, "urgency": "urgent",
        "package": null, "package_sha256": null, "issued_at": null,
        "backup_main": null, "backup_secure": null,
        "db_path": k.db, "secure_db_path": k.db.with_file_name("secure.db"),
        "attempts": attempts, "db_restored": false, "last_result": null, "updated_at": "",
    });
    std::fs::write(
        prro::update::state::state_file_for(&k.prro),
        serde_json::to_vec_pretty(&st).unwrap(),
    )
    .unwrap();
}

fn phase(k: &Kit) -> (String, u32) {
    let st = prro::update::state::load(&prro::update::state::state_file_for(&k.prro))
        .unwrap()
        .unwrap();
    (st.phase.as_str().to_string(), st.attempts)
}

#[test]
fn writing_commands_are_refused_while_an_update_is_not_finished() {
    let k = kit("", true);
    let c = k.cfg.to_str().unwrap().to_string();
    let writing: Vec<(&str, Vec<&str>)> = vec![
        ("migrate", vec!["migrate", "--config", &c]),
        (
            "add-fn (settings)",
            vec![
                "admin",
                "add-fn",
                "--config",
                &c,
                "--fn",
                "4000000002",
                "--tax-number",
                "12345678",
                "--fiscal-mode",
                "test",
                "--no-offline",
            ],
        ),
        (
            "go-offline (ledger)",
            vec![
                "admin",
                "go-offline",
                "--config",
                &c,
                "--fn",
                FN,
                "--reason",
                "test",
            ],
        ),
        (
            "reset-stop-mode (ledger)",
            vec![
                "admin",
                "reset-stop-mode",
                "--config",
                &c,
                "--fiscal-number",
                FN,
                "--reason",
                "test",
            ],
        ),
    ];
    for state in ["awaiting_confirmation", "rolling_back", "rollback_refused"] {
        set_state(&k, state, 1);
        for (what, args) in &writing {
            let o = run(&k, args);
            assert!(!o.status.success(), "{state}: {what} must be refused");
            assert!(text(&o).contains(REFUSAL), "{state}: {what}: {}", text(&o));
        }
        // Diagnostics and the update's own status stay available.
        let d = run(&k, &["doctor", "--config", &c]);
        assert!(!text(&d).contains(REFUSAL), "{state}: doctor: {}", text(&d));
        let s = run(&k, &["admin", "update", "status", "--config", &c]);
        assert!(s.status.success(), "{state}: status: {}", text(&s));
        assert!(
            String::from_utf8_lossy(&s.stdout).contains(&format!("state={state}")),
            "{state}: {}",
            text(&s)
        );
    }
    // Finished (confirmed): the commands work again.
    set_state(&k, "confirmed", 1);
    let o = run(&k, &["migrate", "--config", &c]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run(
        &k,
        &[
            "admin",
            "go-offline",
            "--config",
            &c,
            "--fn",
            FN,
            "--reason",
            "test",
        ],
    );
    assert!(!text(&o).contains(REFUSAL), "{}", text(&o));
}

#[test]
fn resolve_is_the_way_out_of_a_refused_rollback() {
    let k = kit("", true);
    let c = k.cfg.to_str().unwrap().to_string();
    // Nothing to resolve without a state, nor in a phase it does not apply to.
    let o = run(
        &k,
        &["admin", "update", "resolve", "--config", &c, "--confirm"],
    );
    assert!(!o.status.success(), "{}", text(&o));
    set_state(&k, "awaiting_confirmation", 1);
    for flag in ["--confirm", "--retry"] {
        let o = run(&k, &["admin", "update", "resolve", "--config", &c, flag]);
        assert!(
            !o.status.success(),
            "{flag} over a live confirmation: {}",
            text(&o)
        );
        assert_eq!(
            phase(&k),
            ("awaiting_confirmation".into(), 1),
            "nothing changed"
        );
    }
    // --retry over an exhausted confirmation: tried again from scratch.
    set_state(&k, "awaiting_confirmation", 3);
    let o = run(
        &k,
        &["admin", "update", "resolve", "--config", &c, "--retry"],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(phase(&k), ("awaiting_confirmation".into(), 0));
    // A refused rollback: --retry tries the program in place again …
    set_state(&k, "rollback_refused", 3);
    let o = run(
        &k,
        &["admin", "update", "resolve", "--config", &c, "--retry"],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(phase(&k), ("awaiting_confirmation".into(), 0));
    // … or --confirm declares it good; the commands work again.
    set_state(&k, "rollback_refused", 3);
    let o = run(
        &k,
        &["admin", "update", "resolve", "--config", &c, "--confirm"],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(phase(&k).0, "confirmed");
    let o = run(&k, &["migrate", "--config", &c]);
    assert!(o.status.success(), "{}", text(&o));
    // Both audited CRITICAL.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let n: i64 = rt.block_on(async {
        let pool = prro::db::open_pool_no_migrate(&k.db).await.unwrap();
        let n = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'UPDATE_RESOLVED' \
             AND severity = 'CRITICAL'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        n
    });
    assert_eq!(n, 3);
}

/// The resolution is named as the operator typed it — in the answer the command prints, in
/// its refusal, and in its CRITICAL audit row.
#[test]
fn resolve_names_the_resolution_in_its_answer_refusal_and_audit_row() {
    let k = kit("", true);
    let c = k.cfg.to_str().unwrap().to_string();
    let v = prro::update::RUNNING_VERSION;
    set_state(&k, "confirmed", 1);
    for word in ["retry", "confirm"] {
        let flag = format!("--{word}");
        let o = run(&k, &["admin", "update", "resolve", "--config", &c, &flag]);
        assert!(!o.status.success(), "{}", text(&o));
        assert!(
            text(&o).contains(&format!("`resolve --{word}` applies to a refused rollback")),
            "{}",
            text(&o)
        );
    }
    for (word, to) in [("retry", "awaiting_confirmation"), ("confirm", "confirmed")] {
        set_state(&k, "rollback_refused", 3);
        let flag = format!("--{word}");
        let o = run(&k, &["admin", "update", "resolve", "--config", &c, &flag]);
        assert!(o.status.success(), "{}", text(&o));
        let answer = format!("UPDATE_RESOLVED {word} rollback_refused -> {to} ({v})");
        assert!(
            String::from_utf8_lossy(&o.stdout).contains(&answer),
            "{answer:?} not in: {}",
            text(&o)
        );
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let audited: Vec<String> = rt.block_on(async {
        let pool = prro::db::open_pool_no_migrate(&k.db).await.unwrap();
        let rows = sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.resolution') FROM audit_log \
             WHERE event_type = 'UPDATE_RESOLVED' ORDER BY audit_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    });
    assert_eq!(audited, ["retry", "confirm"]);
}

/// FACT (sqlx, no `ignore_missing` anywhere): a program refuses a database that holds a
/// migration it does not know — the previous program cannot run on a ledger the new one
/// migrated forward.
#[test]
fn the_previous_program_refuses_a_ledger_migrated_forward() {
    let k = kit("", true);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let pool = prro::db::open_pool_no_migrate(&k.db).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (999999, 'from a newer program', 1, X'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    });
    let c = k.cfg.to_str().unwrap().to_string();
    let o = run(&k, &["migrate", "--config", &c]);
    assert!(!o.status.success());
    assert!(text(&o).contains("999999"), "{}", text(&o));
}

/// R2-3, at the process level: a serving gateway whose update source stalls stops within
/// seconds of the stop signal — a check in progress (here the operator's) does not hold it.
#[test]
fn a_stalled_update_source_does_not_hold_the_process_at_its_stop() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for s in listener.incoming().flatten() {
            held.push(s); // accepted, never answered
        }
    });
    let k = kit(
        &format!(
        "\n[supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"http://127.0.0.1:9\"\n\n\
         [updates]\nenabled = true\nmanifest_url = \"http://{addr}/rel/manifest.json\"\n"
    ),
        false,
    );
    let c = k.cfg.to_str().unwrap().to_string();
    let mut serving = Command::new(&k.prro)
        .args(["serve", "--config", &c])
        .env("RUST_LOG", "error")
        // A key, so the check goes to the network (test builds only).
        .env("PRRO_TEST_RELEASE_PUBLIC_KEY", "11".repeat(32))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let key_file = prro::runtime::control::key_file_path(&k.db);
    let up = Instant::now();
    while !key_file.exists() {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "the service did not come up"
        );
        assert!(serving.try_wait().unwrap().is_none(), "the service stopped");
        std::thread::sleep(Duration::from_millis(100));
    }
    // The operator's check: it reaches the stalled source and waits there.
    let prro_bin = k.prro.clone();
    let cfg = c.clone();
    let checking = std::thread::spawn(move || {
        Command::new(prro_bin)
            .args(["admin", "update", "check", "--config", &cfg])
            .env("RUST_LOG", "error")
            .output()
    });
    std::thread::sleep(Duration::from_millis(1500));
    let stop = Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &serving.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    loop {
        if let Some(status) = serving.try_wait().unwrap() {
            assert!(status.success(), "a graceful stop: {status}");
            break;
        }
        assert!(
            stop.elapsed() < Duration::from_secs(15),
            "the process did not stop within 15 s of the stop signal"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = checking.join();
}

/// `admin update check --retry-failed` is its own request (the one-attempt retry of a failed
/// package), not the ordinary check: with the service stopped both are refused, each under its
/// own name; and `status` names the remembered failed package from the state file.
#[test]
fn the_command_lines_retry_flag_is_its_own_request() {
    let k = kit("", false);
    let c = k.cfg.to_str().unwrap().to_string();
    let plain = run(&k, &["admin", "update", "check", "--config", &c]);
    assert_eq!(plain.status.code(), Some(69), "{}", text(&plain));
    assert!(
        text(&plain).contains("prro admin update check: the service is not running"),
        "{}",
        text(&plain)
    );
    let retry = run(
        &k,
        &["admin", "update", "check", "--retry-failed", "--config", &c],
    );
    assert_eq!(retry.status.code(), Some(69), "{}", text(&retry));
    assert!(
        text(&retry).contains("prro admin update check --retry-failed: the service is not running"),
        "{}",
        text(&retry)
    );
    set_state(&k, "rolled_back", 4);
    let mut st: serde_json::Value = serde_json::from_slice(
        &std::fs::read(prro::update::state::state_file_for(&k.prro)).unwrap(),
    )
    .unwrap();
    st["failed_package"] = serde_json::json!({
        "package_sha256": "ab".repeat(32), "version": "0.2.0", "why": "rolled_back",
        "detail": "0.2.0 did not come up in 3 starts", "at": "2026-12-19T10:00:00+00:00",
    });
    std::fs::write(
        prro::update::state::state_file_for(&k.prro),
        serde_json::to_vec_pretty(&st).unwrap(),
    )
    .unwrap();
    let s = run(&k, &["admin", "update", "status", "--config", &c]);
    assert!(s.status.success(), "{}", text(&s));
    assert!(
        text(&s).contains(
            "failed_package=0.2.0 (package SHA-256 abababababab…) was rolled back after it did \
             not come up at 2026-12-19T10:00:00+00:00"
        ),
        "{}",
        text(&s)
    );
}

/// `admin update auto off` turns the switch OFF and `auto on` turns it ON — the word on the
/// REAL command line, not its opposite. Service stopped: the switch is set in the database,
/// and `status` reads it back.
#[test]
fn the_command_lines_auto_word_is_the_switch_it_sets() {
    let k = kit("", false);
    let c = k.cfg.to_str().unwrap().to_string();
    let switch_of = |k: &Kit| {
        let s = run(k, &["admin", "update", "status", "--config", &c]);
        assert!(s.status.success(), "{}", text(&s));
        let out = String::from_utf8_lossy(&s.stdout).to_string();
        out.lines()
            .find(|l| l.starts_with("auto_install="))
            .unwrap_or_else(|| panic!("no auto_install line: {out}"))
            .to_string()
    };
    assert_eq!(switch_of(&k), "auto_install=on", "the default");

    let off = run(&k, &["admin", "update", "auto", "off", "--config", &c]);
    assert!(off.status.success(), "{}", text(&off));
    assert!(
        text(&off).contains("UPDATE_AUTO_INSTALL OK off (was on): "),
        "{}",
        text(&off)
    );
    assert_eq!(switch_of(&k), "auto_install=off");

    let on = run(&k, &["admin", "update", "auto", "on", "--config", &c]);
    assert!(on.status.success(), "{}", text(&on));
    assert!(
        text(&on).contains("UPDATE_AUTO_INSTALL OK on (was off): "),
        "{}",
        text(&on)
    );
    assert_eq!(switch_of(&k), "auto_install=on");

    // Anything but the two words is refused by the command line itself: nothing is switched.
    let other = run(&k, &["admin", "update", "auto", "yes", "--config", &c]);
    assert_eq!(other.status.code(), Some(2), "{}", text(&other));
    assert_eq!(switch_of(&k), "auto_install=on");
}
