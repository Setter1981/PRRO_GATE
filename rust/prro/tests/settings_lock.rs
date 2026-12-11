//! The locks that let a settings command run beside a running service
//! (`runtime::singleton`): the main lock, the service's mark, the settings lock.
//!
//! A command that only writes settings (a cashier, a register) takes the database to itself
//! when nobody is on it — as it always did — or a place beside a SERVICE; beside anything
//! else it is refused. And whoever takes the database to itself next waits for a settings
//! command that is still running.

use std::path::{Path, PathBuf};

use prro::runtime::singleton::{
    acquire, acquire_for_settings, acquire_serving, SettingsLock, SettingsRefused,
};

fn db(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("prro.sqlite3")
}

fn sibling(db: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", db.display()))
}

#[test]
fn with_nobody_on_the_database_a_settings_command_has_it_to_itself() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);

    let lock = acquire_for_settings(&db).expect("free");

    assert!(matches!(lock, SettingsLock::Alone(_)));
    // It holds the main lock: nothing else starts meanwhile.
    assert!(acquire(&db).is_err());
    drop(lock);
    assert!(acquire(&db).is_ok());
}

#[test]
fn beside_a_service_a_settings_command_runs_and_only_one_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    let _main = acquire(&db).expect("the service's main lock");
    let _serving = acquire_serving(&db).expect("the service's mark");

    let first = acquire_for_settings(&db).expect("beside the service");
    assert!(matches!(first, SettingsLock::BesideService(_)));

    match acquire_for_settings(&db) {
        Err(SettingsRefused::OtherSettingsCommand(path)) => {
            assert_eq!(path, sibling(&db, ".admin.lock"))
        }
        other => panic!("got {other:?}"),
    }

    drop(first);
    assert!(matches!(
        acquire_for_settings(&db),
        Ok(SettingsLock::BesideService(_))
    ));
}

#[test]
fn beside_anything_that_is_not_a_service_a_settings_command_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    // The main lock without the service's mark: a restore, a migration, a diagnosis.
    let main = acquire(&db).expect("some other command");

    match acquire_for_settings(&db) {
        Err(SettingsRefused::OtherCommand(path)) => assert_eq!(path, sibling(&db, ".pid")),
        other => panic!("got {other:?}"),
    }
    // Looking did not leave the service's mark taken.
    assert!(acquire_serving(&db).is_ok());
    drop(main);
}

#[test]
fn a_service_is_one_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    let serving = acquire_serving(&db).expect("first");

    let second = acquire_serving(&db).expect_err("second");
    assert!(second.to_string().contains("already serving"), "{second}");

    drop(serving);
    assert!(acquire_serving(&db).is_ok());
}

#[tokio::test]
async fn a_service_waits_out_a_mark_that_is_only_taken_for_a_moment() {
    use prro::runtime::singleton::acquire_serving_patiently;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    // A settings command is looking: it holds the mark for a moment, then lets go.
    let looking = acquire_serving(&db).expect("the look");
    let letting_go = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(looking);
    });

    let mark = tokio::time::timeout(
        Duration::from_secs(10),
        acquire_serving_patiently(&db, 50, Duration::from_millis(20)),
    )
    .await
    .expect("not for ever");

    assert!(mark.is_ok(), "the start is not refused by a look: {mark:?}");
    letting_go.await.unwrap();
    drop(mark);

    // A mark that is really held - another service - is waited for only so long: every
    // attempt is made, then the refusal stands.
    let other_service = acquire_serving(&db).expect("another service");
    let started = Instant::now();
    let refused = tokio::time::timeout(
        Duration::from_secs(10),
        acquire_serving_patiently(&db, 5, Duration::from_millis(40)),
    )
    .await
    .expect("it gives up");
    assert!(refused.is_err());
    assert!(
        started.elapsed() >= Duration::from_millis(4 * 40),
        "four pauses between five attempts: {:?}",
        started.elapsed()
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(other_service);

    // One attempt means no waiting at all.
    let held = acquire_serving(&db).expect("held");
    let started = Instant::now();
    assert!(acquire_serving_patiently(&db, 1, Duration::from_secs(30))
        .await
        .is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(held);
}

#[test]
fn whoever_takes_the_database_next_waits_for_a_settings_command_still_running() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    let main = acquire(&db).expect("the service's main lock");
    let serving = acquire_serving(&db).expect("the service's mark");
    let settings = acquire_for_settings(&db).expect("beside the service");
    // The service stops; the settings command has not finished yet.
    drop(serving);
    drop(main);

    let refused = acquire(&db).expect_err("a restore / a new service must wait");
    assert!(
        refused
            .to_string()
            .contains("settings command is still running"),
        "{refused}"
    );
    assert!(matches!(
        acquire_for_settings(&db),
        Err(SettingsRefused::OtherSettingsCommand(_))
    ));
    // The refusals did not keep the main lock.
    drop(settings);
    assert!(acquire(&db).is_ok());
}

#[test]
fn taking_the_main_lock_leaves_no_role_lock_files_behind() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);

    let lock = acquire(&db).expect("free");

    assert!(sibling(&db, ".pid").exists());
    assert!(!sibling(&db, ".admin.lock").exists());
    assert!(!sibling(&db, ".serve.lock").exists());
    drop(lock);
}

// ── a real service ─────────────────────────────────────────────────────────

mod beside_a_real_service {
    use super::*;
    use std::time::Duration;

    use prro::config::AppConfig;
    use prro::runtime::supervisor;
    use prro::App;

    /// A local port nothing listens on — for the rest of this test process. Held by a socket
    /// bound with `SO_REUSEADDR` and never listening (a released port could be taken by another
    /// test that listens, and the "dead" address would answer): a connect to it is refused, and
    /// the kernel hands it to no other port-0 bind.
    async fn closed_port() -> std::net::SocketAddr {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        // Held, never listening, until the test process exits.
        std::mem::forget(socket);
        addr
    }

    async fn boot(dir: &Path) -> (App, PathBuf) {
        let db = dir.join("main.db");
        let slashes = |p: &Path| p.display().to_string().replace('\\', "/");
        let dead = closed_port().await;
        let cfg = AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
             [supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"http://{dead}\"\n\
             request_timeout_seconds = 2\n",
            slashes(&db),
            slashes(&dir.join("secure.db")),
        ))
        .expect("parse cfg");
        (App::boot(cfg).await.expect("boot"), db)
    }

    #[tokio::test]
    async fn a_settings_command_runs_beside_the_serving_gateway_and_alone_after_it_stops() {
        let dir = tempfile::tempdir().unwrap();
        let (app, db) = boot(dir.path()).await;
        // Booted but not serving yet: the database is held, and not by a service.
        assert!(matches!(
            acquire_for_settings(&db),
            Err(SettingsRefused::OtherCommand(_))
        ));

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = supervisor::run(app, async move {
            let _ = stopped.await;
        });
        // While it serves, a settings command gets a place beside it; then the service is
        // asked to stop.
        let command = async {
            let mut ran_beside = false;
            for _ in 0..100 {
                match acquire_for_settings(&db) {
                    Ok(lock) => {
                        ran_beside = matches!(lock, SettingsLock::BesideService(_));
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
            stop.send(()).unwrap();
            ran_beside
        };
        let (served, ran_beside) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(service, command)
        })
        .await
        .expect("the service stops");
        served.expect("cleanly");
        assert!(
            ran_beside,
            "a settings command must run beside a serving gateway"
        );
        // Stopped: the database is free, and the command has it to itself again.
        assert!(matches!(
            acquire_for_settings(&db),
            Ok(SettingsLock::Alone(_))
        ));
    }
}

// ── the databases a settings command works on ──────────────────────────────

mod databases {
    use super::*;

    use prro::admin::open_for_settings;
    use prro::config::AppConfig;

    /// A config over a pair of databases that exist and are fully migrated.
    async fn migrated(dir: &Path) -> AppConfig {
        let slashes = |p: &Path| p.display().to_string().replace('\\', "/");
        let cfg = AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            slashes(&dir.join("main.db")),
            slashes(&dir.join("secure.db")),
        ))
        .expect("parse cfg");
        prro::db::open_pool(&cfg.database.db_path)
            .await
            .expect("main")
            .close()
            .await;
        prro::db::open_secure_pool(&cfg.database.secure_db_path)
            .await
            .expect("secure")
            .close()
            .await;
        cfg
    }

    async fn migrations(db: &Path) -> i64 {
        let pool = prro::db::open_pool_no_migrate(db).await.expect("open");
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        n
    }

    #[tokio::test]
    async fn alone_the_command_opens_the_databases_as_it_always_did() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = migrated(dir.path()).await;

        let pools = open_for_settings(&cfg).await.expect("free");

        assert!(!pools.beside_service);
        // It holds the main lock while it works.
        assert!(acquire(&cfg.database.db_path).is_err());
        drop(pools);
        assert!(acquire(&cfg.database.db_path).is_ok());
    }

    #[tokio::test]
    async fn beside_a_service_the_command_gets_the_databases_without_migrating() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = migrated(dir.path()).await;
        let _main = acquire(&cfg.database.db_path).expect("the service's main lock");
        let _serving = acquire_serving(&cfg.database.db_path).expect("the service's mark");

        let pools = open_for_settings(&cfg).await.expect("beside the service");

        assert!(pools.beside_service);
        // Usable: a settings row can be read back through both.
        let registers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_number_config")
            .fetch_one(&pools.main)
            .await
            .unwrap();
        let operators: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operators")
            .fetch_one(&pools.secure)
            .await
            .unwrap();
        assert_eq!((registers, operators), (0, 0));
        // Only one settings command at a time.
        assert!(open_for_settings(&cfg).await.is_err());
    }

    #[tokio::test]
    async fn beside_a_service_a_command_of_another_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = migrated(dir.path()).await;
        // The gateway that serves is NEWER than this program: its database carries a
        // migration this program does not know.
        let pool = prro::db::open_pool_no_migrate(&cfg.database.db_path)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES ((SELECT MAX(version) + 1 FROM _sqlx_migrations), 'from the future', 1, x'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        let before = migrations(&cfg.database.db_path).await;
        let _main = acquire(&cfg.database.db_path).expect("the service's main lock");
        let _serving = acquire_serving(&cfg.database.db_path).expect("the service's mark");

        let refused = open_for_settings(&cfg).await.err().expect("refused");

        let text = refused.to_string();
        assert!(text.contains("SAME version"), "{text}");
        assert!(text.contains("main schema"), "{text}");
        // Nothing was migrated, and the settings lock was given back.
        assert_eq!(migrations(&cfg.database.db_path).await, before);
        assert!(matches!(
            acquire_for_settings(&cfg.database.db_path),
            Ok(SettingsLock::BesideService(_))
        ));
    }

    #[tokio::test]
    async fn beside_a_service_an_older_database_is_refused_too() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = migrated(dir.path()).await;
        // The SECURE database lacks its newest migration: the gateway that serves is older.
        let pool = prro::db::open_secure_pool_no_migrate(&cfg.database.secure_db_path)
            .await
            .unwrap();
        sqlx::query(
            "DELETE FROM _sqlx_migrations WHERE version = (SELECT MAX(version) FROM _sqlx_migrations)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        let _main = acquire(&cfg.database.db_path).expect("the service's main lock");
        let _serving = acquire_serving(&cfg.database.db_path).expect("the service's mark");

        let refused = open_for_settings(&cfg).await.err().expect("refused");

        assert!(refused.to_string().contains("secure schema"), "{refused}");
    }
}
