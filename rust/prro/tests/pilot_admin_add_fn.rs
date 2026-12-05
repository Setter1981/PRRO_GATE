//! Pilot stand — `prro admin add-fn`: registering a fiscal number on a fresh install.
//!
//! Before this command the only way to create a `fiscal_number_config` row was hand-written
//! SQL, while `add-operator`, `bootstrap-defaults` and the ingress listener all require the
//! row to exist. These tests pin: the row and its audit trail; that the next provisioning
//! step is unblocked; and that every refusal is typed and writes nothing.

use std::path::Path;

use prro::admin_w4_z0::{add_fn, bootstrap_defaults, CfgAdminError};
use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config::{self as fn_cfg, NewFnConfig};
use prro::runtime::ingress::preflight::preflight_d1_slots;
use prro::App;
use sqlx::Row;

const FN: &str = "4000000001";

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

async fn boot(dir: &Path) -> App {
    let cfg = AppConfig::from_toml(&format!(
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
    ))
    .expect("parse cfg");
    App::boot(cfg).await.expect("boot")
}

fn new_fn() -> NewFnConfig {
    NewFnConfig {
        fiscal_number: FN.into(),
        tax_number: "13667753".into(),
        vat_payer_inn: Some("123456789012".into()),
        fiscal_mode: FiscalMode::Test,
        org_name: Some("ТОВ Тест".into()),
        point_name: Some("Магазин 1".into()),
        org_address: Some("м. Київ".into()),
        tsp_enabled: false,
        offline_enabled: true,
        national_check_enabled: false,
        min_offline_codes: 100,
        max_offline_codes: 500,
    }
}

async fn count(app: &App, sql: &str) -> i64 {
    sqlx::query(sql)
        .fetch_one(app.db())
        .await
        .expect("count")
        .get::<i64, _>(0)
}

async fn fn_rows(app: &App) -> i64 {
    count(app, "SELECT COUNT(*) FROM fiscal_number_config").await
}

async fn registered_audits(app: &App) -> i64 {
    count(
        app,
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'ADMIN_FN_REGISTERED'",
    )
    .await
}

#[tokio::test]
async fn add_fn_inserts_the_row_as_given_and_audits_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = boot(dir.path()).await;

    add_fn(app.db(), app.db_secure(), &new_fn())
        .await
        .expect("add-fn");

    let got = fn_cfg::get(app.db(), FN)
        .await
        .expect("read back")
        .expect("row exists");
    assert_eq!(got.fiscal_number, FN);
    assert_eq!(got.tax_number, "13667753");
    assert_eq!(got.vat_payer_inn.as_deref(), Some("123456789012"));
    assert_eq!(got.fiscal_mode, FiscalMode::Test);
    assert_eq!(got.org_name.as_deref(), Some("ТОВ Тест"));
    assert_eq!(got.point_name.as_deref(), Some("Магазин 1"));
    assert_eq!(got.org_address.as_deref(), Some("м. Київ"));
    assert!(!got.tsp_enabled);
    assert!(got.offline_enabled);
    assert!(!got.national_check_enabled);
    assert_eq!((got.min_offline_codes, got.max_offline_codes), (100, 500));

    let audit = sqlx::query(
        "SELECT entity_id, event_payload_json FROM audit_log WHERE event_type = 'ADMIN_FN_REGISTERED'",
    )
    .fetch_all(app.db())
    .await
    .expect("audit rows");
    assert_eq!(audit.len(), 1, "exactly one audit row");
    assert_eq!(audit[0].get::<String, _>("entity_id"), FN);
    let payload: serde_json::Value =
        serde_json::from_str(&audit[0].get::<String, _>("event_payload_json"))
            .expect("payload json");
    assert_eq!(payload["fn"], FN);
    assert_eq!(payload["tax_number"], "13667753");
    assert_eq!(payload["fiscal_mode"], "test");
    assert_eq!(payload["offline_enabled"], true);
    assert_eq!(payload["min_offline_codes"], 100);
    assert_eq!(payload["max_offline_codes"], 500);
}

/// The point of the command: what REFUSED an unknown FN now goes through — the per-FN
/// defaults are seeded (so the ingress listener's D1 boot preflight passes), and the
/// standalone recovery command stays idempotent on top of it.
#[tokio::test]
async fn add_fn_seeds_the_defaults_and_unblocks_the_next_steps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = boot(dir.path()).await;

    let before = bootstrap_defaults(app.db(), app.db_secure(), FN).await;
    assert!(
        matches!(before, Err(CfgAdminError::FiscalNumberNotInConfig(_))),
        "an unregistered FN is refused: {before:?}"
    );
    assert!(
        preflight_d1_slots(app.db_secure(), FN).await.is_err(),
        "no cash slot before add-fn"
    );

    add_fn(app.db(), app.db_secure(), &new_fn())
        .await
        .expect("add-fn");

    preflight_d1_slots(app.db_secure(), FN)
        .await
        .expect("add-fn seeds the D1 cash slot the listener preflight needs");
    bootstrap_defaults(app.db(), app.db_secure(), FN)
        .await
        .expect("bootstrap-defaults stays idempotent after add-fn");
    preflight_d1_slots(app.db_secure(), FN)
        .await
        .expect("still valid after the idempotent re-seed");
}

#[tokio::test]
async fn add_fn_refuses_a_duplicate_and_writes_nothing_more() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = boot(dir.path()).await;
    add_fn(app.db(), app.db_secure(), &new_fn())
        .await
        .expect("first add-fn");

    let mut second = new_fn();
    second.tax_number = "87654321".into();
    let err = add_fn(app.db(), app.db_secure(), &second)
        .await
        .expect_err("duplicate");

    assert!(
        matches!(&err, CfgAdminError::DuplicateFiscalNumber(f) if f == FN),
        "typed duplicate: {err:?}"
    );
    assert_eq!(err.exit_code(), 64, "a duplicate is a usage error");
    assert_eq!(fn_rows(&app).await, 1);
    assert_eq!(registered_audits(&app).await, 1);
    let got = fn_cfg::get(app.db(), FN).await.expect("read").expect("row");
    assert_eq!(got.tax_number, "13667753", "the first row is untouched");
}

/// Every malformed input is a typed refusal BEFORE any write.
#[tokio::test]
async fn add_fn_refuses_malformed_input_with_zero_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = boot(dir.path()).await;

    type Mutate = fn(&mut NewFnConfig);
    type Expect = fn(&CfgAdminError) -> bool;
    let cases: [(&str, Mutate, Expect); 11] = [
        (
            "fn 9 digits",
            |n| n.fiscal_number = "400000000".into(),
            |e| matches!(e, CfgAdminError::InvalidFiscalNumber(_)),
        ),
        (
            "fn 11 digits",
            |n| n.fiscal_number = "40000000011".into(),
            |e| matches!(e, CfgAdminError::InvalidFiscalNumber(_)),
        ),
        (
            "fn non-digit",
            |n| n.fiscal_number = "40000000A1".into(),
            |e| matches!(e, CfgAdminError::InvalidFiscalNumber(_)),
        ),
        (
            "tax number 7 digits",
            |n| n.tax_number = "1234567".into(),
            |e| matches!(e, CfgAdminError::InvalidTaxNumber(_)),
        ),
        (
            "tax number 13 digits",
            |n| n.tax_number = "1234567890123".into(),
            |e| matches!(e, CfgAdminError::InvalidTaxNumber(_)),
        ),
        (
            "tax number non-digit",
            |n| n.tax_number = "1366775X".into(),
            |e| matches!(e, CfgAdminError::InvalidTaxNumber(_)),
        ),
        (
            "vat inn 11 digits",
            |n| n.vat_payer_inn = Some("12345678901".into()),
            |e| matches!(e, CfgAdminError::InvalidVatPayerInn(_)),
        ),
        (
            "vat inn 13 digits",
            |n| n.vat_payer_inn = Some("1234567890123".into()),
            |e| matches!(e, CfgAdminError::InvalidVatPayerInn(_)),
        ),
        (
            "vat inn non-digit",
            |n| n.vat_payer_inn = Some("12345678901X".into()),
            |e| matches!(e, CfgAdminError::InvalidVatPayerInn(_)),
        ),
        (
            "negative min",
            |n| n.min_offline_codes = -1,
            |e| matches!(e, CfgAdminError::InvalidOfflineCodeRange(-1, 500)),
        ),
        (
            "max below min",
            |n| n.max_offline_codes = 99,
            |e| matches!(e, CfgAdminError::InvalidOfflineCodeRange(100, 99)),
        ),
    ];

    for (name, mutate, expect) in cases {
        let mut n = new_fn();
        mutate(&mut n);
        let err = add_fn(app.db(), app.db_secure(), &n)
            .await
            .expect_err(&format!("{name}: must be refused"));
        assert!(expect(&err), "{name}: wrong refusal {err:?}");
        assert_eq!(err.exit_code(), 64, "{name}: a usage error");
        assert_eq!(fn_rows(&app).await, 0, "{name}: no row written");
        assert_eq!(registered_audits(&app).await, 0, "{name}: no audit written");
    }
}

/// The boundaries the refusals above sit next to are ACCEPTED: 8- and 12-digit tax numbers,
/// no VAT INN, and `min == max`.
#[tokio::test]
async fn add_fn_accepts_the_boundary_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = boot(dir.path()).await;

    let mut a = new_fn();
    a.tax_number = "12345678".into();
    a.vat_payer_inn = None;
    a.min_offline_codes = 0;
    a.max_offline_codes = 0;
    add_fn(app.db(), app.db_secure(), &a)
        .await
        .expect("8-digit tax number");

    let mut b = new_fn();
    b.fiscal_number = "4000000002".into();
    b.tax_number = "123456789012".into();
    b.min_offline_codes = 7;
    b.max_offline_codes = 7;
    add_fn(app.db(), app.db_secure(), &b)
        .await
        .expect("12-digit tax number");

    assert_eq!(fn_rows(&app).await, 2);
}
