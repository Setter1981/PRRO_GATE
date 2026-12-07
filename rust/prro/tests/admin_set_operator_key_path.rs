//! `prro admin set-operator-key-path` — point an operator at the place its key file now lives.
//!
//! For a key that MOVED: another folder, another drive letter, a database carried from one
//! computer to another (a `/mnt/d/…` path means nothing to Windows). The command does not
//! replace the key, the cashier or the password: the file at the new path must open with the
//! password already stored for the operator and, when the old file is still readable, be the
//! same key.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use prro::admin::{add_operator, set_operator_key_path, AddOperatorInput, AdminError};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config as fn_cfg;
use prro::db::repositories::operators as ops_repo;
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::bindings::{KeyLoadFailure, OperatorKeyLoader};
use prro::services::write_path::stage_sign::SigningContext;
use sqlx::SqlitePool;

const FN: &str = "4000000001";
const CASHIER: &str = "1111111111";
/// Where the key was when the operator was registered — a path of another machine.
const OLD: &str = "/mnt/d/key/cashier.pfx";
/// Where it is now.
const NEW: &str = "D:\\key\\cashier.pfx";
const PASSWORD: &[u8] = b"the stored password";

/// One certificate, and another one.
const CERT: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
const OTHER_CERT: &[u8] = b"a different certificate";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// What is found at one path.
#[derive(Clone)]
enum File {
    /// A key that opens with [`PASSWORD`], carrying this certificate, valid until then.
    Key(&'static [u8], DateTime<Utc>),
    Malformed,
}

/// A key loader over a map of paths. A path not in the map is a missing file; a key opens only
/// with [`PASSWORD`]. Records every password it was given.
#[derive(Default)]
struct Disk {
    files: HashMap<&'static str, File>,
    passwords_seen: Mutex<Vec<Vec<u8>>>,
}

impl Disk {
    fn with(files: &[(&'static str, File)]) -> Self {
        Self {
            files: files.iter().cloned().collect(),
            passwords_seen: Mutex::default(),
        }
    }
}

#[async_trait]
impl OperatorKeyLoader for Disk {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        self.passwords_seen.lock().unwrap().push(password.to_vec());
        let path = key_path.to_str().expect("utf-8 path");
        match self.files.get(path) {
            None => Err(KeyLoadFailure::FileNotFound(PathBuf::from(key_path))),
            Some(File::Malformed) => Err(KeyLoadFailure::Other("not a container".to_string())),
            Some(File::Key(..)) if password != PASSWORD => {
                Err(KeyLoadFailure::WrongPassword(PathBuf::from(key_path)))
            }
            Some(File::Key(cert, valid_to)) => {
                let mut ctx = common::det_signing_ctx_for(operator_id);
                ctx.session = SigningSession::new_for_test_valid_until(
                    operator_id.to_string(),
                    [7u8; 32],
                    cert.to_vec(),
                    *valid_to,
                );
                Ok(ctx)
            }
        }
    }
}

fn good() -> File {
    File::Key(CERT, now() + Duration::days(300))
}

/// A register with [`CASHIER`] registered on it, key at [`OLD`].
async fn register() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open_pool");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open_secure_pool");
    fn_cfg::insert(
        &main,
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: true,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed FN config");
    add(&main, &secure, CASHIER, OLD).await;
    (dir, main, secure)
}

async fn add(main: &SqlitePool, secure: &SqlitePool, inn: &str, key_path: &str) {
    add_operator(
        main,
        secure,
        AddOperatorInput {
            operator_id: inn.into(),
            name: format!("Cashier {inn}"),
            key_path: key_path.into(),
            fiscal_number: FN.into(),
            password: zeroize::Zeroizing::new(PASSWORD.to_vec()),
        },
    )
    .await
    .expect("register the operator");
}

async fn key_path_of(secure: &SqlitePool, inn: &str) -> String {
    ops_repo::find_active_operator(secure, FN, inn)
        .await
        .unwrap()
        .expect("an active operator")
        .key_path
}

/// `(event_type, payload)` of the key-path audit rows, in order.
async fn audits(main: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT event_type, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type LIKE 'ADMIN_OPERATOR_KEY_PATH%' ORDER BY rowid",
    )
    .fetch_all(main)
    .await
    .unwrap()
}

async fn change(
    main: &SqlitePool,
    secure: &SqlitePool,
    disk: &Disk,
    inn: &str,
    to: &str,
) -> Result<prro::admin::KeyPathOutcome, AdminError> {
    set_operator_key_path(main, secure, disk, FN, inn, to, now()).await
}

// ── a key that moved ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_key_carried_to_another_computer_is_found_at_its_new_path() {
    let (_dir, main, secure) = register().await;
    // The old path does not exist here at all.
    let disk = Disk::with(&[(NEW, good())]);

    let outcome = change(&main, &secure, &disk, CASHIER, NEW)
        .await
        .expect("changed");

    assert!(outcome.changed);
    assert!(
        !outcome.same_key_verified,
        "the old file is out of reach: nothing to compare with"
    );
    assert_eq!(
        (outcome.old_key_path.as_str(), outcome.new_key_path.as_str()),
        (OLD, NEW)
    );
    assert_eq!(outcome.valid_to, Some(now() + Duration::days(300)));
    assert_eq!(key_path_of(&secure, CASHIER).await, NEW);

    // The file was opened with the password stored at registration — and with nothing else.
    let seen = disk.passwords_seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|p| p == PASSWORD));

    // Attempted, then changed; both name the two paths; neither carries the password.
    let rows = audits(&main).await;
    assert_eq!(
        rows.iter()
            .map(|(event, _)| event.as_str())
            .collect::<Vec<_>>(),
        [
            "ADMIN_OPERATOR_KEY_PATH_CHANGE_ATTEMPTED",
            "ADMIN_OPERATOR_KEY_PATH_CHANGED"
        ]
    );
    for (_, payload) in &rows {
        let payload: serde_json::Value = serde_json::from_str(payload).expect("json payload");
        assert_eq!(payload["old_key_path"], OLD);
        assert_eq!(payload["new_key_path"], NEW);
        assert_eq!(payload["same_key_verified"], false);
        assert_eq!(payload["operator_id"], CASHIER);
        assert!(!payload.to_string().contains("the stored password"));
    }
}

#[tokio::test]
async fn when_the_old_file_is_still_there_the_two_are_checked_to_be_one_key() {
    let (_dir, main, secure) = register().await;
    let disk = Disk::with(&[(OLD, good()), (NEW, good())]);

    let outcome = change(&main, &secure, &disk, CASHIER, NEW)
        .await
        .expect("changed");

    assert!(outcome.changed && outcome.same_key_verified);
    assert_eq!(key_path_of(&secure, CASHIER).await, NEW);
    assert_eq!(audits(&main).await.len(), 2);
}

// ── what it refuses, writing nothing ─────────────────────────────────────────────────────────

/// Nothing changed and no audit row was written.
async fn untouched(main: &SqlitePool, secure: &SqlitePool) {
    assert_eq!(key_path_of(secure, CASHIER).await, OLD);
    assert!(audits(main).await.is_empty());
}

#[tokio::test]
async fn another_key_at_the_new_path_is_refused() {
    let (_dir, main, secure) = register().await;
    let disk = Disk::with(&[
        (OLD, good()),
        (NEW, File::Key(OTHER_CERT, now() + Duration::days(300))),
    ]);

    let err = change(&main, &secure, &disk, CASHIER, NEW)
        .await
        .expect_err("a different key");

    assert!(matches!(err, AdminError::OperatorKeyDiffers), "got {err:?}");
    assert_eq!(err.exit_code(), 64);
    untouched(&main, &secure).await;
}

#[tokio::test]
async fn a_new_path_whose_file_does_not_open_is_refused() {
    let (_dir, main, secure) = register().await;
    for (disk, reason) in [
        (Disk::with(&[(OLD, good())]), "FileNotFound"),
        (
            Disk::with(&[(OLD, good()), (NEW, File::Malformed)]),
            "Other",
        ),
    ] {
        let err = change(&main, &secure, &disk, CASHIER, NEW)
            .await
            .expect_err("does not open");
        match err {
            AdminError::MovedKeyNotUsable { reason: got } => assert_eq!(got, reason),
            other => panic!("got {other:?}"),
        }
        untouched(&main, &secure).await;
    }
}

#[tokio::test]
async fn a_key_that_needs_another_password_is_refused() {
    // Registered with a password the file at the new path does not open with.
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open_pool");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open_secure_pool");
    fn_cfg::insert(
        &main,
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: true,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .unwrap();
    add_operator(
        &main,
        &secure,
        AddOperatorInput {
            operator_id: CASHIER.into(),
            name: "Cashier".into(),
            key_path: OLD.into(),
            fiscal_number: FN.into(),
            password: zeroize::Zeroizing::new(b"some other password".to_vec()),
        },
    )
    .await
    .unwrap();
    let disk = Disk::with(&[(NEW, good())]);

    let err = change(&main, &secure, &disk, CASHIER, NEW)
        .await
        .expect_err("wrong password");

    assert_eq!(err.exit_code(), 64);
    assert!(
        err.to_string().contains("the path was NOT changed"),
        "{err}"
    );
    assert!(
        matches!(
            err,
            AdminError::MovedKeyNotUsable {
                reason: "WrongPassword"
            }
        ),
        "got {err:?}"
    );
    untouched(&main, &secure).await;
}

#[tokio::test]
async fn a_key_whose_certificate_has_expired_is_refused_and_one_second_left_is_enough() {
    let (_dir, main, secure) = register().await;

    for expired_at in [now(), now() - Duration::days(1)] {
        let disk = Disk::with(&[(NEW, File::Key(CERT, expired_at))]);
        let err = change(&main, &secure, &disk, CASHIER, NEW)
            .await
            .expect_err("expired");
        assert!(
            matches!(err, AdminError::MovedKeyExpired { .. }),
            "got {err:?}"
        );
        untouched(&main, &secure).await;
    }

    let disk = Disk::with(&[(NEW, File::Key(CERT, now() + Duration::seconds(1)))]);
    assert!(
        change(&main, &secure, &disk, CASHIER, NEW)
            .await
            .expect("still valid")
            .changed
    );
}

#[tokio::test]
async fn a_cashier_who_is_not_an_active_operator_of_the_register_is_refused() {
    let (_dir, main, secure) = register().await;
    let disk = Disk::with(&[(NEW, good())]);

    // Never registered.
    let err = change(&main, &secure, &disk, "2222222222", NEW)
        .await
        .expect_err("unknown cashier");
    assert!(
        matches!(&err, AdminError::OperatorNotRegistered(f) if f == FN),
        "got {err:?}"
    );
    assert_eq!(err.exit_code(), 64);

    // Registered on this register, but under another register's number.
    let err = set_operator_key_path(&main, &secure, &disk, "4000000002", CASHIER, NEW, now())
        .await
        .expect_err("another register");
    assert!(
        matches!(err, AdminError::OperatorNotRegistered(_)),
        "got {err:?}"
    );

    // Deactivated.
    sqlx::query("UPDATE operators SET is_active = 0")
        .execute(&secure)
        .await
        .unwrap();
    let err = change(&main, &secure, &disk, CASHIER, NEW)
        .await
        .expect_err("inactive");
    assert!(
        matches!(err, AdminError::OperatorNotRegistered(_)),
        "got {err:?}"
    );
    assert!(audits(&main).await.is_empty());
    assert!(
        disk.passwords_seen.lock().unwrap().is_empty(),
        "no key was opened for a stranger"
    );
}

#[tokio::test]
async fn empty_arguments_are_refused_before_anything_is_read() {
    let (_dir, main, secure) = register().await;
    let disk = Disk::with(&[(NEW, good())]);
    for (fiscal_number, inn, path, name) in [
        (FN, " ", NEW, "inn"),
        (FN, CASHIER, "", "key-path"),
        ("", CASHIER, NEW, "fn"),
    ] {
        let err = set_operator_key_path(&main, &secure, &disk, fiscal_number, inn, path, now())
            .await
            .expect_err("empty argument");
        assert!(
            matches!(err, AdminError::EmptyArgument(n) if n == name),
            "got {err:?}"
        );
    }
    untouched(&main, &secure).await;
}

// ── what it leaves alone ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_same_path_again_changes_nothing_and_writes_nothing() {
    let (_dir, main, secure) = register().await;
    let disk = Disk::with(&[(OLD, good())]);

    let outcome = change(&main, &secure, &disk, CASHIER, OLD)
        .await
        .expect("verified");

    assert!(!outcome.changed);
    assert!(outcome.same_key_verified);
    untouched(&main, &secure).await;
}

#[tokio::test]
async fn only_this_operators_path_moves_and_the_stored_password_stays() {
    let (_dir, main, secure) = register().await;
    add(&main, &secure, "2222222222", "/mnt/d/key/second.pfx").await;
    let before = ops_repo::find_active_operator(&secure, FN, CASHIER)
        .await
        .unwrap()
        .unwrap();
    let disk = Disk::with(&[(NEW, good())]);

    change(&main, &secure, &disk, CASHIER, NEW)
        .await
        .expect("changed");

    let after = ops_repo::find_active_operator(&secure, FN, CASHIER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.key_path, NEW);
    assert_eq!(
        (
            after.id,
            &after.key_pass_enc,
            after.is_primary,
            &after.name,
            &after.created_at
        ),
        (
            before.id,
            &before.key_pass_enc,
            before.is_primary,
            &before.name,
            &before.created_at
        )
    );
    assert_eq!(
        key_path_of(&secure, "2222222222").await,
        "/mnt/d/key/second.pfx"
    );
}

#[tokio::test]
async fn the_repository_changes_an_active_row_only() {
    let (_dir, _main, secure) = register().await;
    let row = ops_repo::find_active_operator(&secure, FN, CASHIER)
        .await
        .unwrap()
        .unwrap();

    assert!(ops_repo::set_key_path(&secure, row.id, NEW).await.unwrap());
    assert!(!ops_repo::set_key_path(&secure, row.id + 1000, NEW)
        .await
        .unwrap());

    sqlx::query("UPDATE operators SET is_active = 0")
        .execute(&secure)
        .await
        .unwrap();
    assert!(!ops_repo::set_key_path(&secure, row.id, OLD).await.unwrap());
    let path: String = sqlx::query_scalar("SELECT key_path FROM operators")
        .fetch_one(&secure)
        .await
        .unwrap();
    assert_eq!(path, NEW, "an inactive row keeps its path");
}
