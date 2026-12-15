//! Self-update U1 — `prro update-preflight` (the frozen contract, `update::preflight`) run as
//! the REAL program, the way the old program runs the new one: on copies of the databases,
//! answering with an exit code and one verdict line. A copy whose damage the start's own
//! `quick_check` does not see — an index whose content no longer matches its table — must
//! still fail the pre-flight (its full `integrity_check`), so a package that would start on a
//! damaged database is never swapped in. Mutation-gate teeth for #486.

use std::path::Path;
use std::process::Command;

use prro::update::preflight::Verdict;

fn config(dir: &Path) -> std::path::PathBuf {
    let cfg = dir.join("prro.toml");
    // The configured databases are never touched: the copies are given on the command line.
    std::fs::write(
        &cfg,
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\n\
         db_path = \"/nonexistent/live.db\"\nsecure_db_path = \"/nonexistent/live-secure.db\"\n\n\
         [admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
    )
    .unwrap();
    cfg
}

/// Run the real program's pre-flight: (exit code 0?, the verdict line).
fn preflight(cfg: &Path, db: &Path, secure_db: &Path) -> (bool, Verdict) {
    let out = Command::new(env!("CARGO_BIN_EXE_prro"))
        .arg("update-preflight")
        .arg("--config")
        .arg(cfg)
        .arg("--db")
        .arg(db)
        .arg("--secure-db")
        .arg(secure_db)
        .output()
        .expect("the program runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let verdict = Verdict::parse_from(&stdout).unwrap_or_else(|| {
        panic!(
            "no verdict line: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), verdict)
}

/// An index whose content no longer matches its table (its definition rewritten under it):
/// `quick_check` passes, `integrity_check` does not — checked here.
async fn damage_an_index(db: &Path) {
    use sqlx::Connection;
    let url = format!("sqlite:{}", db.display());
    let mut c = sqlx::SqliteConnection::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE preflight_probe (a INTEGER, b INTEGER)",
        "CREATE INDEX preflight_probe_a ON preflight_probe (a)",
        "INSERT INTO preflight_probe VALUES (1, 100), (2, 200), (3, 300)",
        "PRAGMA writable_schema = ON",
        "UPDATE sqlite_master SET sql = 'CREATE INDEX preflight_probe_a ON preflight_probe (b)' \
         WHERE name = 'preflight_probe_a'",
        "PRAGMA writable_schema = OFF",
    ] {
        sqlx::query(sql).execute(&mut c).await.unwrap();
    }
    c.close().await.unwrap();
    let mut c = sqlx::SqliteConnection::connect(&url).await.unwrap();
    let quick: Vec<String> = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_all(&mut c)
        .await
        .unwrap();
    let full: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&mut c)
        .await
        .unwrap();
    c.close().await.unwrap();
    assert_eq!(quick, ["ok"], "the start's own check must not see it");
    assert_ne!(full, ["ok"], "the full check must see it");
}

/// The old program reads up to 1 MiB of the new one's output for the verdict line: a verdict
/// after half a megabyte of other output (a later version that logs to stdout) is still read.
#[cfg(unix)]
#[test]
fn a_verdict_after_long_output_is_still_read() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let version = prro::update::RUNNING_VERSION;
    let program = dir.path().join("prro-new");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nhead -c 524288 /dev/zero | tr '\\000' 'x'\necho\n\
             echo 'PRRO_UPDATE_PREFLIGHT {{\"contract\":1,\"ok\":true,\"version\":\"{version}\",\
             \"stage\":\"done\",\"error\":null,\"main_schema\":1,\"secure_schema\":1}}'\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let v = prro::update::apply::run_preflight_child(
        &program,
        &dir.path().join("prro.toml"),
        &dir.path().join("m.db"),
        &dir.path().join("s.db"),
        std::time::Duration::from_secs(30),
        version.parse().unwrap(),
    )
    .expect("the verdict after the long output is read");
    assert!(v.ok, "{v:?}");
}

/// One statement on a database, through one connection that is closed before returning.
async fn exec_on(db: &Path, sql: &str) {
    use sqlx::Connection;
    let mut c = sqlx::SqliteConnection::connect(&format!("sqlite:{}", db.display()))
        .await
        .unwrap();
    sqlx::query(sql).execute(&mut c).await.unwrap();
    c.close().await.unwrap();
}

/// What a query answers on a database (one TEXT column), through one connection.
async fn texts(db: &Path, sql: &str) -> Vec<String> {
    use sqlx::Connection;
    let mut c = sqlx::SqliteConnection::connect(&format!("sqlite:{}", db.display()))
        .await
        .unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(&mut c).await.unwrap();
    c.close().await.unwrap();
    rows
}

/// The copy an install pre-flights is a backup of the OLD program's database: at the old
/// schema, with the ledger in it. A main database migrated only up to 048 (what a program
/// without 050 and 052 leaves) holding a register, an open shift and a Z report: the real
/// pre-flight brings it to the last migration — 050's Z-number index rebuilt over the existing
/// documents, 052's opening-cash column added to the existing shift with its default — and
/// reports that schema. A migration that only fails on existing rows fails the pre-flight here,
/// before anything is swapped.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_preflight_brings_an_older_copy_to_the_last_migration() {
    const FIRST_NEWER: i64 = 50;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let (m, s) = (dir.path().join("m.db"), dir.path().join("s.db"));

    // The older program's migrations: the very files, those before 050.
    let older = dir.path().join("older-migrations");
    std::fs::create_dir(&older).unwrap();
    let mut copied = Vec::new();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let version: i64 = name.split('_').next().unwrap().parse().unwrap();
        if version < FIRST_NEWER {
            std::fs::copy(&path, older.join(&name)).unwrap();
            copied.push(version);
        }
    }
    copied.sort_unstable();
    assert_eq!(copied.last(), Some(&48), "{copied:?}");
    {
        use sqlx::Connection;
        let mut c = sqlx::SqliteConnection::connect(&format!("sqlite:{}?mode=rwc", m.display()))
            .await
            .unwrap();
        sqlx::migrate::Migrator::new(older.as_path())
            .await
            .unwrap()
            .run(&mut c)
            .await
            .unwrap();
        c.close().await.unwrap();
    }
    for sql in [
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES ('4000000001', '12345678', 'test')",
        "INSERT INTO shifts(shift_id, fiscal_number, serial, state, open_mode, \
            opened_by_cashier_id, cash_balance_kop) \
         VALUES (x'0102030405060708090a0b0c0d0e0f10', '4000000001', 1, 'OPENED', 'ONLINE', \
            'c1', 12345)",
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, z_report_number) \
         VALUES (x'11111111111111111111111111111111', x'21212121212121212121212121212121', \
            '4000000001', 1, 'Z_REPORT', 'ACK', 'b1', 't1', 'ONLINE', '2026-12-15T10:00:00Z', \
            '{}', zeroblob(32), 1)",
    ] {
        exec_on(&m, sql).await;
    }
    assert_eq!(
        texts(
            &m,
            "SELECT CAST(MAX(version) AS TEXT) FROM _sqlx_migrations WHERE success = 1"
        )
        .await,
        ["48"]
    );

    let (exit_ok, v) = preflight(&cfg, &m, &s);
    assert!(exit_ok && v.ok, "{v:?}");
    let last = sqlx::migrate!("./migrations")
        .iter()
        .map(|m| m.version)
        .max();
    assert_eq!(v.main_schema, last, "{v:?}");

    // The copy now carries the newer migrations, over the rows it already held.
    let applied = texts(
        &m,
        "SELECT CAST(version AS TEXT) FROM _sqlx_migrations WHERE success = 1 AND version >= 50 \
         ORDER BY version",
    )
    .await;
    assert!(
        applied.iter().any(|x| x == "50") && applied.iter().any(|x| x == "52"),
        "{applied:?}"
    );
    assert_eq!(
        texts(&m, "SELECT opening_cash_mode FROM shifts").await,
        ["CARRY"],
        "the shift that existed before 052 was opened under the carry"
    );
    assert_eq!(
        texts(&m, "SELECT CAST(COUNT(*) AS TEXT) FROM cash_carry_settings").await,
        ["0"]
    );
    let index = texts(
        &m,
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'ux_fd_fn_zrn'",
    )
    .await;
    assert!(
        index.len() == 1 && index[0].contains("'REJECTED'"),
        "{index:?}"
    );
    assert_eq!(
        texts(&m, "SELECT state FROM fiscal_documents").await,
        ["ACK"],
        "the pre-flight changes no ledger row"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_real_preflight_refuses_a_copy_only_the_full_check_finds_damaged() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let (m, s) = (dir.path().join("m.db"), dir.path().join("s.db"));

    // A healthy pair (made and migrated by this first run): passed, with the last migration
    // of each database as its schema.
    let (exit_ok, v) = preflight(&cfg, &m, &s);
    assert!(exit_ok && v.ok, "{v:?}");
    assert_eq!(v.version, prro::update::RUNNING_VERSION);
    let last = |m: sqlx::migrate::Migrator| m.iter().map(|m| m.version).max();
    assert_eq!(
        (v.main_schema, v.secure_schema),
        (
            last(sqlx::migrate!("./migrations")),
            last(sqlx::migrate!("./migrations_secure"))
        )
    );

    // The same pair with the main copy damaged: refused, at the integrity stage.
    damage_an_index(&m).await;
    let (exit_ok, v) = preflight(&cfg, &m, &s);
    assert!(!exit_ok, "exit 0 over a damaged copy: {v:?}");
    assert!(!v.ok, "{v:?}");
    assert_eq!(v.stage, "integrity", "{v:?}");
    let error = v.error.clone().unwrap_or_default();
    assert!(error.starts_with("main: integrity_check: "), "{error}");
    assert!(!Path::new("/nonexistent/live.db").exists());
}
