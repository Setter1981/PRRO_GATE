//! A register added while the service runs is brought up without a restart
//! (`runtime::registry_reload`, `App::bring_up_fn`).
//!
//! What is pinned: WHICH late register may be brought up (fresh, of the kind of its address,
//! with a channel the service has, with a cashier whose key loads, with payment slots that
//! pass the preflight) and in which order that is checked; that a late TEST register is
//! never bound to the main channel; that nothing is touched for a register left out; that a
//! register is brought up once; and that what it gets is what a start gives it.

mod common;

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{node_state, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
    RegistryPublisher,
};
use prro::runtime::coding::Coding;
use prro::runtime::environment_guard::demo_endpoint;
use prro::runtime::registry_reload::{
    classify_late, fingerprint, reload_and_publish, reload_and_publish_with_known,
    spawn_watch_loop, LateRegister, Reloader,
};
use prro::services::offline_sync::auto_replenish::{EVENT_ATTEMPT, EVENT_GRANTED};
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::OfflineCodesResponse;
use prro::transports::dps::error::DpsError;
use prro::App;

use common::scripted_dps::{DpsCall, ScriptedDps};
use common::StubDpsChannel;

const FN: &str = "4000000001";
const LATE_FN: &str = "4000000003";
const PRIMARY: &str = "3000000001";
const LATE_OP: &str = "3000000003";

/// A loopback address: a test one. The main address of a TEST gateway.
const TEST_GATEWAY: &str = "http://127.0.0.1:1";
/// Not a test address: possibly production. The main address of a PRODUCTION gateway.
const PROD_GATEWAY: &str = "https://fiscal.prod.invalid:443";
/// The TEST registers' own address on a production gateway.
const TEST_ADDRESS: &str = "http://127.0.0.1:2";

/// A real DER certificate: the register's identity for the tax service (`build_fn_sign`) is
/// signed over it, as the boot does.
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ── the classification (pure) ──────────────────────────────────────────────

#[test]
fn a_register_with_history_needs_a_restart_whatever_else_holds() {
    // History is looked at FIRST: each of these would otherwise be another outcome.
    for (mode, endpoint, test_channel) in [
        (FiscalMode::Test, TEST_GATEWAY, None),
        (FiscalMode::Prod, TEST_GATEWAY, None),
        (FiscalMode::Test, PROD_GATEWAY, None),
        (FiscalMode::Test, PROD_GATEWAY, Some(TEST_ADDRESS)),
        (FiscalMode::Prod, "not an address", None),
    ] {
        assert_eq!(
            classify_late(LATE_FN, mode, true, endpoint, test_channel),
            LateRegister::HasHistory,
            "{mode:?} {endpoint} {test_channel:?}"
        );
    }
}

#[test]
fn a_register_and_an_address_not_of_one_kind_is_a_mismatch() {
    // A production register on a gateway whose main address is a test one.
    match classify_late(LATE_FN, FiscalMode::Prod, false, TEST_GATEWAY, None) {
        LateRegister::WrongKindOfAddress(error) => {
            assert!(error.contains("PRODUCTION"), "{error}");
            assert!(error.contains(LATE_FN), "{error}");
        }
        other => panic!("expected a mismatch, got {other:?}"),
    }
    // The address cannot be read.
    assert!(matches!(
        classify_late(LATE_FN, FiscalMode::Prod, false, "not an address", None),
        LateRegister::WrongKindOfAddress(_)
    ));
    // The address is checked BEFORE the channel: a test register whose "test channel" is
    // not a test address is a mismatch, not a missing channel.
    assert!(matches!(
        classify_late(
            LATE_FN,
            FiscalMode::Test,
            false,
            PROD_GATEWAY,
            Some("https://another.prod.invalid:443")
        ),
        LateRegister::WrongKindOfAddress(_)
    ));
}

#[test]
fn a_test_register_on_a_production_gateway_needs_the_test_channel() {
    assert_eq!(
        classify_late(LATE_FN, FiscalMode::Test, false, PROD_GATEWAY, None),
        LateRegister::NeedsTestChannel(demo_endpoint())
    );
    assert_eq!(
        classify_late(
            LATE_FN,
            FiscalMode::Test,
            false,
            PROD_GATEWAY,
            Some(TEST_ADDRESS)
        ),
        LateRegister::Candidate {
            on_test_channel: true
        }
    );
}

#[test]
fn a_register_of_the_kind_of_the_main_address_goes_on_the_main_channel() {
    for (mode, endpoint, test_channel) in [
        (FiscalMode::Test, TEST_GATEWAY, None),
        (FiscalMode::Prod, PROD_GATEWAY, None),
        (FiscalMode::Prod, PROD_GATEWAY, Some(TEST_ADDRESS)),
    ] {
        assert_eq!(
            classify_late(LATE_FN, mode, false, endpoint, test_channel),
            LateRegister::Candidate {
                on_test_channel: false
            },
            "{mode:?} {endpoint} {test_channel:?}"
        );
    }
}

// ── against a database ─────────────────────────────────────────────────────

/// Every key loads, over a real certificate.
#[derive(Default)]
struct Keys;

#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = common::det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

struct Stand {
    _dir: tempfile::TempDir,
    app: App,
    keys: Arc<Keys>,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    key_dir: std::path::PathBuf,
    /// The main channel the service has.
    main: Arc<dyn DpsChannel>,
    built_from: String,
}

fn config_row(fiscal_number: &str, mode: FiscalMode) -> NewFnConfig {
    NewFnConfig {
        fiscal_number: fiscal_number.into(),
        tax_number: "12345678".into(),
        vat_payer_inn: None,
        fiscal_mode: mode,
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

async fn operator_in(app: &App, key_dir: &Path, fiscal_number: &str, operator_id: &str) {
    let key_path = key_dir.join(format!("{fiscal_number}-{operator_id}.dat"));
    std::fs::write(&key_path, b"key").unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: operator_id.into(),
            fiscal_number: fiscal_number.into(),
            name: operator_id.into(),
            key_path: key_path.display().to_string(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode"),
        },
    )
    .await
    .unwrap();
}

/// What `prro admin add-fn` writes: the config row and the register's defaults (its
/// payment slots among them). No `node_state` row — the register is fresh.
async fn add_fn(app: &App, fiscal_number: &str, mode: FiscalMode) {
    fn_repo::insert(app.db(), &config_row(fiscal_number, mode))
        .await
        .unwrap();
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fiscal_number)
        .await
        .unwrap();
}

/// A late register as the settings commands leave it: `add-fn` + `add-operator`.
async fn add_register(s: &Stand, fiscal_number: &str, mode: FiscalMode) {
    add_fn(&s.app, fiscal_number, mode).await;
    operator_in(&s.app, &s.key_dir, fiscal_number, LATE_OP).await;
}

fn channel() -> Arc<dyn DpsChannel> {
    Arc::new(StubDpsChannel::new(Err(DpsError::Transport(
        "not used".into(),
    ))))
}

async fn boot_app(dir: &Path) -> App {
    boot_app_with(dir, "").await
}

/// [`boot_app`] with more config appended.
async fn boot_app_with(dir: &Path, extra: &str) -> App {
    let db = dir.join("r.db").display().to_string().replace('\\', "/");
    App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n\
             {extra}"
        ))
        .unwrap(),
    )
    .await
    .unwrap()
}

/// A service "at start": `FN` (of `fn_mode`) with its primary cashier and a closed shift.
async fn stand(fn_mode: FiscalMode) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let app = boot_app(dir.path()).await;
    stand_over(dir, app, fn_mode, channel()).await
}

/// [`stand`] over an app already started, with `main` as the service's channel.
async fn stand_over(
    dir: tempfile::TempDir,
    app: App,
    fn_mode: FiscalMode,
    main: Arc<dyn DpsChannel>,
) -> Stand {
    let key_dir = dir.path().join("keys");
    std::fs::create_dir_all(&key_dir).unwrap();
    add_fn(&app, FN, fn_mode).await;
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    operator_in(&app, &key_dir, FN, PRIMARY).await;
    let keys = Arc::new(Keys);
    let built_from = fingerprint(&app).await.unwrap();
    let first = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        Arc::clone(&main),
        keys.as_ref(),
    )
    .await
    .unwrap();
    let (publisher, live) = registry_channel(Arc::new(first));
    Stand {
        _dir: dir,
        app,
        keys,
        live,
        publisher,
        key_dir,
        main,
        built_from,
    }
}

fn reloader(
    s: &Stand,
    endpoint: &str,
    test_route: Option<(String, Vec<String>, Arc<dyn DpsChannel>)>,
) -> Reloader {
    Reloader {
        endpoint: endpoint.into(),
        dps: Arc::clone(&s.main),
        test_route,
        loader: s.keys.clone(),
        known_at_start: [FN.to_string()].into_iter().collect(),
        every: Duration::from_millis(40),
        built_from: Some(s.built_from.clone()),
    }
}

async fn reload(s: &Stand, reloader: &Reloader) -> prro::runtime::registry_reload::Reloaded {
    reload_and_publish(&s.app, reloader, &s.live, &s.publisher)
        .await
        .unwrap()
}

/// `(register, severity)` of every registry audit row of `event`, in order.
async fn audit(app: &App, event: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT entity_id, severity FROM audit_log WHERE entity_type = 'registry' \
         AND event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(app.db())
    .await
    .unwrap()
}

/// Every reload / hot-add audit row about `fiscal_number`.
async fn reload_audit_about(app: &App, fiscal_number: &str) -> Vec<String> {
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE entity_id = ? ORDER BY audit_id",
    )
    .bind(fiscal_number)
    .fetch_all(app.db())
    .await
    .unwrap();
    events
        .into_iter()
        .filter(|e| e.starts_with("REGISTRY_") || e.starts_with("HOT_ADD_"))
        .collect()
}

async fn has_node_state(app: &App, fiscal_number: &str) -> bool {
    node_state::get(app.db(), fiscal_number)
        .await
        .unwrap()
        .is_some()
}

/// The register's `node_state` row, every column but the timestamps (`*_at`).
async fn node_row(app: &App, fiscal_number: &str) -> Option<String> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('node_state') ORDER BY cid")
            .fetch_all(app.db())
            .await
            .unwrap();
    let expr = columns
        .iter()
        .filter(|c| !c.ends_with("_at"))
        .map(|c| format!("'{c}=' || quote({c})"))
        .collect::<Vec<_>>()
        .join(" || ';' || ");
    sqlx::query_scalar(&format!(
        "SELECT {expr} FROM node_state WHERE fiscal_number = ?"
    ))
    .bind(fiscal_number)
    .fetch_optional(app.db())
    .await
    .unwrap()
}

async fn profile_binding_rows(app: &App, fiscal_number: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT backend_profile_id, transport_profile_id FROM prro_bindings \
         WHERE fiscal_number = ? ORDER BY backend_profile_id, transport_profile_id",
    )
    .bind(fiscal_number)
    .fetch_all(app.db())
    .await
    .unwrap()
}

/// The audit event types about `fiscal_number`, other than the reload's own.
async fn boot_audit_events(app: &App, fiscal_number: &str) -> BTreeSet<String> {
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT entity_id, event_payload_json, event_type FROM audit_log ORDER BY audit_id",
    )
    .fetch_all(app.db())
    .await
    .unwrap();
    rows.into_iter()
        .filter(|(entity, payload, _)| {
            entity == fiscal_number
                || payload
                    .as_deref()
                    .is_some_and(|p| p.contains(fiscal_number))
        })
        .map(|(_, _, event)| event)
        .filter(|e| !e.starts_with("REGISTRY_") && !e.starts_with("HOT_ADD_"))
        .collect()
}

// ── bringing a late register up ────────────────────────────────────────────

#[tokio::test]
async fn a_register_added_while_the_service_runs_is_brought_up() {
    let s = stand(FiscalMode::Test).await;
    add_register(&s, LATE_FN, FiscalMode::Test).await;
    assert!(!has_node_state(&s.app, LATE_FN).await);

    let done = reload(&s, &reloader(&s, TEST_GATEWAY, None)).await;

    assert_eq!(done.brought_up, vec![LATE_FN]);
    assert!(
        done.left_out.is_empty() && done.taken.is_empty(),
        "{done:?}"
    );
    assert!(has_node_state(&s.app, LATE_FN).await, "the boot work ran");
    let registry = s.live.current();
    let binding = registry.get(LATE_FN).expect("served");
    assert!(binding.signer_for(Some(LATE_OP)).is_ok());
    // A test register on a test gateway talks to the main (test) address.
    assert!(Arc::ptr_eq(&binding.dps, &s.main));
    assert_eq!(
        audit(&s.app, "REGISTRY_REGISTER_BROUGHT_UP").await,
        vec![(LATE_FN.to_string(), "INFO".to_string())]
    );
    assert!(
        registry.get(FN).is_some(),
        "the register of the start still served"
    );
}

#[tokio::test]
async fn a_register_without_a_cashier_yet_is_left_alone_and_brought_up_once_it_has_one() {
    let s = stand(FiscalMode::Test).await;
    add_fn(&s.app, LATE_FN, FiscalMode::Test).await;
    let reloader = reloader(&s, TEST_GATEWAY, None);

    let done = reload(&s, &reloader).await;

    assert!(
        done.brought_up.is_empty() && done.left_out.is_empty(),
        "{done:?}"
    );
    assert!(!has_node_state(&s.app, LATE_FN).await, "nothing written");
    assert!(
        reload_audit_about(&s.app, LATE_FN).await.is_empty(),
        "no audit row: it would repeat on every reload"
    );
    assert!(s.live.current().get(LATE_FN).is_none());

    // Its cashier arrives.
    operator_in(&s.app, &s.key_dir, LATE_FN, LATE_OP).await;
    let done = reload(&s, &reloader).await;

    assert_eq!(done.brought_up, vec![LATE_FN]);
    assert!(has_node_state(&s.app, LATE_FN).await);
    assert!(s.live.current().get(LATE_FN).is_some());
    assert_eq!(
        reload_audit_about(&s.app, LATE_FN).await,
        vec!["REGISTRY_REGISTER_BROUGHT_UP"]
    );
}

#[tokio::test]
async fn a_register_with_history_needs_a_restart() {
    for history in ["a node state", "a document"] {
        let s = stand(FiscalMode::Test).await;
        add_register(&s, LATE_FN, FiscalMode::Test).await;
        match history {
            "a node state" => {
                node_state::upsert_initial(
                    s.app.db(),
                    LATE_FN,
                    NodeMode::Online,
                    ShiftState::Opened,
                    7,
                )
                .await
                .unwrap();
            }
            _ => {
                sqlx::query(
                    "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, \
                     doc_type, state, backend_profile_id, transport_profile_id, fs_mode, \
                     business_ts, payload_json, payload_sha256_canonical) VALUES \
                     (randomblob(16), randomblob(16), ?, 1, 'SELL', 'ACK', 'b', 't', 'ONLINE', \
                     '2026-12-08T10:00:00', '{}', randomblob(32))",
                )
                .bind(LATE_FN)
                .execute(s.app.db())
                .await
                .unwrap();
            }
        }
        let node_before = node_row(&s.app, LATE_FN).await;
        let docs = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
            )
            .bind(LATE_FN)
            .fetch_one(s.app.db())
            .await
            .unwrap()
        };
        let docs_before = docs().await;

        let done = reload(&s, &reloader(&s, TEST_GATEWAY, None)).await;

        assert_eq!(done.left_out, vec![LATE_FN], "{history}");
        assert!(done.brought_up.is_empty(), "{history}");
        assert!(s.live.current().get(LATE_FN).is_none(), "{history}");
        assert_eq!(
            audit(&s.app, "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART").await,
            vec![(LATE_FN.to_string(), "WARNING".to_string())],
            "{history}"
        );
        assert_eq!(node_row(&s.app, LATE_FN).await, node_before, "{history}");
        assert_eq!(docs().await, docs_before, "{history}");
    }
}

#[tokio::test]
async fn a_production_register_is_not_brought_up_on_a_test_gateway() {
    let s = stand(FiscalMode::Test).await;
    add_register(&s, LATE_FN, FiscalMode::Prod).await;
    let before = s.live.current();

    let done = reload(&s, &reloader(&s, TEST_GATEWAY, None)).await;

    assert_eq!(done.left_out, vec![LATE_FN]);
    assert!(done.brought_up.is_empty());
    assert!(!has_node_state(&s.app, LATE_FN).await, "nothing written");
    let mismatch = audit(&s.app, "HOT_ADD_ENVIRONMENT_MISMATCH").await;
    assert_eq!(
        mismatch,
        vec![(LATE_FN.to_string(), "CRITICAL".to_string())]
    );
    let detail: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'HOT_ADD_ENVIRONMENT_MISMATCH'",
    )
    .fetch_one(s.app.db())
    .await
    .unwrap();
    assert!(detail.contains("PRODUCTION"), "{detail}");
    // The service keeps running: the register of the start keeps the very binding it had.
    let after = s.live.current();
    assert!(after.get(LATE_FN).is_none());
    assert!(std::ptr::eq(
        before.get(FN).unwrap(),
        after.get(FN).unwrap()
    ));
}

#[tokio::test]
async fn a_test_register_on_a_production_gateway_goes_to_the_test_channel() {
    let s = stand(FiscalMode::Prod).await;
    add_register(&s, LATE_FN, FiscalMode::Test).await;
    let test_channel = channel();
    let reloader = reloader(
        &s,
        PROD_GATEWAY,
        Some((
            TEST_ADDRESS.to_string(),
            Vec::new(),
            Arc::clone(&test_channel),
        )),
    );

    let done = reload(&s, &reloader).await;

    assert_eq!(done.brought_up, vec![LATE_FN], "{done:?}");
    assert!(has_node_state(&s.app, LATE_FN).await);
    let registry = s.live.current();
    let binding = registry.get(LATE_FN).expect("served");
    assert!(
        Arc::ptr_eq(&binding.dps, &test_channel),
        "a test register talks over the test channel"
    );
    assert!(
        !Arc::ptr_eq(&binding.dps, &s.main),
        "never over the main (production) one"
    );
    assert_eq!(registry.endpoint_of(LATE_FN), Some(TEST_ADDRESS));
    assert!(Arc::ptr_eq(&registry.get(FN).unwrap().dps, &s.main));
}

#[tokio::test]
async fn a_test_register_on_a_production_gateway_without_a_test_channel_needs_a_restart() {
    let s = stand(FiscalMode::Prod).await;
    add_register(&s, LATE_FN, FiscalMode::Test).await;

    let done = reload(&s, &reloader(&s, PROD_GATEWAY, None)).await;

    assert_eq!(done.left_out, vec![LATE_FN]);
    assert!(done.brought_up.is_empty());
    assert!(!has_node_state(&s.app, LATE_FN).await, "nothing written");
    assert!(s.live.current().get(LATE_FN).is_none());
    assert_eq!(
        audit(&s.app, "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART").await,
        vec![(LATE_FN.to_string(), "WARNING".to_string())]
    );
}

#[tokio::test]
async fn a_failed_preflight_leaves_the_register_untouched() {
    let s = stand(FiscalMode::Test).await;
    // Config row and cashier, but no payment slots: no cash slot (`CashSlotMissing`).
    fn_repo::insert(s.app.db(), &config_row(LATE_FN, FiscalMode::Test))
        .await
        .unwrap();
    operator_in(&s.app, &s.key_dir, LATE_FN, LATE_OP).await;

    let done = reload(&s, &reloader(&s, TEST_GATEWAY, None)).await;

    assert_eq!(done.left_out, vec![LATE_FN]);
    assert!(done.brought_up.is_empty());
    assert!(
        !has_node_state(&s.app, LATE_FN).await,
        "the preflight comes before the boot work"
    );
    assert!(s.live.current().get(LATE_FN).is_none());
    assert_eq!(
        audit(&s.app, "HOT_ADD_PREFLIGHT_FAILED").await,
        vec![(LATE_FN.to_string(), "CRITICAL".to_string())]
    );
}

#[tokio::test]
async fn a_register_brought_up_once_is_not_brought_up_again() {
    let s = stand(FiscalMode::Test).await;
    add_register(&s, LATE_FN, FiscalMode::Test).await;
    let reloader = reloader(&s, TEST_GATEWAY, None);
    let mut known: HashSet<String> = reloader.known_at_start.clone();

    let first = reload_and_publish_with_known(&s.app, &reloader, &s.live, &s.publisher, &mut known)
        .await
        .unwrap();
    assert_eq!(first.brought_up, vec![LATE_FN]);
    assert!(known.contains(LATE_FN), "known from now on");
    let served = s.live.current();

    let second =
        reload_and_publish_with_known(&s.app, &reloader, &s.live, &s.publisher, &mut known)
            .await
            .unwrap();

    assert_eq!(second, Default::default(), "nothing to do the second time");
    assert!(known.contains(LATE_FN));
    assert_eq!(
        reload_audit_about(&s.app, LATE_FN).await,
        vec!["REGISTRY_REGISTER_BROUGHT_UP"],
        "brought up once"
    );
    // Still served, with the very binding it was brought up with.
    assert!(std::ptr::eq(
        served.get(LATE_FN).unwrap(),
        s.live.current().get(LATE_FN).unwrap()
    ));
}

/// Recovery must not differ: what a late register gets from a reload is what a start gives
/// a register that was there.
#[tokio::test]
async fn the_boot_work_of_a_late_register_is_what_a_start_does() {
    // A — the register and its cashier exist BEFORE the start; the boot reconciliation
    // runs the way the supervisor runs it.
    let a = stand(FiscalMode::Test).await;
    add_register(&a, LATE_FN, FiscalMode::Test).await;
    let registry = prro::runtime::supervisor::build_routed_registry(
        &a.app,
        TEST_GATEWAY,
        Arc::clone(&a.main),
        None,
        a.keys.as_ref(),
    )
    .await
    .unwrap();
    let fn_signs: std::collections::HashMap<String, _> = registry
        .fns()
        .map(|fn_id| {
            let b = registry.get(fn_id).unwrap();
            (
                fn_id.to_string(),
                prro::runtime::key_loader::build_fn_sign(&b.sign_ctx.session, fn_id).unwrap(),
            )
        })
        .collect();
    let resolver = |fn_id: &str| -> Option<RuntimeView<'_>> {
        let b = registry.get(fn_id)?;
        Some(RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: fn_signs.get(fn_id)?,
        })
    };
    a.app
        .reconcile_pending_with(ReconciliationRuntime::with_resolver(resolver))
        .await
        .unwrap();

    // B — the same register added while the service runs and brought up by a reload.
    let b = stand(FiscalMode::Test).await;
    add_register(&b, LATE_FN, FiscalMode::Test).await;
    let done = reload(&b, &reloader(&b, TEST_GATEWAY, None)).await;
    assert_eq!(done.brought_up, vec![LATE_FN]);

    let row_a = node_row(&a.app, LATE_FN).await;
    assert!(row_a.is_some(), "a start gives the register its node state");
    assert_eq!(node_row(&b.app, LATE_FN).await, row_a);
    let bindings_a = profile_binding_rows(&a.app, LATE_FN).await;
    assert!(
        !bindings_a.is_empty(),
        "a start gives the register its binding"
    );
    assert_eq!(profile_binding_rows(&b.app, LATE_FN).await, bindings_a);
    assert_eq!(
        boot_audit_events(&b.app, LATE_FN).await,
        boot_audit_events(&a.app, LATE_FN).await
    );
}

/// `App::bring_up_fn` hands the boot work THIS register's view. A fresh register's boot
/// work never consults the tax service, so it cannot show which view it got; this test
/// therefore calls `bring_up_fn` directly on a register WITH a submitted tail (one ACK
/// document with a server fiscal number), whose boot tip guard (enabled by default) asks
/// the tax service for its last check through the view. Freshness is the CALLER's rule
/// (`registry_reload`), not `bring_up_fn`'s — its doc comment says so.
#[tokio::test]
async fn bring_up_hands_the_registers_own_view_to_the_boot_work() {
    let s = stand(FiscalMode::Test).await;
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
         state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
         payload_sha256_canonical, server_fiscal_no) VALUES (randomblob(16), randomblob(16), \
         ?, 1, 'SELL', 'ACK', 'b', 't', 'ONLINE', '2026-12-08T10:00:00Z', '{}', \
         randomblob(32), 'SFN-1')",
    )
    .bind(FN)
    .execute(s.app.db())
    .await
    .unwrap();
    // The tax service's last check is that same one.
    let stub = StubDpsChannel::new(Err(DpsError::Transport("not used".into())))
        .with_last_chk_queue(vec![Ok(common::ack("SFN-1"))]);
    let signing_ctx = common::det_signing_ctx();
    let fn_sign = prro::transports::dps::dto::CheckSignBlob(vec![0xAB, 0xCD]);
    let view = RuntimeView {
        dps: &stub,
        signing_ctx: &signing_ctx,
        fn_sign: &fn_sign,
    };
    let fn_cfg = fn_repo::get(s.app.db(), FN).await.unwrap().unwrap();

    s.app.bring_up_fn(&fn_cfg, view).await.unwrap();

    assert_eq!(
        stub.last_chk_call_count(),
        1,
        "the boot work asked the tax service through the view it was given"
    );
    let ok: Vec<String> = sqlx::query_scalar(
        "SELECT entity_id FROM audit_log WHERE event_type = 'TIP_GUARD_OK' ORDER BY audit_id",
    )
    .fetch_all(s.app.db())
    .await
    .unwrap();
    assert_eq!(ok, vec![FN]);
}

// ── the loop does it by itself ─────────────────────────────────────────────

#[tokio::test]
async fn the_running_loop_brings_a_new_register_up_by_itself() {
    let s = stand(FiscalMode::Test).await;
    let watcher = reloader(&s, TEST_GATEWAY, None);
    let Stand {
        _dir,
        app,
        live,
        publisher,
        key_dir,
        ..
    } = s;
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let watch = spawn_watch_loop(app.clone(), watcher, live.clone(), publisher, stopping);

    // What `prro admin add-fn` + `add-operator` do beside the service.
    add_fn(&app, LATE_FN, FiscalMode::Test).await;
    operator_in(&app, &key_dir, LATE_FN, LATE_OP).await;

    let mut up = false;
    for _ in 0..200 {
        if live.current().get(LATE_FN).is_some() && has_node_state(&app, LATE_FN).await {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(up, "the loop brought the register up");
    // Brought up once: the looks that follow leave it alone.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        reload_audit_about(&app, LATE_FN).await,
        vec!["REGISTRY_REGISTER_BROUGHT_UP"]
    );

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), watch)
        .await
        .expect("the loop stops")
        .expect("joined")
        .expect("cleanly");
}

/// The automatic request on, the tax service there and holding no document of the new register: the
/// loop asks for its codes once, the shift still closed. The register the service started with is
/// not asked for.
#[tokio::test]
async fn the_running_loop_asks_once_for_the_codes_of_a_register_it_brought_up() {
    let dir = tempfile::tempdir().unwrap();
    let app = boot_app_with(dir.path(), "\n[offline]\nauto_replenish_codes = true\n").await;
    let calls = || Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tax = Arc::new(ScriptedDps::new(calls(), calls()));
    tax.push_last(Err(DpsError::NotFound));
    tax.push_ask_codes(Ok(OfflineCodesResponse {
        codes: (0..60).map(|i| format!("code-{i}")).collect(),
    }));
    let there = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", there.local_addr().unwrap());
    let s = stand_over(dir, app, FiscalMode::Test, tax.clone()).await;
    let watcher = reloader(&s, &endpoint, None);
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let watch = spawn_watch_loop(
        s.app.clone(),
        watcher,
        s.live.clone(),
        s.publisher,
        stopping,
    );

    add_fn(&s.app, LATE_FN, FiscalMode::Test).await;
    operator_in(&s.app, &s.key_dir, LATE_FN, LATE_OP).await;

    let codes = |event: &'static str| {
        let db = s.app.db().clone();
        async move {
            let found: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT entity_id, json_extract(event_payload_json, '$.cause') FROM audit_log \
                 WHERE event_type = ? ORDER BY audit_id",
            )
            .bind(event)
            .fetch_all(&db)
            .await
            .unwrap();
            found
        }
    };
    for _ in 0..200 {
        if !codes(EVENT_GRANTED).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // The looks that follow ask for nothing more.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let once = vec![(
        LATE_FN.to_string(),
        Some("after_register_added".to_string()),
    )];
    assert_eq!(codes(EVENT_ATTEMPT).await, once);
    assert_eq!(codes(EVENT_GRANTED).await, once);
    let asked = |wanted: fn(&DpsCall) -> bool| tax.calls().iter().filter(|c| wanted(c)).count();
    assert_eq!(asked(|c| matches!(c, DpsCall::LastChk(_))), 1);
    assert_eq!(asked(|c| matches!(c, DpsCall::AskCodes(_))), 1);

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), watch)
        .await
        .expect("the loop stops")
        .expect("joined")
        .expect("cleanly");
}
