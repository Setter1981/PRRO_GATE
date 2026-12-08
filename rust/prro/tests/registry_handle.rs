//! A registry that can be replaced while the service runs (`runtime::bindings::RegistryHandle`).
//!
//! The registry itself is still built whole and never edited; what can change is which
//! registry is current. The write path asks the handle once per request and keeps that
//! registry to the request's end; a registry published later is what the NEXT request
//! sees. (Nothing publishes one in production yet: this is the plumbing for adding a
//! cashier or a register without stopping the service.)
#![allow(dead_code, unused_imports)]

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::offline_sync::auto_entry::{DpsReachability, TcpReachability};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000023";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// The shift-open anchor: SHIFT_OPEN carries this business_ts. All clocks below
// are placed relative to it so the 24h shift budget is deterministic.
const OPEN_TS: &str = "2026-07-07T12:00:00Z";
// A clock 30min after open — every budget is comfortably UNDER its limit.
const CLOCK_FRESH: &str = "2026-07-07T12:30:00Z";

fn cfg_toml(db_path: &str) -> String {
    format!(
        r#"
app_name = "prro"
version  = "0.1.0"

[database]
db_path = "{db_path}"
secure_db_path = "{db_path}_secure"

[admin_ui]
enabled = false
listen  = "127.0.0.1:8445"
"#
    )
}

async fn boot_app() -> App {
    boot_app_with("").await
}

/// Boot with extra config sections appended.
async fn boot_app_with(extra: &str) -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("auto_entry.db");
    std::mem::forget(dir);
    let toml_text =
        cfg_toml(&db_path.display().to_string().replace('\\', "/")) + "\n" + extra + "\n";
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    App::boot(cfg).await.unwrap()
}

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

fn fn_config() -> fn_cfg::NewFnConfig {
    fn_cfg::NewFnConfig {
        fiscal_number: FN.into(),
        tax_number: "12345678".into(),
        vat_payer_inn: None,
        fiscal_mode: FiscalMode::Test,
        org_name: None,
        point_name: None,
        org_address: None,
        tsp_enabled: false,
        offline_enabled: true,
        national_check_enabled: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
}

async fn build_registry(app: &App, dps: Arc<dyn DpsChannel>) -> BindingsRegistry {
    fn_cfg::insert(app.db(), &fn_config())
        .await
        .expect("seed FN config");
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k1.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
        },
    )
    .await
    .expect("seed operator");
    BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db")
}

async fn seed_boot_baseline(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(pool)
    .await
    .unwrap();
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

fn shift_open_only_dps() -> Arc<dyn DpsChannel> {
    Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    )
}

fn entry(op: &str, payload: &str, idem: &str, total: Option<i64>) -> NewInboxEntry {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
    NewInboxEntry {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some(OPEN_TS.into()),
        total_sum_kop: total,
    }
}

/// Insert the inbox row and return it, so a test can drive the SAME request twice.
async fn inbox_row(pool: &SqlitePool, e: NewInboxEntry) -> InboxRow {
    match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    }
}

// ── the handle ─────────────────────────────────────────────────────────────

use prro::runtime::bindings::{registry_channel, RegistryHandle};

/// A registry with nobody in it, over the same database.
async fn empty_registry(app: &App, dps: Arc<dyn DpsChannel>) -> BindingsRegistry {
    BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db")
}

#[tokio::test]
async fn a_registry_taken_before_a_publish_stays_what_it_was() {
    let app = boot_app().await;
    let dps = shift_open_only_dps();
    let empty = Arc::new(empty_registry(&app, dps.clone()).await);
    let full = Arc::new(build_registry(&app, dps).await);
    let (publisher, handle) = registry_channel(Arc::clone(&empty));
    let other_reader = handle.clone();

    let before = handle.current();
    assert!(before.get(FN).is_none());

    publisher.publish(Arc::clone(&full));

    // What was taken before is unchanged; what is taken now is the new one - for every
    // reader of the handle.
    assert!(before.get(FN).is_none());
    assert!(Arc::ptr_eq(&before, &empty));
    assert!(handle.current().get(FN).is_some());
    assert!(Arc::ptr_eq(&other_reader.current(), &full));
}

#[tokio::test]
async fn a_fixed_handle_keeps_its_registry() {
    let app = boot_app().await;
    let registry = Arc::new(build_registry(&app, shift_open_only_dps()).await);

    let handle = RegistryHandle::fixed(Arc::clone(&registry));

    assert!(Arc::ptr_eq(&handle.current(), &registry));
    assert!(Arc::ptr_eq(&handle.clone().current(), &registry));
}

#[tokio::test]
async fn the_write_path_serves_a_register_from_the_request_after_it_is_published() {
    let app = boot_app().await;
    let dps = shift_open_only_dps();
    let empty = Arc::new(empty_registry(&app, dps.clone()).await);
    let (publisher, handle) = registry_channel(empty);
    let wp = InlineWritePath::new_live(
        app.clone(),
        handle,
        Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
    );
    // The register and its cashier are added while the "service" is up …
    let full = Arc::new(build_registry(&app, dps).await);
    seed_boot_baseline(app.db()).await;

    // … but until the registry that has them is published, the register is not served.
    let early = inbox_row(
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rh-early", None),
    )
    .await;
    match wp.fiscalize(&early).await {
        Err(FiscalError::Internal { code, .. }) => {
            assert_eq!(code, "MISSING_PROFILE_BINDING")
        }
        other => panic!("expected the register to be unknown, got {other:?}"),
    }

    publisher.publish(full);

    // The very next request is served, by the same write path object.
    let later = inbox_row(
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-rh-later", None),
    )
    .await;
    let served = wp.fiscalize(&later).await;
    assert!(served.is_ok(), "{served:?}");
}
