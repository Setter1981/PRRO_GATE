//! `prro admin add-operator` after migration 022: a register takes additional operators.
//!
//! The first operator registered on a register is its primary and its senior cashier; every
//! later one is additional — a cashier by default, a senior cashier with `--senior`. The
//! only duplicate left is the SAME cashier (INN) on the same register.

use prro::admin::{
    add_operator, add_operator_with_role, additional_operator_role, verify_operator_key,
    AddOperatorInput, AdminError,
};
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config as fn_cfg;
use prro::db::repositories::operators::{self as ops_repo, OperatorRole};
use prro::db::{open_pool, open_secure_pool};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

async fn pools() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open_pool");
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open_secure_pool");
    (dir, main, secure)
}

async fn seed_fn(pool: &SqlitePool, fn_id: &str) {
    fn_cfg::insert(
        pool,
        &fn_cfg::NewFnConfig {
            fiscal_number: fn_id.into(),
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
}

fn input(inn: &str, fn_id: &str) -> AddOperatorInput {
    AddOperatorInput {
        operator_id: inn.into(),
        name: format!("Cashier {inn}"),
        key_path: "/var/keys/cashier.dat".into(),
        fiscal_number: fn_id.into(),
        password: zeroize::Zeroizing::new(b"secret".to_vec()),
    }
}

async fn shape(pool: &SqlitePool) -> Vec<(String, String, bool, OperatorRole)> {
    ops_repo::list_all(pool)
        .await
        .expect("list_all")
        .into_iter()
        .map(|r| (r.fiscal_number, r.operator_id, r.is_primary, r.role))
        .collect()
}

async fn audits(pool: &SqlitePool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_first_operator_is_primary_and_senior_the_second_an_additional_cashier() {
    let (_d, main, secure) = pools().await;
    seed_fn(&main, FN).await;

    add_operator(&main, &secure, input("1111111111", FN))
        .await
        .expect("first operator");
    add_operator(&main, &secure, input("2222222222", FN))
        .await
        .expect("second operator — refused before migration 022");

    assert_eq!(
        shape(&secure).await,
        vec![
            (
                FN.to_string(),
                "1111111111".to_string(),
                true,
                OperatorRole::Senior
            ),
            (
                FN.to_string(),
                "2222222222".to_string(),
                false,
                OperatorRole::Cashier
            ),
        ]
    );
    assert_eq!(audits(&main, "ADMIN_OPERATOR_REGISTERED").await, 2);
}

#[tokio::test]
async fn senior_makes_an_additional_operator_a_senior_cashier() {
    let (_d, main, secure) = pools().await;
    seed_fn(&main, FN).await;

    add_operator(&main, &secure, input("1111111111", FN))
        .await
        .expect("first");
    add_operator_with_role(
        &main,
        &secure,
        input("2222222222", FN),
        OperatorRole::Senior,
    )
    .await
    .expect("an additional senior cashier");
    add_operator_with_role(
        &main,
        &secure,
        input("3333333333", FN),
        OperatorRole::Cashier,
    )
    .await
    .expect("an additional cashier");

    assert_eq!(
        shape(&secure).await,
        vec![
            (
                FN.to_string(),
                "1111111111".to_string(),
                true,
                OperatorRole::Senior
            ),
            (
                FN.to_string(),
                "2222222222".to_string(),
                false,
                OperatorRole::Senior
            ),
            (
                FN.to_string(),
                "3333333333".to_string(),
                false,
                OperatorRole::Cashier
            ),
        ]
    );
}

/// The flag's polarity, in the library function `main.rs` calls.
#[test]
fn the_senior_flag_maps_to_its_role() {
    assert_eq!(additional_operator_role(true), OperatorRole::Senior);
    assert_eq!(additional_operator_role(false), OperatorRole::Cashier);
}

#[tokio::test]
async fn the_same_cashier_twice_is_refused_and_writes_nothing() {
    let (_d, main, secure) = pools().await;
    seed_fn(&main, FN).await;
    add_operator(&main, &secure, input("1111111111", FN))
        .await
        .expect("first");
    add_operator(&main, &secure, input("2222222222", FN))
        .await
        .expect("second");
    let attempted_before = audits(&main, "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED").await;

    for dup in ["1111111111", "2222222222"] {
        let err = add_operator(&main, &secure, input(dup, FN))
            .await
            .expect_err("the same cashier again");
        match &err {
            AdminError::DuplicateActiveCashier(fn_id) => assert_eq!(fn_id, FN),
            other => panic!("{dup}: expected DuplicateActiveCashier, got: {other:?}"),
        }
        assert_eq!(err.exit_code(), 64, "a usage error");
    }

    assert_eq!(shape(&secure).await.len(), 2, "no third row");
    assert_eq!(
        audits(&main, "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED").await,
        attempted_before,
        "refused before any audit row — an input the operator fixes and retries"
    );
    assert_eq!(audits(&main, "ADMIN_OPERATOR_REGISTERED").await, 2);
}

#[tokio::test]
async fn the_same_cashier_may_work_on_two_registers() {
    let (_d, main, secure) = pools().await;
    seed_fn(&main, FN).await;
    seed_fn(&main, "4000000002").await;

    add_operator(&main, &secure, input("1111111111", FN))
        .await
        .expect("register 1");
    add_operator(&main, &secure, input("1111111111", "4000000002"))
        .await
        .expect("the same cashier on register 2");

    assert_eq!(
        shape(&secure).await,
        vec![
            (
                FN.to_string(),
                "1111111111".to_string(),
                true,
                OperatorRole::Senior
            ),
            (
                "4000000002".to_string(),
                "1111111111".to_string(),
                true,
                OperatorRole::Senior
            ),
        ],
        "primary on each"
    );
}

// ── "there is no operator without a key": the key is opened before anything is written ──

mod common;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use prro::crypto::session::SigningSession;
use prro::runtime::bindings::{KeyLoadFailure, OperatorKeyLoader};
use prro::services::write_path::stage_sign::SigningContext;

const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// What the stub loader does with the key it is asked to open.
enum Opens {
    ValidUntil(DateTime<Utc>),
    /// A stand-in session without a certificate date.
    Undated,
    Missing,
    WrongPassword,
    Malformed,
}

struct StubLoader(Opens);

#[async_trait]
impl OperatorKeyLoader for StubLoader {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let dated = |valid_to: Option<DateTime<Utc>>| {
            let mut ctx = common::det_signing_ctx_for(operator_id);
            ctx.session = match valid_to {
                Some(t) => SigningSession::new_for_test_valid_until(
                    operator_id.to_string(),
                    [7u8; 32],
                    FIXTURE_CERT_DER.to_vec(),
                    t,
                ),
                None => SigningSession::new_for_test(
                    operator_id.to_string(),
                    [7u8; 32],
                    FIXTURE_CERT_DER.to_vec(),
                ),
            };
            ctx
        };
        match &self.0 {
            Opens::ValidUntil(t) => Ok(dated(Some(*t))),
            Opens::Undated => Ok(dated(None)),
            Opens::Missing => Err(KeyLoadFailure::FileNotFound(PathBuf::from(key_path))),
            Opens::WrongPassword => Err(KeyLoadFailure::WrongPassword(PathBuf::from(key_path))),
            Opens::Malformed => Err(KeyLoadFailure::Other("not a container".to_string())),
        }
    }
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

async fn verify(opens: Opens, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, AdminError> {
    verify_operator_key(
        &StubLoader(opens),
        "1111111111",
        "/var/keys/cashier.dat",
        b"secret",
        now,
    )
    .await
}

#[tokio::test]
async fn a_key_that_opens_is_accepted_and_its_end_date_reported() {
    let now = at("2026-12-06T10:00:00Z");
    let until = now + Duration::days(200);
    assert_eq!(
        verify(Opens::ValidUntil(until), now).await.unwrap(),
        Some(until)
    );
    // One second of validity left is still a key that opens today.
    let barely = now + Duration::seconds(1);
    assert_eq!(
        verify(Opens::ValidUntil(barely), now).await.unwrap(),
        Some(barely)
    );
    assert_eq!(verify(Opens::Undated, now).await.unwrap(), None);
}

#[tokio::test]
async fn a_key_that_cannot_be_opened_is_refused_with_its_reason() {
    let now = at("2026-12-06T10:00:00Z");
    for (opens, reason) in [
        (Opens::Missing, "FileNotFound"),
        (Opens::WrongPassword, "WrongPassword"),
        (Opens::Malformed, "Other"),
    ] {
        let err = verify(opens, now).await.expect_err("must be refused");
        match &err {
            AdminError::OperatorKeyNotUsable { reason: got } => assert_eq!(*got, reason),
            other => panic!("{reason}: expected OperatorKeyNotUsable, got {other:?}"),
        }
        assert_eq!(err.exit_code(), 64, "{reason}: a usage error");
        assert!(
            err.to_string().contains(reason) && err.to_string().contains("NOT registered"),
            "{err}"
        );
    }
}

#[tokio::test]
async fn an_expired_key_is_refused() {
    let now = at("2026-12-06T10:00:00Z");
    for expired in [now - Duration::days(1), now] {
        let err = verify(Opens::ValidUntil(expired), now)
            .await
            .expect_err("an expired certificate");
        match &err {
            AdminError::OperatorKeyExpired { valid_to } => assert_eq!(
                valid_to,
                &expired.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
            other => panic!("expected OperatorKeyExpired, got {other:?}"),
        }
        assert_eq!(err.exit_code(), 64);
    }
}
