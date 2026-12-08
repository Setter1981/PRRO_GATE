//! `prro admin restore-backup` — the databases put back from the gateway's own snapshots
//! (`db::restore`, `admin::run_restore_backup`).
//!
//! A snapshot goes in only after it has been checked (intact, the right kind of database, not
//! from a newer version); both are checked before either live file is touched; the live files
//! are set aside, never deleted; the service must be stopped.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use prro::admin::run_restore_backup;
use prro::db::backup::snapshot;
use prro::db::restore::{check_snapshot, restore_one, DatabaseKind, RestoreError};
use prro::db::{open_pool, open_secure_pool};
use sqlx::SqlitePool;

struct Stand {
    dir: tempfile::TempDir,
    config: PathBuf,
    main_db: PathBuf,
    secure_db: PathBuf,
    main_snapshot: PathBuf,
    secure_snapshot: PathBuf,
}

async fn mark(pool: &SqlitePool, what: &str) {
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
         VALUES ('test', 'mark', ?, 'INFO')",
    )
    .bind(what)
    .execute(pool)
    .await
    .unwrap();
}

async fn marks(db: &Path) -> Vec<String> {
    let pool = prro::db::open_pool_no_migrate(db).await.expect("open");
    let rows = sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE entity_type = 'test' ORDER BY rowid",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

async fn events(db: &Path, event_type: &str) -> Vec<(String, String)> {
    let pool = prro::db::open_pool_no_migrate(db).await.expect("open");
    let rows = sqlx::query_as(
        "SELECT severity, COALESCE(event_payload_json, '') FROM audit_log WHERE event_type = ?",
    )
    .bind(event_type)
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// Two live databases, a snapshot of each taken at "BEFORE", then the live main one moved on
/// to "AFTER". Everything is closed when this returns.
async fn stand() -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let slashes = |p: &Path| p.display().to_string().replace('\\', "/");
    let main_db = dir.path().join("live").join("main.db");
    let secure_db = dir.path().join("live").join("secure.db");
    std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
    let config = dir.path().join("prro.toml");
    std::fs::write(
        &config,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\nsecure_db_path = \"{}\"\n\n\
             [admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            slashes(&main_db),
            slashes(&secure_db),
        ),
    )
    .unwrap();
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();

    let main = open_pool(&main_db).await.expect("main");
    let secure = open_secure_pool(&secure_db).await.expect("secure");
    mark(&main, "BEFORE").await;
    let main_snapshot = snapshot(&main, &main_db, &backups, "main")
        .await
        .expect("snapshot")
        .path;
    let secure_snapshot = snapshot(&secure, &secure_db, &backups, "secure")
        .await
        .expect("snapshot")
        .path;
    mark(&main, "AFTER").await;
    main.close().await;
    secure.close().await;
    Stand {
        dir,
        config,
        main_db,
        secure_db,
        main_snapshot,
        secure_snapshot,
    }
}

fn kept_files(live: &Path) -> Vec<PathBuf> {
    let name = live.file_name().unwrap().to_string_lossy().to_string();
    let mut found: Vec<PathBuf> = std::fs::read_dir(live.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let file = p.file_name().unwrap().to_string_lossy().to_string();
            file.starts_with(&name) && file.contains(".before-restore-")
        })
        .collect();
    found.sort();
    found
}

// ── putting the databases back ─────────────────────────────────────────────

#[tokio::test]
async fn the_snapshot_is_put_back_and_the_live_files_are_kept_aside() {
    let s = stand().await;
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE", "AFTER"]);

    let restored = run_restore_backup(&s.config, &s.main_snapshot, Some(&s.secure_snapshot))
        .await
        .expect("restore");

    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0].kind, DatabaseKind::Main);
    assert_eq!(restored[1].kind, DatabaseKind::Secure);
    // The live main database is the snapshot's …
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE"]);
    // … and what was there before is still on disk, complete.
    let kept = kept_files(&s.main_db);
    assert!(!kept.is_empty(), "the previous main database is kept");
    let previous = kept
        .iter()
        .find(|p| !p.to_string_lossy().contains("-wal") && !p.to_string_lossy().contains("-shm"))
        .unwrap();
    assert_eq!(marks(previous).await, vec!["BEFORE", "AFTER"]);
    assert_eq!(restored[0].set_aside, kept);
    assert!(
        !kept_files(&s.secure_db).is_empty(),
        "the previous secure database is kept"
    );
    // The restore is on record in the restored database.
    let recorded = events(&s.main_db, "ADMIN_BACKUP_RESTORED").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "CRITICAL");
    assert!(
        recorded[0].1.contains("before-restore-"),
        "{}",
        recorded[0].1
    );
}

#[tokio::test]
async fn without_a_secure_snapshot_the_secure_database_is_left_as_it_is() {
    let s = stand().await;
    let before = std::fs::read(&s.secure_db).unwrap();

    let restored = run_restore_backup(&s.config, &s.main_snapshot, None)
        .await
        .expect("restore");

    assert_eq!(restored.len(), 1);
    assert_eq!(std::fs::read(&s.secure_db).unwrap(), before);
    assert!(kept_files(&s.secure_db).is_empty());
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE"]);
}

#[tokio::test]
async fn companions_of_the_live_database_are_set_aside_with_it() {
    let s = stand().await;
    for suffix in ["-wal", "-shm"] {
        std::fs::write(format!("{}{suffix}", s.main_db.display()), b"stale").unwrap();
    }

    let restored = restore_one(
        &s.main_snapshot,
        &s.main_db,
        DatabaseKind::Main,
        "20261207-120000",
    )
    .await
    .expect("restore");

    let names: Vec<String> = restored
        .set_aside
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        names,
        vec![
            "main.db.before-restore-20261207-120000",
            "main.db-wal.before-restore-20261207-120000",
            "main.db-shm.before-restore-20261207-120000",
        ]
    );
    for suffix in ["-wal", "-shm"] {
        assert!(!Path::new(&format!("{}{suffix}", s.main_db.display())).exists());
    }
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE"]);
}

// ── what is refused, with nothing touched ──────────────────────────────────

async fn untouched(s: &Stand) {
    assert_eq!(
        marks(&s.main_db).await,
        vec!["BEFORE", "AFTER"],
        "the live database is as it was"
    );
    assert!(kept_files(&s.main_db).is_empty(), "nothing was set aside");
    assert!(kept_files(&s.secure_db).is_empty());
}

#[tokio::test]
async fn a_file_that_is_not_an_intact_database_is_refused() {
    let s = stand().await;
    let junk = s.dir.path().join("backups").join("main-junk.db");
    std::fs::write(&junk, b"this is not a database at all").unwrap();

    assert!(matches!(
        check_snapshot(&junk, DatabaseKind::Main).await,
        Err(RestoreError::SnapshotNotIntact(_))
    ));
    assert!(run_restore_backup(&s.config, &junk, None).await.is_err());
    untouched(&s).await;

    let missing = s.dir.path().join("backups").join("main-missing.db");
    assert!(matches!(
        check_snapshot(&missing, DatabaseKind::Main).await,
        Err(RestoreError::SnapshotMissing(_))
    ));
    assert!(run_restore_backup(&s.config, &missing, None).await.is_err());
    untouched(&s).await;
}

#[tokio::test]
async fn the_two_databases_cannot_be_put_in_each_others_place() {
    let s = stand().await;

    assert!(matches!(
        check_snapshot(&s.secure_snapshot, DatabaseKind::Main).await,
        Err(RestoreError::WrongDatabase { kind: "main", .. })
    ));
    assert!(matches!(
        check_snapshot(&s.main_snapshot, DatabaseKind::Secure).await,
        Err(RestoreError::WrongDatabase { kind: "secure", .. })
    ));
    // Swapped on the command line: refused whole.
    assert!(
        run_restore_backup(&s.config, &s.secure_snapshot, Some(&s.main_snapshot))
            .await
            .is_err()
    );
    untouched(&s).await;
}

#[tokio::test]
async fn both_snapshots_are_checked_before_either_database_is_touched() {
    let s = stand().await;
    let junk = s.dir.path().join("backups").join("secure-junk.db");
    std::fs::write(&junk, b"not a database").unwrap();

    // The main snapshot is fine; the secure one is not.
    assert!(run_restore_backup(&s.config, &s.main_snapshot, Some(&junk))
        .await
        .is_err());

    untouched(&s).await;
}

#[tokio::test]
async fn a_snapshot_from_a_newer_version_is_refused() {
    let s = stand().await;
    let newer = s.dir.path().join("backups").join("main-newer.db");
    std::fs::copy(&s.main_snapshot, &newer).unwrap();
    let pool = prro::db::open_pool_no_migrate(&newer).await.unwrap();
    let known: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (?, 'from the future', 1, x'00', 0)",
    )
    .bind(known + 1)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    match check_snapshot(&newer, DatabaseKind::Main).await {
        Err(RestoreError::SnapshotNewerThanThisProgram {
            snapshot, known: k, ..
        }) => {
            assert_eq!((snapshot, k), (known + 1, known))
        }
        other => panic!("got {other:?}"),
    }
    assert!(run_restore_backup(&s.config, &newer, None).await.is_err());
    untouched(&s).await;
    // The snapshot of this very version is accepted, and says which schema it has.
    assert_eq!(
        check_snapshot(&s.main_snapshot, DatabaseKind::Main)
            .await
            .unwrap(),
        known
    );
}

#[tokio::test]
async fn the_live_database_is_not_a_snapshot_of_itself() {
    let s = stand().await;

    assert!(matches!(
        restore_one(
            &s.main_db,
            &s.main_db,
            DatabaseKind::Main,
            "20261207-120000"
        )
        .await,
        Err(RestoreError::SnapshotIsTheLiveFile(_))
    ));
    untouched(&s).await;
}

#[tokio::test]
async fn nothing_is_restored_under_a_running_service() {
    let s = stand().await;
    // The service's process lock on the live database.
    let lock = prro::runtime::singleton::acquire(&s.main_db).expect("the service's lock");

    let result = run_restore_backup(&s.config, &s.main_snapshot, Some(&s.secure_snapshot)).await;

    assert!(format!("{:?}", result.expect_err("refused")).contains("lock"));
    drop(lock);
    untouched(&s).await;
}

// ── the command line ───────────────────────────────────────────────────────

fn prro(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

#[tokio::test]
async fn the_command_restores_says_where_the_old_files_went_and_fails_on_a_bad_snapshot() {
    let s = stand().await;
    let junk = s.dir.path().join("backups").join("main-junk.db");
    std::fs::write(&junk, b"not a database").unwrap();
    let config = s.config.to_str().unwrap();

    let bad = prro(&[
        "admin",
        "restore-backup",
        "--config",
        config,
        "--main",
        junk.to_str().unwrap(),
    ]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("not an intact SQLite database"));
    untouched(&s).await;

    let good = prro(&[
        "admin",
        "restore-backup",
        "--config",
        config,
        "--main",
        s.main_snapshot.to_str().unwrap(),
        "--secure",
        s.secure_snapshot.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&good.stdout);
    assert!(
        good.status.success(),
        "{}",
        String::from_utf8_lossy(&good.stderr)
    );
    assert_eq!(
        stdout.matches("ADMIN_BACKUP_RESTORED OK").count(),
        2,
        "{stdout}"
    );
    assert!(stdout.contains("the previous file is kept as"), "{stdout}");
    assert!(stdout.contains("BLOCKED"), "{stdout}");
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE"]);
}
