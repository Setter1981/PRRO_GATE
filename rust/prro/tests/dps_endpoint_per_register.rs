//! A tax-service address per register (`BindingsRegistry::with_route_for`,
//! `endpoint_of`): the TEST registers of a gateway whose main address is a production one
//! get their own channel, and every per-register consumer (the write path, the background
//! loops) already takes its channel from the register's binding.
//!
//! Which register goes where is decided by `runtime::environment_guard::route`
//! (`tests/environment_guard.rs`); the connection probes that follow the address are in
//! `tests/auto_offline_entry.rs` and `tests/auto_replenish.rs`.

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::operators as ops_repo;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::error::DpsError;
use prro::App;

use common::StubDpsChannel;

const TEST_FN: &str = "4000000001";
const PROD_FN: &str = "4000000007";
const KEYLESS_FN: &str = "4000000009";

struct TestKeys;
#[async_trait]
impl OperatorKeyLoader for TestKeys {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(common::det_signing_ctx_for(operator_id))
    }
}

async fn boot() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("r.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    (dir, app)
}

async fn register(app: &App, fiscal_number: &str, fiscal_mode: FiscalMode, with_key: bool) {
    fn_repo::insert(
        app.db(),
        &NewFnConfig {
            fiscal_number: fiscal_number.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .unwrap();
    if with_key {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: format!("30{fiscal_number}"),
                fiscal_number: fiscal_number.into(),
                name: "cashier".into(),
                key_path: "/nowhere/key.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").expect("encode"),
            },
        )
        .await
        .unwrap();
    }
}

fn channel() -> Arc<dyn DpsChannel> {
    Arc::new(StubDpsChannel::new(Err(DpsError::Transport(
        "not used".into(),
    ))))
}

fn same(a: &Arc<dyn DpsChannel>, b: &Arc<dyn DpsChannel>) -> bool {
    Arc::ptr_eq(a, b)
}

#[tokio::test]
async fn the_routed_registers_get_the_other_channel_and_the_rest_keep_the_main_one() {
    let (_dir, app) = boot().await;
    register(&app, TEST_FN, FiscalMode::Test, true).await;
    register(&app, PROD_FN, FiscalMode::Prod, true).await;
    register(&app, KEYLESS_FN, FiscalMode::Test, false).await;
    let main = channel();
    let test = channel();

    let registry =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), Arc::clone(&main), &TestKeys)
            .await
            .unwrap()
            .with_main_endpoint("https://fiscal.prod.invalid:443")
            .with_route_for(
                &[TEST_FN.to_string(), KEYLESS_FN.to_string()],
                Arc::clone(&test),
                "http://127.0.0.1:50051",
            );

    assert!(same(&registry.get(TEST_FN).unwrap().dps, &test));
    assert!(!same(&registry.get(TEST_FN).unwrap().dps, &main));
    assert!(same(&registry.get(PROD_FN).unwrap().dps, &main));
    assert_eq!(
        registry.endpoint_of(TEST_FN),
        Some("http://127.0.0.1:50051")
    );
    assert_eq!(
        registry.endpoint_of(PROD_FN),
        Some("https://fiscal.prod.invalid:443")
    );
    // A routed register without a loaded key has no binding, but its address is known.
    assert!(registry.get(KEYLESS_FN).is_none());
    assert_eq!(
        registry.endpoint_of(KEYLESS_FN),
        Some("http://127.0.0.1:50051")
    );
}

#[tokio::test]
async fn without_a_route_every_register_shares_the_one_channel_as_before() {
    let (_dir, app) = boot().await;
    register(&app, TEST_FN, FiscalMode::Test, true).await;
    register(&app, PROD_FN, FiscalMode::Prod, true).await;
    let main = channel();

    let built =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), Arc::clone(&main), &TestKeys)
            .await
            .unwrap();
    // Nothing recorded yet: the address is simply not known.
    assert_eq!(built.endpoint_of(TEST_FN), None);

    let registry = built.with_main_endpoint("http://127.0.0.1:50051");
    assert!(same(&registry.get(TEST_FN).unwrap().dps, &main));
    assert!(same(&registry.get(PROD_FN).unwrap().dps, &main));
    assert_eq!(
        registry.endpoint_of(TEST_FN),
        Some("http://127.0.0.1:50051")
    );
    assert_eq!(
        registry.endpoint_of(PROD_FN),
        Some("http://127.0.0.1:50051")
    );
    assert_eq!(
        registry.endpoint_of("4999999999"),
        Some("http://127.0.0.1:50051"),
        "an unknown register would talk to the main address"
    );
}

// ── as the service builds it ────────────────────────────────────────────────

#[tokio::test]
async fn the_service_binds_the_test_registers_to_their_own_channel() {
    let (_dir, app) = boot().await;
    register(&app, TEST_FN, FiscalMode::Test, true).await;
    register(&app, PROD_FN, FiscalMode::Prod, true).await;
    let main = channel();
    let test = channel();

    let registry = prro::runtime::supervisor::build_routed_registry(
        &app,
        "https://fiscal.prod.invalid:443",
        Arc::clone(&main),
        Some((
            "http://127.0.0.1:50051".to_string(),
            vec![TEST_FN.to_string()],
            Arc::clone(&test),
        )),
        &TestKeys,
    )
    .await
    .unwrap();

    assert!(same(&registry.get(TEST_FN).unwrap().dps, &test));
    assert!(same(&registry.get(PROD_FN).unwrap().dps, &main));
    assert_eq!(
        registry.endpoint_of(TEST_FN),
        Some("http://127.0.0.1:50051")
    );
    assert_eq!(
        registry.endpoint_of(PROD_FN),
        Some("https://fiscal.prod.invalid:443")
    );
}

#[tokio::test]
async fn without_a_test_route_the_service_binds_every_register_to_the_main_channel() {
    let (_dir, app) = boot().await;
    register(&app, TEST_FN, FiscalMode::Test, true).await;
    let main = channel();

    let registry = prro::runtime::supervisor::build_routed_registry(
        &app,
        "http://127.0.0.1:50051",
        Arc::clone(&main),
        None,
        &TestKeys,
    )
    .await
    .unwrap();

    assert!(same(&registry.get(TEST_FN).unwrap().dps, &main));
    assert_eq!(
        registry.endpoint_of(TEST_FN),
        Some("http://127.0.0.1:50051")
    );
}
