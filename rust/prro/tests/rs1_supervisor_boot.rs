//! RS-1 Piece 5 — supervisor boot-to-shutdown integration test.
//!
//! 5a: the `run_with_registry` seam builds over a (here empty) registry,
//! awaits the shutdown future, and returns cleanly (dropping the App).
//! This file GROWS with reconcile-once (5c) + the drain/probe loops (5d) +
//! the watch-flip-and-join graceful shutdown (5e).

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Severity, ShiftState};
use prro::db::repositories::{
    audit_log, fiscal_number_config as fn_cfg, node_state, operators as ops_repo, payment_methods,
};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::supervisor;
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::{App, BootError};
use tokio::sync::watch;

/// Real DER DSTU-4145 cert so per-tick `build_fn_sign` produces a well-formed
/// CMS (the scalar is arbitrary — well-formedness, not on-wire acceptance).
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

fn cfg_toml(dir: &Path) -> String {
    // Windows tempdir paths contain backslashes; inside a TOML *basic* string
    // `"..."` those are escape sequences (`C:\Users` → invalid `\U` escape),
    // which fails `from_toml` on the windows-msvc CI target. Normalize to
    // forward slashes — SQLite accepts them on every platform. Mirrors the
    // convention in `app_boot.rs` / `app_boot_quick_check_failure.rs`.
    let db = dir.join("main.db").display().to_string().replace('\\', "/");
    let secure = dir
        .join("secure.db")
        .display()
        .to_string()
        .replace('\\', "/");
    format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "127.0.0.1:8081"
"#
    )
}

/// A loader that panics if ever called — the empty-registry test asserts
/// it is NOT reached (no operators rows → no key load).
struct NoLoader;

#[async_trait]
impl OperatorKeyLoader for NoLoader {
    async fn load(
        &self,
        _operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        panic!("NoLoader: build_from_db reached key load with no operators row");
    }
}

#[tokio::test]
async fn supervisor_run_with_empty_registry_awaits_shutdown_and_returns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");

    let dps: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::new(Ok(common::ack("t"))));
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &NoLoader)
            .await
            .expect("build_from_db"),
    );
    assert_eq!(registry.len(), 0, "no operators seeded → empty registry");

    // Immediate shutdown → run_with_registry must return cleanly (drops App).
    let res = supervisor::run_with_registry(app, registry, async {}).await;
    assert!(res.is_ok(), "supervisor must shut down cleanly: {res:?}");
}

/// bd `PRRO_GATE-dc34`: a request the service died on before any document of it existed (leased or
/// not) is closed at the START as what it is — a Warning of its own name, no Critical. Met by the
/// pass of the live process it is our fault: Critical, as before.
#[tokio::test]
async fn a_request_without_a_document_is_a_warning_at_the_start_and_critical_in_the_live_process() {
    use prro::db::models::enums::Protocol;
    use prro::db::models::ids::RequestId;
    use prro::db::repositories::ingress_inbox;
    use prro::services::reconciliation::inbox_reaper;

    const FN: &str = "4000000001";
    async fn request(pool: &sqlx::SqlitePool, key: &str, status: &str) {
        let entry = ingress_inbox::NewInboxEntry {
            request_id: *RequestId::new().as_bytes(),
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: "SELL".into(),
            idempotency_key: key.into(),
            payload_json: "{}".into(),
            payload_sha256_canonical: [0; 32],
            correlation_id: None,
            signed_by_cashier_id: None,
            driver_id: None,
            business_ts: None,
            total_sum_kop: None,
        };
        ingress_inbox::insert(pool, &entry).await.expect("a row");
        sqlx::query("UPDATE ingress_inbox SET status = ? WHERE idempotency_key = ?")
            .bind(status)
            .bind(key)
            .execute(pool)
            .await
            .expect("its status");
    }
    /// `(request's key, its status, event, severity, prior status)` of a reaper row.
    type Reaped = (String, String, String, String, String);
    async fn reaped(pool: &sqlx::SqlitePool) -> Vec<Reaped> {
        sqlx::query_as(
            "SELECT i.idempotency_key, i.status, a.event_type, a.severity, \
                    json_extract(a.event_payload_json, '$.prior_status') \
             FROM audit_log a JOIN ingress_inbox i ON lower(hex(i.request_id)) = a.entity_id \
             WHERE a.event_type LIKE 'INBOX_REAPER_%' ORDER BY i.idempotency_key",
        )
        .fetch_all(pool)
        .await
        .expect("the reaper's rows")
    }
    fn row(key: &str, event: &str, severity: &str, prior: &str) -> Reaped {
        let [key, status, event, severity, prior] =
            [key, "REJECTED", event, severity, prior].map(String::from);
        (key, status, event, severity, prior)
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    fn_cfg::insert(app.db(), &fn_config(FN))
        .await
        .expect("seed FN config");
    request(app.db(), "a-leased", "PROCESSING").await;
    request(app.db(), "b-new", "NEW").await;

    let registry = empty_registry(&app).await;
    let res = supervisor::run_with_registry(app, registry, async {}).await;
    assert!(res.is_ok(), "the service starts and stops: {res:?}");

    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("the database again");
    let stopped = "INBOX_REAPER_STOPPED_BEFORE_DOCUMENT";
    let at_the_start = vec![
        row("a-leased", stopped, "WARNING", "PROCESSING"),
        row("b-new", stopped, "WARNING", "NEW"),
    ];
    assert_eq!(reaped(&pool).await, at_the_start);

    request(&pool, "c-live", "NEW").await;
    inbox_reaper::sweep(&pool, None).await.expect("a sweep");
    let live = "INBOX_REAPER_NO_DOC_TERMINALISED";
    let mut all = at_the_start;
    all.push(row("c-live", live, "CRITICAL", "NEW"));
    assert_eq!(reaped(&pool).await, all);
}

/// A loader that returns a SigningContext whose session carries the REAL cert
/// fixture, so the supervisor's per-tick `build_fn_sign` succeeds and the
/// drain/probe tick bodies are actually exercised (the empty-cert
/// `det_signing_ctx_for` would make `build_fn_sign` fail → FN skipped).
struct FixtureLoader;

#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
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

fn fn_config(fn_id: &str) -> fn_cfg::NewFnConfig {
    fn_cfg::NewFnConfig {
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
    }
}

fn new_op(
    operator_id: &str,
    fn_id: &str,
    key_path: &str,
    password: &[u8],
) -> ops_repo::NewOperator {
    ops_repo::NewOperator {
        operator_id: operator_id.into(),
        fiscal_number: fn_id.into(),
        name: "Cashier".into(),
        key_path: key_path.into(),
        key_pass_enc: Coding::encode(password).expect("encode test password"),
    }
}

/// 1-FN happy path: boot reconcile-once + spawn the drain + probe loops over a
/// single registered FN (real cert → `build_fn_sign` succeeds), let the
/// immediate first tick of each loop run, then signal shutdown.  Asserts the
/// supervisor joins both loops and returns cleanly — no hang, no panic.
///
/// The node defaults to `Online` (reconcile seeds it), so the probe tick skips
/// before any wire call and the empty backlog makes the drain tick a no-op;
/// this test exercises the supervisor WIRING (resolver/fn_sign freshness +
/// watch-flip-join lifecycle), not the primitives (covered by W8/W9b tests).
#[tokio::test]
async fn supervisor_runs_loops_over_one_fn_and_shuts_down_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");

    fn_cfg::insert(app.db(), &fn_config("4000000001"))
        .await
        .expect("seed FN config");
    ops_repo::insert(
        app.db_secure(),
        &new_op("OP-1", "4000000001", "/tmp/k1.dat", b"secret1"),
    )
    .await
    .expect("seed operator");

    let dps: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::new(Ok(common::ack("t"))));
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
            .await
            .expect("build_from_db"),
    );
    assert_eq!(registry.len(), 1, "one operator seeded → one FN");

    // Delayed shutdown lets the immediate first drain+probe tick run (each
    // rebuilds fn_sign FRESH over the real cert) before the loops stop.
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::run_with_registry(app, registry, shutdown),
    )
    .await
    .expect("supervisor must not hang on the shutdown join");
    assert!(res.is_ok(), "supervisor must shut down cleanly: {res:?}");
}

/// F7 regression (multi-FN spine-brick): an FN in GOING_ONLINE at boot — a
/// NORMAL state for an FN that was mid return-online-drain when the process
/// last restarted — must NOT fail the whole reconcile and deny the runtime to
/// the OTHER (healthy) FNs.  The GOING_ONLINE FN is deferred to the drain loop;
/// the supervisor still spawns the loops and shuts down cleanly.  Pre-fix this
/// returned `Err(OfflineModeRefusal)` and spawned no loops for ANY FN —
/// self-perpetuating across restarts.
#[tokio::test]
async fn supervisor_does_not_brick_when_one_fn_is_going_online() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");

    // FN-A: GOING_ONLINE (owned by the drain loop).  FN-B: normal (reconcile
    // bootstraps it Online — no pre-seeded node_state row).
    fn_cfg::insert(app.db(), &fn_config("4000000001"))
        .await
        .expect("seed FN-A config");
    fn_cfg::insert(app.db(), &fn_config("4000000002"))
        .await
        .expect("seed FN-B config");
    ops_repo::insert(
        app.db_secure(),
        &new_op("OP-A", "4000000001", "/tmp/a.dat", b"sa"),
    )
    .await
    .expect("seed OP-A");
    ops_repo::insert(
        app.db_secure(),
        &new_op("OP-B", "4000000002", "/tmp/b.dat", b"sb"),
    )
    .await
    .expect("seed OP-B");
    node_state::upsert_initial(
        app.db(),
        "4000000001",
        NodeMode::GoingOnline,
        ShiftState::Closed,
        1,
    )
    .await
    .expect("seed FN-A GOING_ONLINE");

    let dps: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::new(Ok(common::ack("t"))));
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
            .await
            .expect("build_from_db"),
    );
    assert_eq!(registry.len(), 2, "both FNs registered");

    // Keep the DB pool alive for the post-shutdown assertion.
    let app_q = app.clone();
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::run_with_registry(app, registry, shutdown),
    )
    .await
    .expect("supervisor must not hang");
    assert!(
        res.is_ok(),
        "a GOING_ONLINE FN must NOT brick the supervisor: {res:?}"
    );

    // Positive proof the healthy FN was NOT silently dropped: reconcile
    // bootstrapped FN-B's node_state to Online (branch a, absent row) during the
    // SAME pass that deferred FN-A — so the GOING_ONLINE FN did not deny the
    // runtime to its neighbour.
    let fn_b = node_state::get(app_q.db(), "4000000002")
        .await
        .expect("query FN-B node_state")
        .expect("reconcile must have bootstrapped FN-B's node_state row");
    assert_eq!(
        fn_b.mode,
        NodeMode::Online,
        "healthy FN-B must be bootstrapped to Online alongside the deferred GOING_ONLINE FN-A"
    );
}

/// F7 semantics, sharp: a GOING_ONLINE FN is fail-closed under the ctx-free
/// boot-gate (`reconcile_pending`, no drain loop exists) but DEFERRED
/// (recorded in `branch_d_offline_refusal`, non-fatal) under the runtime
/// reconcile path (`reconcile_pending_with`, the supervisor spawns the drain
/// loop next).
#[tokio::test]
async fn reconcile_defers_going_online_under_runtime_but_fails_closed_ctx_free() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");

    fn_cfg::insert(app.db(), &fn_config("4000000001"))
        .await
        .expect("seed FN config");
    node_state::upsert_initial(
        app.db(),
        "4000000001",
        NodeMode::GoingOnline,
        ShiftState::Closed,
        1,
    )
    .await
    .expect("seed GOING_ONLINE");

    // ctx-free (deps = None): fail-closed — legacy M3a contract preserved.
    let err = app
        .reconcile_pending()
        .await
        .expect_err("ctx-free reconcile must fail-closed on GOING_ONLINE");
    assert!(
        matches!(err, BootError::OfflineModeRefusal { .. }),
        "expected OfflineModeRefusal, got {err:?}"
    );

    // runtime path (deps = Some): deferred to the drain loop, non-fatal,
    // recorded.  A None-resolving resolver is fine — branch (d) is decided by
    // node_state mode, not the per-FN view.
    let summary = app
        .reconcile_pending_with(ReconciliationRuntime::with_resolver(
            |_fn: &str| -> Option<RuntimeView<'_>> { None },
        ))
        .await
        .expect("runtime reconcile must NOT fail on GOING_ONLINE (deferred to drain)");
    assert_eq!(
        summary.branch_d_offline_refusal, 1,
        "the GOING_ONLINE FN must be recorded as a deferred refusal"
    );
}

/// F1: a tick loop dying BEFORE shutdown (a panic — operational errors are
/// caught inside the tick bodies, so an early exit is an invariant bug) must
/// FAIL the supervisor (return Err) and emit a CRITICAL `SUPERVISOR_LOOP_DIED`
/// audit, so the process supervisor (systemd `Restart=on-failure`) restarts.
/// Drives the loop-death path through the `supervise_until_shutdown` seam with
/// an injected panicking handle — no real tick panic needed.
#[tokio::test]
async fn supervisor_fails_and_audits_when_a_loop_dies_before_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    // Clone keeps the DB pool alive for the post-shutdown audit query
    // (supervise_until_shutdown drops its own App clone at the end).
    let app_q = app.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // The "drain" loop panics immediately — stand-in for an invariant-bug panic
    // in a real tick body.
    let drain_handle = tokio::spawn(async { panic!("injected drain-loop panic") });
    // The "probe" loop is healthy: it winds down when the watch flips.
    let probe_handle = {
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let _ = rx.changed().await;
            Ok(())
        })
    };

    // A long shutdown future so the panic wins the biased select.
    let shutdown = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
    };

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_until_shutdown(
            app,
            shutdown,
            shutdown_tx,
            drain_handle,
            probe_handle,
        ),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_err(),
        "a loop dying before shutdown must fail the supervisor (for orchestrator restart): {res:?}"
    );

    let audits = audit_log::list_for_entity(app_q.db(), "supervisor", "drain", 10)
        .await
        .expect("query SUPERVISOR_LOOP_DIED audits");
    let died = audits
        .iter()
        .find(|a| a.event_type == "SUPERVISOR_LOOP_DIED")
        .expect("SUPERVISOR_LOOP_DIED audit emitted for the dead loop");
    assert_eq!(died.severity, Severity::Critical);
    assert!(
        died.event_payload_json
            .as_deref()
            .unwrap_or("")
            .contains("\"panicked\":true"),
        "audit payload must record the panic, got {:?}",
        died.event_payload_json
    );
}

// ─── RS-2 piece-5b-i — generic named-task supervisor ─────────────────────
//
// `supervise_task_set` generalizes the F1 lifecycle to N named tasks, each
// tagged with an `ExpectedTerminal` policy.  The live classification axis is
// whether the shutdown watch was flipped at completion time (before → loop-
// death; after → normal wind-down).  These tests drive each path with
// injected handles, exactly as the drain-panic test above.

use prro::runtime::supervisor::SupervisedTask;

/// A handle that winds down (returns `Ok(())`) when the shutdown watch flips.
fn winds_down_on_flip(rx: &watch::Receiver<bool>) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let mut rx = rx.clone();
    tokio::spawn(async move {
        let _ = rx.changed().await;
        Ok(())
    })
}

/// N (>2) named tasks of mixed policy all wind down on a normal shutdown →
/// `Ok`, no `SUPERVISOR_LOOP_DIED` audit for any.
#[tokio::test]
async fn supervise_task_set_handles_n_named_tasks_gracefully() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let app_q = app.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let tasks = vec![
        SupervisedTask::runs_until_shutdown("drain", winds_down_on_flip(&shutdown_rx)),
        SupervisedTask::runs_until_shutdown("probe", winds_down_on_flip(&shutdown_rx)),
        SupervisedTask::graceful(
            "ingress:webcheck:4000000001",
            winds_down_on_flip(&shutdown_rx),
        ),
    ];

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(app, async {}, shutdown_tx, tasks),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_ok(),
        "an all-graceful N-task set must return Ok: {res:?}"
    );

    for entity in ["drain", "probe", "ingress:webcheck:4000000001"] {
        let audits = audit_log::list_for_entity(app_q.db(), "supervisor", entity, 10)
            .await
            .expect("query audits");
        assert!(
            !audits
                .iter()
                .any(|a| a.event_type == "SUPERVISOR_LOOP_DIED"),
            "{entity}: graceful wind-down must NOT audit a loop-death"
        );
    }
}

/// An axum-like `GracefulOkAfterShutdown` task returning `Ok(())` AFTER the
/// watch flip is the normal graceful exit — NOT a loop-death.
#[tokio::test]
async fn axum_like_ok_after_shutdown_flip_is_not_loop_death() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let app_q = app.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let tasks = vec![
        SupervisedTask::runs_until_shutdown("probe", winds_down_on_flip(&shutdown_rx)),
        SupervisedTask::graceful("ingress:webcheck", winds_down_on_flip(&shutdown_rx)),
    ];

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(app, async {}, shutdown_tx, tasks),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_ok(),
        "axum Ok-after-flip must not fail the supervisor: {res:?}"
    );

    let audits = audit_log::list_for_entity(app_q.db(), "supervisor", "ingress:webcheck", 10)
        .await
        .expect("query audits");
    assert!(
        !audits
            .iter()
            .any(|a| a.event_type == "SUPERVISOR_LOOP_DIED"),
        "axum Ok-after-flip must NOT audit a loop-death"
    );
}

/// An axum-like task returning `Ok(())` BEFORE the flip (e.g. a swallowed
/// bind/serve error) is a loop-death — CRITICAL audit + `Err` for restart.
#[tokio::test]
async fn axum_like_ok_before_flip_is_loop_death() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let app_q = app.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // Completes Ok immediately, before any shutdown.
    let axum_handle = tokio::spawn(async { anyhow::Ok(()) });
    let tasks = vec![
        SupervisedTask::graceful("ingress:webcheck", axum_handle),
        SupervisedTask::runs_until_shutdown("probe", winds_down_on_flip(&shutdown_rx)),
    ];
    // Long shutdown so the early Ok wins the biased select.
    let shutdown = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
    };

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(app, shutdown, shutdown_tx, tasks),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_err(),
        "axum Ok-before-flip (swallowed serve error) must fail the supervisor: {res:?}"
    );

    let audits = audit_log::list_for_entity(app_q.db(), "supervisor", "ingress:webcheck", 10)
        .await
        .expect("query audits");
    let died = audits
        .iter()
        .find(|a| a.event_type == "SUPERVISOR_LOOP_DIED")
        .expect("loop-death audit for the early-Ok axum task");
    assert_eq!(died.severity, Severity::Critical);
    let payload = died.event_payload_json.as_deref().unwrap_or("");
    assert!(
        payload.contains("\"panicked\":false"),
        "Ok (not panic) before flip: {payload}"
    );
    assert!(
        payload.contains("GracefulOkAfterShutdown"),
        "audit records the task policy: {payload}"
    );
}

/// An axum-like task that PANICS before the flip is a loop-death (Err/panic
/// before flip = loop-death regardless of policy).
#[tokio::test]
async fn axum_like_panic_before_flip_is_loop_death() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let app_q = app.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let axum_handle = tokio::spawn(async { panic!("injected axum serve panic") });
    let tasks = vec![
        SupervisedTask::graceful("ingress:webcheck", axum_handle),
        SupervisedTask::runs_until_shutdown("probe", winds_down_on_flip(&shutdown_rx)),
    ];
    let shutdown = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
    };

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(app, shutdown, shutdown_tx, tasks),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_err(),
        "axum panic-before-flip must fail the supervisor: {res:?}"
    );

    let audits = audit_log::list_for_entity(app_q.db(), "supervisor", "ingress:webcheck", 10)
        .await
        .expect("query audits");
    let died = audits
        .iter()
        .find(|a| a.event_type == "SUPERVISOR_LOOP_DIED")
        .expect("loop-death audit for the panicking axum task");
    assert!(
        died.event_payload_json
            .as_deref()
            .unwrap_or("")
            .contains("\"panicked\":true"),
        "audit payload must record the panic, got {:?}",
        died.event_payload_json
    );
}

/// An axum-like task that returns a real `Err` before the flip (e.g. a
/// `serve().await` bind/serve failure) is a loop-death — and the typed task
/// result means the audit captures the ACTUAL error, not a generic
/// "returned unexpectedly".  This is the contract that lets piece-5b-ii
/// surface a serve failure instead of swallowing it.
#[tokio::test]
async fn axum_like_err_before_flip_audits_the_serve_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let app_q = app.clone();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // Returns Err immediately, before any shutdown — the stand-in for a real
    // `axum::serve(...).await` failure.
    let axum_handle =
        tokio::spawn(async { Err::<(), anyhow::Error>(anyhow::anyhow!("address already in use")) });
    let tasks = vec![
        SupervisedTask::graceful("ingress:webcheck", axum_handle),
        SupervisedTask::runs_until_shutdown("probe", winds_down_on_flip(&shutdown_rx)),
    ];
    let shutdown = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
    };

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(app, shutdown, shutdown_tx, tasks),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_err(),
        "axum Err-before-flip must fail the supervisor: {res:?}"
    );

    let audits = audit_log::list_for_entity(app_q.db(), "supervisor", "ingress:webcheck", 10)
        .await
        .expect("query audits");
    let died = audits
        .iter()
        .find(|a| a.event_type == "SUPERVISOR_LOOP_DIED")
        .expect("loop-death audit for the erroring axum task");
    assert_eq!(died.severity, Severity::Critical);
    let payload = died.event_payload_json.as_deref().unwrap_or("");
    // NOT a panic, and the ACTUAL serve error is captured in `detail`.
    assert!(
        payload.contains("\"panicked\":false"),
        "Err, not panic: {payload}"
    );
    assert!(
        payload.contains("address already in use"),
        "the audit detail must carry the actual serve error, got {payload}"
    );
}

/// Shutdown joins ALL remaining tasks under ONE shared grace, not a per-task
/// sequential grace.  Two tasks that ignore the watch and outlast the grace
/// must detach in ≈1× grace (~2s), NOT 2× (~4s).
#[tokio::test]
async fn shutdown_uses_one_shared_grace_not_per_task_sequential() {
    let dir = tempfile::tempdir().expect("tempdir");
    let toml = format!(
        "{}\n[supervisor]\nshutdown_grace_seconds = 2\n",
        cfg_toml(dir.path())
    );
    let cfg = AppConfig::from_toml(&toml).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");

    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    // Both ignore the watch and outlast the grace.
    let t1 = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        anyhow::Ok(())
    });
    let t2 = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        anyhow::Ok(())
    });
    let tasks = vec![
        SupervisedTask::runs_until_shutdown("t1", t1),
        SupervisedTask::runs_until_shutdown("t2", t2),
    ];

    let start = std::time::Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(6),
        supervisor::supervise_task_set(app, async {}, shutdown_tx, tasks),
    )
    .await
    .expect("supervise must not hang");
    let elapsed = start.elapsed();

    assert!(
        res.is_ok(),
        "a normal shutdown returns Ok even when tasks outlast the grace: {res:?}"
    );
    assert!(
        elapsed < Duration::from_millis(3500),
        "shutdown must be bounded by ONE shared grace (~2s), not 2× sequential (~4s); took {elapsed:?}"
    );
}

/// An EMPTY supervised set awaits the external shutdown and returns Ok — it
/// must NOT short-circuit (the defensive guard; a 0-RestHttp-listener config
/// in 5b-ii must still wait for shutdown, not exit immediately).
#[tokio::test]
async fn supervise_task_set_empty_set_awaits_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let (shutdown_tx, _rx) = watch::channel(false);

    let start = std::time::Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(
            app,
            async {
                tokio::time::sleep(Duration::from_millis(150)).await;
            },
            shutdown_tx,
            vec![],
        ),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_ok(),
        "empty set must return Ok after shutdown: {res:?}"
    );
    assert!(
        start.elapsed() >= Duration::from_millis(100),
        "empty set must AWAIT shutdown, not short-circuit; returned in {:?}",
        start.elapsed()
    );
}

/// Two tasks BOTH dying before the flip → the supervisor fails (Err), but
/// EXACTLY ONE `SUPERVISOR_LOOP_DIED` is audited (the first the set surfaces;
/// the second is a post-flip wind-down — logged, not audited).  Which one is
/// "first" is `FuturesUnordered`-nondeterministic, so assert the COUNT.
#[tokio::test]
async fn two_pre_flip_deaths_audit_exactly_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path())).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let app_q = app.clone();

    let (shutdown_tx, _rx) = watch::channel(false);
    let t1 = tokio::spawn(async { panic!("injected panic A") });
    let t2 = tokio::spawn(async { panic!("injected panic B") });
    let shutdown = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
    };

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::supervise_task_set(
            app,
            shutdown,
            shutdown_tx,
            vec![
                SupervisedTask::runs_until_shutdown("loop-a", t1),
                SupervisedTask::runs_until_shutdown("loop-b", t2),
            ],
        ),
    )
    .await
    .expect("supervise must not hang");
    assert!(
        res.is_err(),
        "a pre-flip death must fail the supervisor: {res:?}"
    );

    let mut count = 0usize;
    for entity in ["loop-a", "loop-b"] {
        let audits = audit_log::list_for_entity(app_q.db(), "supervisor", entity, 10)
            .await
            .expect("query audits");
        count += audits
            .iter()
            .filter(|a| a.event_type == "SUPERVISOR_LOOP_DIED")
            .count();
    }
    assert_eq!(
        count, 1,
        "exactly ONE pre-flip death is the audited restart cause (got {count})"
    );
}

// ─── RS-2 piece-5b-ii — ingress listener boot wiring ─────────────────────

const REST_FN: &str = "4000000001";

/// `cfg_toml` + one `RestHttp` ingress listener (port 0 = ephemeral bind).
fn cfg_toml_rest(dir: &Path, listen_addr: &str, port: u16) -> String {
    format!(
        "{}\n[[listeners]]\ntype = \"rest_http\"\nport = {port}\n\
         driver_id = \"drv-rest\"\nfn = \"{REST_FN}\"\nlisten_addr = \"{listen_addr}\"\n",
        cfg_toml(dir)
    )
}

async fn empty_registry(app: &App) -> Arc<BindingsRegistry> {
    let dps: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::new(Ok(common::ack("t"))));
    Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &NoLoader)
            .await
            .expect("build_from_db"),
    )
}

fn cash_slot() -> payment_methods::NewPaymentMethod {
    payment_methods::NewPaymentMethod {
        fn_id: REST_FN.to_string(),
        pay_index: 1,
        name: "Готівка".to_string(),
        iscash: true,
    }
}

/// A loopback `RestHttp` listener with a valid D1 cash baseline boots through
/// the full preflight → bind → spawn → supervise path and shuts down cleanly.
#[tokio::test]
async fn rest_http_listener_boots_and_shuts_down() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml_rest(dir.path(), "127.0.0.1", 0)).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    fn_cfg::insert(app.db(), &fn_config(REST_FN))
        .await
        .expect("seed listener FN in fiscal_number_config");
    payment_methods::insert(app.db_secure(), &cash_slot())
        .await
        .expect("seed D1 cash slot");
    let registry = empty_registry(&app).await;

    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        supervisor::run_with_registry(app, registry, shutdown),
    )
    .await
    .expect("supervisor must not hang");
    assert!(
        res.is_ok(),
        "a loopback RestHttp listener must boot + supervise + shut down cleanly: {res:?}"
    );
}

/// A NON-loopback `RestHttp` bind refuses to boot (D2 loopback-only pilot) —
/// before any task is spawned.
#[tokio::test]
async fn non_loopback_rest_listener_fails_boot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml_rest(dir.path(), "0.0.0.0", 0)).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    payment_methods::insert(app.db_secure(), &cash_slot())
        .await
        .expect("seed D1 cash slot");
    let registry = empty_registry(&app).await;

    let res = supervisor::run_with_registry(app, registry, async {}).await;
    let err = res.expect_err("non-loopback RestHttp must fail boot");
    assert!(
        format!("{err:#}").contains("loopback"),
        "boot error must name the loopback guard: {err:#}"
    );
}

/// A `RestHttp` FN whose D1 cash slot is missing refuses to boot (D1 preflight).
#[tokio::test]
async fn rest_listener_missing_cash_slot_fails_boot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml_rest(dir.path(), "127.0.0.1", 0)).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    // FN is configured (passes the main-FN check) but has only a cashless slot
    // — no active CASH baseline → the D1 preflight fails.
    fn_cfg::insert(app.db(), &fn_config(REST_FN))
        .await
        .expect("seed listener FN in fiscal_number_config");
    payment_methods::insert(
        app.db_secure(),
        &payment_methods::NewPaymentMethod {
            fn_id: REST_FN.to_string(),
            pay_index: 2,
            name: "Картка".to_string(),
            iscash: false,
        },
    )
    .await
    .expect("seed cashless slot");
    let registry = empty_registry(&app).await;

    let res = supervisor::run_with_registry(app, registry, async {}).await;
    let err = res.expect_err("missing D1 cash slot must fail boot");
    assert!(
        format!("{err:#}").contains("D1"),
        "boot error must name the D1 preflight: {err:#}"
    );
}

// `rest_listener_unknown_fn_fails_boot` was RETIRED on 2026-12-05 (operator ruling: the
// gateway starts first, the register is added afterwards). Its security property — a stray
// secure-DB cash slot must not let a client reach the ledger for an unconfigured FN — is
// pinned, with the same setup, by
// `pilot_boot_without_fn::unregistered_fn_listener_boots_not_provisioned_and_reaches_no_ledger`.

/// Two `RestHttp` listeners for the SAME fiscal_number → boot fails in the
/// dedup pre-pass (one ingress front per FN, invariant #2), before any bind —
/// so no FN-config / D1 seeding is needed to reach it.
#[tokio::test]
async fn duplicate_rest_fn_fails_boot() {
    let dir = tempfile::tempdir().expect("tempdir");
    // cfg_toml_rest adds one RestHttp listener for REST_FN; append a SECOND for
    // the same FN on a different port (a 127.0.0.1/::1 split would be the same).
    let toml = format!(
        "{}\n[[listeners]]\ntype = \"rest_http\"\nport = 0\n\
         driver_id = \"drv-rest-2\"\nfn = \"{REST_FN}\"\nlisten_addr = \"127.0.0.1\"\n",
        cfg_toml_rest(dir.path(), "127.0.0.1", 0)
    );
    let cfg = AppConfig::from_toml(&toml).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let registry = empty_registry(&app).await;

    let res = supervisor::run_with_registry(app, registry, async {}).await;
    let err = res.expect_err("two RestHttp listeners for one FN must fail boot");
    assert!(
        format!("{err:#}").contains("duplicate RestHttp listener"),
        "boot error must name the duplicate-FN guard: {err:#}"
    );
}
