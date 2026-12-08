//! `prro admin restore-backup` — the databases put back from the gateway's own snapshots
//! (`db::restore`, `admin::run_restore_backup`).
//!
//! A snapshot goes in only after it has been checked (intact, the right kind of database, not
//! from a newer version); both are checked before either live file is touched; the live files
//! are set aside as a database that opens as it is, never deleted; the service must be
//! stopped.
//!
//! The tests never open the LIVE files with a connection of their own. A connection that is
//! closing still works on the database's files for a moment after `close()` returns (the
//! last one removes `-shm` and `-wal` on its way out), and the swap under test renames
//! exactly those files — a first version of these tests raced that and failed in CI. The
//! live databases are file copies taken from a build folder; reading goes through private
//! copies.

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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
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

/// What a file looks like from outside: its size and when it was last written.
fn seen(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// A private copy of a database — with its `-wal`, when it has one — to read from.
///
/// The copy is taken only while the two files hold still: the command under test opens the
/// restored database itself (to record the restore), and that connection may still be
/// folding the `-wal` into the database for a moment after the command returned.
fn private_copy(db: &Path) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let copy = dir.path().join("copy.db");
    let wal = with_suffix(db, "-wal");
    for _ in 0..500 {
        let before = (seen(db), seen(&wal));
        let _ = std::fs::remove_file(with_suffix(&copy, "-wal"));
        std::fs::copy(db, &copy).expect("copy the database");
        if wal.exists() {
            let _ = std::fs::copy(&wal, with_suffix(&copy, "-wal"));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        if (seen(db), seen(&wal)) == before {
            return (dir, copy);
        }
    }
    panic!("{} never held still", db.display());
}

async fn marks(db: &Path) -> Vec<String> {
    let (_keep, copy) = private_copy(db);
    let pool = prro::db::open_pool_no_migrate(&copy).await.expect("open");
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
    let (_keep, copy) = private_copy(db);
    let pool = prro::db::open_pool_no_migrate(&copy).await.expect("open");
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

/// Two live databases, a snapshot of each taken at "BEFORE", then the main one moved on to
/// "AFTER".
///
/// The live databases are what a stopped gateway can leave behind: the database file with a
/// `-wal` beside it that still holds committed writes (here: everything since the file was
/// created, "AFTER" included). They are file copies, taken while the build connections are
/// still open — nothing of ours ever has the live files open.
async fn stand() -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let slashes = |p: &Path| p.display().to_string().replace('\\', "/");
    let build = dir.path().join("build");
    let live = dir.path().join("live");
    let backups = dir.path().join("backups");
    for folder in [&build, &live, &backups] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let main_db = live.join("main.db");
    let secure_db = live.join("secure.db");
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

    let main = open_pool(&build.join("main.db")).await.expect("main");
    let secure = open_secure_pool(&build.join("secure.db"))
        .await
        .expect("secure");
    mark(&main, "BEFORE").await;
    let main_snapshot = snapshot(&main, &build.join("main.db"), &backups, "main")
        .await
        .expect("snapshot")
        .path;
    let secure_snapshot = snapshot(&secure, &build.join("secure.db"), &backups, "secure")
        .await
        .expect("snapshot")
        .path;
    mark(&main, "AFTER").await;

    for name in ["main.db", "secure.db"] {
        std::fs::copy(build.join(name), live.join(name)).unwrap();
        let wal = build.join(format!("{name}-wal"));
        if wal.exists() {
            std::fs::copy(wal, live.join(format!("{name}-wal"))).unwrap();
        }
    }
    assert!(
        std::fs::metadata(with_suffix(&main_db, "-wal"))
            .unwrap()
            .len()
            > 0,
        "the live main database has writes in its -wal"
    );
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

/// The names of what was set aside for `live`, sorted.
fn kept_names(live: &Path) -> Vec<String> {
    let name = live.file_name().unwrap().to_string_lossy().to_string();
    let mut found: Vec<String> = std::fs::read_dir(live.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|file| file.starts_with(&format!("{name}.before-restore-")))
        .collect();
    found.sort();
    found
}

fn names_of(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect()
}

// ── putting the databases back ─────────────────────────────────────────────

#[tokio::test]
async fn the_snapshot_is_put_back_and_the_previous_database_is_kept_whole() {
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
    // … and what was there before is still on disk and opens AS IT WAS SET ASIDE — with
    // the writes that were only in its -wal.
    let previous = restored[0].set_aside[0].clone();
    assert!(
        previous
            .to_string_lossy()
            .contains("main.db.before-restore-"),
        "{previous:?}"
    );
    assert_eq!(marks(&previous).await, vec!["BEFORE", "AFTER"]);
    let mut reported = names_of(&restored[0].set_aside);
    reported.sort();
    assert_eq!(reported, kept_names(&s.main_db));
    assert!(
        !kept_names(&s.secure_db).is_empty(),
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
    assert!(kept_names(&s.secure_db).is_empty());
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE"]);
}

#[tokio::test]
async fn companions_of_the_live_database_are_set_aside_with_it() {
    let s = stand().await;
    // The -wal is the real one; a -shm is what a killed gateway leaves as well.
    std::fs::write(with_suffix(&s.main_db, "-shm"), b"left behind").unwrap();

    let restored = restore_one(
        &s.main_snapshot,
        &s.main_db,
        DatabaseKind::Main,
        "20261207-120000",
    )
    .await
    .expect("restore");

    // The database first, then its companions under ITS new name: a set that opens as it is.
    assert_eq!(
        names_of(&restored.set_aside),
        vec![
            "main.db.before-restore-20261207-120000",
            "main.db.before-restore-20261207-120000-wal",
            "main.db.before-restore-20261207-120000-shm",
        ]
    );
    for suffix in ["-wal", "-shm"] {
        assert!(
            !with_suffix(&s.main_db, suffix).exists(),
            "no old {suffix} beside the restored database"
        );
    }
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE"]);
    assert_eq!(marks(&restored.set_aside[0]).await, vec!["BEFORE", "AFTER"]);
}

#[tokio::test]
async fn a_database_is_restored_onto_a_machine_that_has_none() {
    let s = stand().await;
    let fresh = s.dir.path().join("another").join("machine").join("main.db");

    let restored = restore_one(
        &s.main_snapshot,
        &fresh,
        DatabaseKind::Main,
        "20261207-120000",
    )
    .await
    .expect("restore");

    assert!(
        restored.set_aside.is_empty(),
        "there was nothing to set aside"
    );
    assert_eq!(marks(&fresh).await, vec!["BEFORE"]);
}

// ── what is refused, with nothing touched ──────────────────────────────────

async fn untouched(s: &Stand) {
    assert_eq!(
        marks(&s.main_db).await,
        vec!["BEFORE", "AFTER"],
        "the live database is as it was"
    );
    assert!(kept_names(&s.main_db).is_empty(), "nothing was set aside");
    assert!(kept_names(&s.secure_db).is_empty());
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
async fn a_file_set_aside_earlier_is_never_replaced() {
    let s = stand().await;
    // The name the second companion would get is already there.
    let taken = with_suffix(&s.main_db, ".before-restore-20261207-120000-wal");
    std::fs::write(&taken, b"set aside by an earlier restore").unwrap();

    let refused = restore_one(
        &s.main_snapshot,
        &s.main_db,
        DatabaseKind::Main,
        "20261207-120000",
    )
    .await;

    match refused {
        Err(RestoreError::SetAsideNameTaken(path)) => assert_eq!(path, taken),
        other => panic!("got {other:?}"),
    }
    assert_eq!(
        std::fs::read(&taken).unwrap(),
        b"set aside by an earlier restore"
    );
    // Nothing moved — not even the database, whose own name was free.
    assert_eq!(
        kept_names(&s.main_db),
        vec!["main.db.before-restore-20261207-120000-wal"]
    );
    assert_eq!(marks(&s.main_db).await, vec!["BEFORE", "AFTER"]);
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
