//! Pilot stand — the REAL `prro` binary, driven as the operator drives it.
//!
//! Before this file no test started the binary at all: the mutation gate replaced the whole
//! of `main` with `Ok(())` and the suite stayed green. Everything in `main.rs` — argument
//! parsing, the command dispatch, the exit codes — was reached by nothing.
//!
//! These tests run the compiled binary (`CARGO_BIN_EXE_prro`) against a temporary
//! database: `version`, then the first-run sequence `migrate` → `admin add-fn`, including
//! the refusals an operator will actually hit and their exit codes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const FN: &str = "4000000001";

fn prro(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        // The binary logs through `tracing`; keep the output small and deterministic.
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

/// Like [`prro`], with `stdin` fed to the process (non-TTY password input).
fn prro_with_stdin(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the prro binary must start");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for prro")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// A config file over a fresh pair of databases in `dir`.
fn write_config(dir: &Path) -> PathBuf {
    let cfg = dir.join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "127.0.0.1:8081"
"#,
            db = slashes(&dir.join("main.db")),
            secure = slashes(&dir.join("secure.db")),
        ),
    )
    .expect("write config");
    cfg
}

async fn fn_row(dir: &Path) -> Option<(String, String, i64, i64, i64)> {
    let pool = prro::db::open_pool(&dir.join("main.db"))
        .await
        .expect("open main db");
    let row = sqlx::query_as::<_, (String, String, i64, i64, i64)>(
        "SELECT tax_number, fiscal_mode, offline_enabled, national_check_enabled, tsp_enabled \
         FROM fiscal_number_config WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_optional(&pool)
    .await
    .expect("read fiscal_number_config");
    pool.close().await;
    row
}

/// `prro version` and `prro --version` print the same line: the package version first (the
/// update smoke reads `prro <x.y.z>` off its start), then `+` and the build's commit, then
/// the target triple in parentheses.
#[test]
fn version_prints_the_package_version() {
    let want = format!(
        "prro {}+{} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("PRRO_BUILD_ID")
            .split_once('+')
            .map(|(_, c)| c)
            .unwrap_or("?"),
        env!("PRRO_BUILD_TARGET")
    );
    for args in [&["version"][..], &["--version"][..]] {
        let out = prro(args);
        assert!(out.status.success(), "{args:?} exit: {:?}", out.status);
        assert_eq!(stdout(&out).trim(), want, "{args:?}");
    }
}

#[test]
fn an_unknown_command_is_refused() {
    let out = prro(&["no-such-command"]);
    assert!(!out.status.success(), "an unknown command must not succeed");
    assert!(
        stdout(&out).is_empty(),
        "nothing on stdout: {}",
        stdout(&out)
    );
}

/// The first-run sequence from `docs/operations/FIRST_RUN_RUNBOOK.md`, end to end through
/// the binary: flags reach their columns, a repeat is a usage error, the row is untouched.
#[tokio::test]
async fn migrate_then_add_fn_registers_the_register_as_typed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = write_config(dir.path());
    let cfg = cfg.to_str().expect("utf-8 path");

    let migrate = prro(&["migrate", "--config", cfg]);
    assert!(
        migrate.status.success(),
        "migrate failed: {}",
        stderr(&migrate)
    );
    assert_eq!(
        fn_row(dir.path()).await,
        None,
        "nothing registered by migrate"
    );

    let add = prro(&[
        "admin",
        "add-fn",
        "--config",
        cfg,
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
        "--national-check",
    ]);
    assert!(add.status.success(), "add-fn failed: {}", stderr(&add));
    assert_eq!(
        fn_row(dir.path()).await,
        Some(("12345678".to_string(), "test".to_string(), 0, 1, 0)),
        "--no-offline turned offline off, --national-check turned it on, --tsp was not given"
    );

    // The same register again: exit 64 (usage), the first row stays as it was.
    let again = prro(&[
        "admin",
        "add-fn",
        "--config",
        cfg,
        "--fn",
        FN,
        "--tax-number",
        "87654321",
        "--fiscal-mode",
        "prod",
        "--org-name",
        "ТОВ Тест",
        "--point-name",
        "Магазин 1",
        "--org-address",
        "м. Київ",
    ]);
    assert_eq!(again.status.code(), Some(64), "stderr: {}", stderr(&again));
    assert!(
        stderr(&again).contains("already registered"),
        "the refusal says why: {}",
        stderr(&again)
    );
    assert_eq!(
        fn_row(dir.path()).await,
        Some(("12345678".to_string(), "test".to_string(), 0, 1, 0)),
        "a refused repeat changes nothing"
    );
}

/// What an operator will mistype, and the exit code each mistake gets.
#[tokio::test]
async fn add_fn_refusals_carry_their_exit_codes_and_write_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = write_config(dir.path());
    let cfg = cfg.to_str().expect("utf-8 path");
    assert!(prro(&["migrate", "--config", cfg]).status.success());

    // No default mode: `--fiscal-mode` is required by the argument parser itself.
    let no_mode = prro(&[
        "admin",
        "add-fn",
        "--config",
        cfg,
        "--fn",
        FN,
        "--tax-number",
        "12345678",
    ]);
    assert!(!no_mode.status.success(), "--fiscal-mode is required");

    // An unknown mode: typed usage error, exit 64.
    let bad_mode = prro(&[
        "admin",
        "add-fn",
        "--config",
        cfg,
        "--fn",
        FN,
        "--tax-number",
        "12345678",
        "--fiscal-mode",
        "live",
    ]);
    assert_eq!(
        bad_mode.status.code(),
        Some(64),
        "stderr: {}",
        stderr(&bad_mode)
    );
    assert!(
        stderr(&bad_mode).contains("--fiscal-mode"),
        "{}",
        stderr(&bad_mode)
    );

    // A malformed FN: exit 64.
    let bad_fn = prro(&[
        "admin",
        "add-fn",
        "--config",
        cfg,
        "--fn",
        "40000",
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
    ]);
    assert_eq!(
        bad_fn.status.code(),
        Some(64),
        "stderr: {}",
        stderr(&bad_fn)
    );

    // A config file that does not exist: infrastructure, exit 66.
    let missing = dir.path().join("no-such.toml");
    let no_cfg = prro(&[
        "admin",
        "add-fn",
        "--config",
        missing.to_str().unwrap(),
        "--fn",
        FN,
        "--tax-number",
        "12345678",
        "--fiscal-mode",
        "test",
    ]);
    assert_eq!(
        no_cfg.status.code(),
        Some(66),
        "stderr: {}",
        stderr(&no_cfg)
    );

    assert_eq!(fn_row(dir.path()).await, None, "no refusal wrote anything");
}

/// `(operator_id, is_primary)` of every operator row, in insertion order.
async fn operator_rows(dir: &Path) -> Vec<(String, i64)> {
    let pool = prro::db::open_secure_pool(&dir.join("secure.db"))
        .await
        .expect("open secure db");
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT operator_id, is_primary FROM operators ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("read operators");
    pool.close().await;
    rows
}

/// "There is no operator without a key": `add-operator` opens the key with the loader the
/// service uses at start, and registers nothing if it cannot. (No real key container lives
/// in this repository, so the binary is driven through the refusals; the primary flag
/// is pinned at the library layer, `admin_add_operator_additional`.)
#[tokio::test]
async fn add_operator_refuses_a_key_it_cannot_open_and_registers_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = write_config(dir.path());
    let cfg = cfg.to_str().expect("utf-8 path");
    assert!(prro(&["migrate", "--config", cfg]).status.success());
    assert!(prro(&[
        "admin",
        "add-fn",
        "--config",
        cfg,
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
    ])
    .status
    .success());

    let add = |key_path: &str, extra: &[&str]| {
        let mut args = vec![
            "admin",
            "add-operator",
            "--config",
            cfg,
            "--inn",
            "1111111111",
            "--name",
            "Cashier",
            "--key-path",
            key_path,
            "--fn",
            FN,
        ];
        args.extend_from_slice(extra);
        prro_with_stdin(&args, "secret\n")
    };

    // The key file does not exist.
    let missing = dir.path().join("no-such-key.dat");
    let out = add(missing.to_str().unwrap(), &[]);
    assert_eq!(out.status.code(), Some(64), "stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("the key cannot be opened (FileNotFound)"),
        "the refusal says why: {}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("NOT registered"),
        "and what did not happen: {}",
        stderr(&out)
    );

    // A file that is there but is not a key container.
    let garbage = dir.path().join("garbage.dat");
    std::fs::write(&garbage, b"this is not a key container").expect("write garbage");
    let out = add(garbage.to_str().unwrap(), &[]);
    assert_eq!(out.status.code(), Some(64), "stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("the key cannot be opened ("),
        "{}",
        stderr(&out)
    );
    assert!(
        !stdout(&out).contains("ADMIN_OPERATOR_REGISTERED"),
        "no success line: {}",
        stdout(&out)
    );

    assert_eq!(
        operator_rows(dir.path()).await,
        Vec::<(String, i64)>::new(),
        "an operator without a usable key is never registered"
    );
}
