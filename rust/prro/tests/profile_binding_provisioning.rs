//! A register added with the documented commands must be able to fiscalize.
//!
//! Found by the first live cycle through the real binary (2026-12-06): after `admin add-fn` +
//! `admin add-operator` every request answered `500 MISSING_PROFILE_BINDING`. Nothing in the
//! service wrote the register's backend / transport binding — `node_state.backend_profile_id`
//! and `transport_profile_id` stayed NULL, and the write path refuses a register without them
//! (`stage_acquire`, step 3b). The tests had been writing the two labels by hand.
//!
//! These tests pin the one writer, `profile_bindings::ensure`, and its two callers — `add-fn`
//! and boot — including the rule that makes it safe to call at every start: it only fills, it
//! never changes a binding that exists.

use std::path::Path;

use prro::admin_w4_z0::add_fn;
use prro::config::AppConfig;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::NewFnConfig;
use prro::db::repositories::node_state;
use prro::db::repositories::profile_bindings::{
    ensure, transport_for, Ensured, BACKEND_DPS_PRRO, TRANSPORT_CABINET_PROD,
    TRANSPORT_CABINET_TEST,
};
use prro::App;

const FN: &str = "4000000001";
const OTHER_FN: &str = "4000000002";

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

async fn boot(dir: &Path) -> App {
    let cfg = AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\nsecure_db_path = \"{}\"\n\n\
         [admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
        slashes(&dir.join("main.db")),
        slashes(&dir.join("secure.db")),
    ))
    .expect("parse cfg");
    App::boot(cfg).await.expect("boot")
}

fn register(fiscal_number: &str, fiscal_mode: FiscalMode) -> NewFnConfig {
    NewFnConfig {
        fiscal_number: fiscal_number.into(),
        tax_number: "13667753".into(),
        vat_payer_inn: None,
        fiscal_mode,
        org_name: None,
        point_name: None,
        org_address: None,
        tsp_enabled: false,
        offline_enabled: true,
        national_check_enabled: false,
        min_offline_codes: 100,
        max_offline_codes: 500,
    }
}

/// A register row and nothing else — the state BEFORE any binding is written.
async fn bare_register(app: &App, fiscal_number: &str, mode: &str) {
    sqlx::query("INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) VALUES (?, '13667753', ?)")
        .bind(fiscal_number)
        .bind(mode)
        .execute(app.db())
        .await
        .expect("seed register");
}

async fn node_binding(app: &App, fiscal_number: &str) -> Option<(Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT backend_profile_id, transport_profile_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(app.db())
    .await
    .expect("read node_state")
}

async fn recorded_binding(app: &App, fiscal_number: &str) -> Option<(String, String)> {
    sqlx::query_as("SELECT backend_profile_id, transport_profile_id FROM prro_bindings WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_optional(app.db())
        .await
        .expect("read prro_bindings")
}

async fn rows(app: &App, sql: &str) -> Vec<(String, String, i64)> {
    sqlx::query_as(sql).fetch_all(app.db()).await.expect("rows")
}

async fn count(app: &App, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(app.db())
        .await
        .expect("count")
}

fn bound(backend: &str, transport: &str) -> Option<(Option<String>, Option<String>)> {
    Some((Some(backend.to_owned()), Some(transport.to_owned())))
}

// ── the documented path: add-fn, then start ──────────────────────────────────────────────────

#[tokio::test]
async fn add_fn_records_the_binding_and_the_next_start_gives_it_to_the_register() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;

    add_fn(app.db(), app.db_secure(), &register(FN, FiscalMode::Test))
        .await
        .expect("add-fn");

    // Recorded at once — the register is not running yet, so there is no node_state row.
    assert_eq!(
        recorded_binding(&app, FN).await,
        Some((
            BACKEND_DPS_PRRO.to_owned(),
            TRANSPORT_CABINET_TEST.to_owned()
        ))
    );
    assert_eq!(node_binding(&app, FN).await, None);
    assert_eq!(
        rows(
            &app,
            "SELECT backend_profile_id, kind, 0 FROM backend_profiles"
        )
        .await,
        [("dps-prro".to_owned(), "DPS_PRRO".to_owned(), 0)]
    );
    assert_eq!(
        rows(
            &app,
            "SELECT transport_profile_id, channel_kind, test_mode FROM transport_profiles"
        )
        .await,
        [("grpc-cabinet-test".to_owned(), "grpc_cabinet".to_owned(), 1)]
    );

    // The start: boot reconciliation creates the register's state — WITH the binding, which is
    // exactly what the write path's step 3b requires.
    app.reconcile_pending().await.expect("boot reconciliation");

    assert_eq!(
        node_binding(&app, FN).await,
        bound("dps-prro", "grpc-cabinet-test")
    );
}

#[tokio::test]
async fn a_production_register_is_bound_to_the_production_transport() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    add_fn(app.db(), app.db_secure(), &register(FN, FiscalMode::Prod))
        .await
        .expect("add-fn");
    add_fn(
        app.db(),
        app.db_secure(),
        &register(OTHER_FN, FiscalMode::Test),
    )
    .await
    .expect("add-fn");

    app.reconcile_pending().await.expect("boot reconciliation");

    assert_eq!(
        node_binding(&app, FN).await,
        bound("dps-prro", "grpc-cabinet-prod")
    );
    assert_eq!(
        node_binding(&app, OTHER_FN).await,
        bound("dps-prro", "grpc-cabinet-test")
    );
    // One backend row shared by both; one transport row per mode, flagged as such.
    assert_eq!(count(&app, "backend_profiles").await, 1);
    assert_eq!(
        rows(&app, "SELECT transport_profile_id, channel_kind, test_mode FROM transport_profiles ORDER BY 1").await,
        [
            ("grpc-cabinet-prod".to_owned(), "grpc_cabinet".to_owned(), 0),
            ("grpc-cabinet-test".to_owned(), "grpc_cabinet".to_owned(), 1),
        ]
    );
    // Each row says in words which registers it is for — what an operator reading the
    // table sees.
    assert_eq!(
        rows(
            &app,
            "SELECT transport_profile_id, name, test_mode FROM transport_profiles ORDER BY 1"
        )
        .await,
        [
            (
                "grpc-cabinet-prod".to_owned(),
                "DPS gRPC, production registers".to_owned(),
                0
            ),
            (
                "grpc-cabinet-test".to_owned(),
                "DPS gRPC, test registers".to_owned(),
                1
            ),
        ]
    );
    assert_eq!(
        rows(
            &app,
            "SELECT backend_profile_id, name, 0 FROM backend_profiles"
        )
        .await,
        [(
            "dps-prro".to_owned(),
            "DPS PRRO fiscal server".to_owned(),
            0
        )]
    );
    assert_eq!(transport_for(FiscalMode::Prod), TRANSPORT_CABINET_PROD);
    assert_eq!(transport_for(FiscalMode::Test), TRANSPORT_CABINET_TEST);
}

#[tokio::test]
async fn a_register_provisioned_before_bindings_were_written_is_repaired_by_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    // The database a pre-fix `add-fn` + first start left behind: the register, its state row
    // with both columns empty, and no binding anywhere.
    bare_register(&app, FN, "test").await;
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    assert_eq!(node_binding(&app, FN).await, Some((None, None)));
    assert_eq!(count(&app, "prro_bindings").await, 0);

    app.reconcile_pending().await.expect("boot reconciliation");

    assert_eq!(
        node_binding(&app, FN).await,
        bound("dps-prro", "grpc-cabinet-test")
    );
    assert_eq!(
        recorded_binding(&app, FN).await,
        Some(("dps-prro".to_owned(), "grpc-cabinet-test".to_owned()))
    );
    // A second start changes nothing.
    app.reconcile_pending()
        .await
        .expect("second boot reconciliation");
    assert_eq!(
        node_binding(&app, FN).await,
        bound("dps-prro", "grpc-cabinet-test")
    );
    assert_eq!(count(&app, "prro_bindings").await, 1);
    assert_eq!(count(&app, "transport_profiles").await, 1);
}

// ── `ensure` only fills ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ensure_reports_each_step_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    bare_register(&app, FN, "test").await;

    // No state row yet: the binding is recorded for later.
    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Test).await.unwrap(),
        Ensured::Recorded
    );
    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Test).await.unwrap(),
        Ensured::Recorded
    );
    assert_eq!(count(&app, "prro_bindings").await, 1);

    // The state row appears, empty: it is filled, once.
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Test).await.unwrap(),
        Ensured::Filled
    );
    assert_eq!(
        node_binding(&app, FN).await,
        bound("dps-prro", "grpc-cabinet-test")
    );
    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Test).await.unwrap(),
        Ensured::AlreadyBound
    );
}

#[tokio::test]
async fn a_register_that_already_names_its_profiles_is_never_touched() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    bare_register(&app, FN, "test").await;
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Opened, 7)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET backend_profile_id = 'b1', transport_profile_id = 't1' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();

    // Even asked with the OTHER mode — the channel of a working register is not this
    // function's to change (invariant 3: no channel switch with an open shift).
    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Prod).await.unwrap(),
        Ensured::AlreadyBound
    );

    assert_eq!(node_binding(&app, FN).await, bound("b1", "t1"));
    // …and nothing was written anywhere else either.
    assert_eq!(count(&app, "prro_bindings").await, 0);
    assert_eq!(count(&app, "backend_profiles").await, 0);
    assert_eq!(count(&app, "transport_profiles").await, 0);
}

#[tokio::test]
async fn a_half_bound_register_is_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    for (fiscal_number, column) in [
        (FN, "backend_profile_id"),
        (OTHER_FN, "transport_profile_id"),
    ] {
        bare_register(&app, fiscal_number, "test").await;
        node_state::upsert_initial(
            app.db(),
            fiscal_number,
            NodeMode::Online,
            ShiftState::Closed,
            1,
        )
        .await
        .unwrap();
        sqlx::query(&format!(
            "UPDATE node_state SET {column} = 'x' WHERE fiscal_number = ?"
        ))
        .bind(fiscal_number)
        .execute(app.db())
        .await
        .unwrap();

        assert_eq!(
            ensure(app.db(), fiscal_number, FiscalMode::Test)
                .await
                .unwrap(),
            Ensured::Inconsistent
        );
    }
    assert_eq!(
        node_binding(&app, FN).await,
        Some((Some("x".to_owned()), None))
    );
    assert_eq!(
        node_binding(&app, OTHER_FN).await,
        Some((None, Some("x".to_owned())))
    );
    assert_eq!(count(&app, "prro_bindings").await, 0);
}

#[tokio::test]
async fn a_binding_recorded_earlier_wins_over_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    bare_register(&app, FN, "test").await;
    // An operator bound this register to another transport before it ever ran.
    sqlx::query("INSERT INTO backend_profiles(backend_profile_id, name, kind) VALUES ('custom-backend', 'x', 'OTHER')")
        .execute(app.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO transport_profiles(transport_profile_id, name, channel_kind, test_mode) VALUES ('custom-transport', 'x', 'sidecar_v2', 1)")
        .execute(app.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO prro_bindings(fiscal_number, backend_profile_id, transport_profile_id) VALUES (?, 'custom-backend', 'custom-transport')")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();

    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Test).await.unwrap(),
        Ensured::Filled
    );

    assert_eq!(
        node_binding(&app, FN).await,
        bound("custom-backend", "custom-transport")
    );
    assert_eq!(
        recorded_binding(&app, FN).await,
        Some(("custom-backend".to_owned(), "custom-transport".to_owned()))
    );
}

#[tokio::test]
async fn one_registers_binding_does_not_spill_onto_another() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path()).await;
    for fiscal_number in [FN, OTHER_FN] {
        bare_register(&app, fiscal_number, "test").await;
        node_state::upsert_initial(
            app.db(),
            fiscal_number,
            NodeMode::Online,
            ShiftState::Closed,
            1,
        )
        .await
        .unwrap();
    }

    assert_eq!(
        ensure(app.db(), FN, FiscalMode::Test).await.unwrap(),
        Ensured::Filled
    );

    assert_eq!(
        node_binding(&app, FN).await,
        bound("dps-prro", "grpc-cabinet-test")
    );
    assert_eq!(node_binding(&app, OTHER_FN).await, Some((None, None)));
    assert_eq!(recorded_binding(&app, OTHER_FN).await, None);
}
