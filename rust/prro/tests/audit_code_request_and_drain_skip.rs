//! Audit-log evidence for an accepted offline-code request (T=112).
//!
//! Found live: `prro admin request-offline-codes` was accepted by the tax service — codes
//! stored, chain seed advanced, `chain_seed_transitions` witness written — and `audit_log`
//! held no row about it. The accepted outcome now writes ONE `OFFLINE_CODES_RECEIVED` row on
//! the register's `node_state` entity, inside the same transaction that stores the codes.
//!
//! Pins:
//!   - `an_accepted_code_request_is_recorded_in_the_audit_log` — exactly one row per accepted
//!     request, counts right, no code value in the payload, `requested_by` names the caller;
//!   - `an_accepted_code_request_is_recorded_in_the_same_transaction_as_the_codes` — when the
//!     audit row cannot be written, the codes, the seed advance and the witness are rolled
//!     back with it (a test-only SQLite trigger is the failure seam);
//!   - `a_refused_code_request_records_no_codes_received` — a pre-wire refusal ("drain
//!     first") and a tax-service rejection write no such row.

mod common;

use std::sync::Arc;

use prro::config::AppConfig;
use prro::db::models::enums::{FiscalMode, NodeMode, OfflineSessionState, ShiftState};
use prro::db::models::ids::{DocumentId, OfflineSessionId};
use prro::db::repositories::fiscal_number_config as fn_repo;
use prro::db::repositories::fiscal_number_config::NewFnConfig;
use prro::db::repositories::node_state;
use prro::db::types::{DbDocumentId, DbOfflineSessionId};
use prro::services::offline_sync::offline_code_replenish::{
    OfflineCodeReplenishService, ReplenishError, RequestedBy, EVENT_CODES_RECEIVED,
};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::{CheckSignBlob, OfflineCodesResponse};
use prro::transports::dps::error::DpsError;
use prro::{App, ScheduledDrainOutcome};
use sqlx::SqlitePool;
use uuid::Uuid;

use common::scripted_dps::ScriptedDps;
use common::{det_signing_ctx, StubDpsChannel};

const FN: &str = "4000162280";
const FN2: &str = "4000162281";
const TN: &str = "13667753";
const SKIP_NOT_GOING_ONLINE: &str = "OFFLINE_DRAIN_SKIPPED_NOT_GOING_ONLINE";
const SKIP_EMPTY_BACKLOG: &str = "OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG";

// ─── Helpers ──────────────────────────────────────────────────────────────────

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir
        .path()
        .join("audit_codes.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let toml_text = format!(
        r#"
app_name = "prro"
version  = "0.1.0"

[database]
db_path = "{db_path}"
secure_db_path = "{db_path}_secure"

[admin_ui]
enabled = false
listen  = "127.0.0.1:8443"
"#
    );
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    let app = App::boot(cfg).await.unwrap();
    (dir, app)
}

async fn seed_fn(app: &App) {
    let pool = app.db();
    fn_repo::insert(
        pool,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: TN.into(),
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
        },
    )
    .await
    .unwrap();
    node_state::upsert_initial(pool, FN, NodeMode::Online, ShiftState::Opened, 7)
        .await
        .unwrap();
}

fn new_scripted() -> Arc<ScriptedDps> {
    use std::sync::atomic::AtomicUsize;
    Arc::new(ScriptedDps::new(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ))
}

fn codes_resp(codes: &[&str]) -> OfflineCodesResponse {
    OfflineCodesResponse {
        codes: codes.iter().map(|s| s.to_string()).collect(),
    }
}

/// `(entity_type, entity_id, severity, payload)` of every `OFFLINE_CODES_RECEIVED` row, oldest
/// first.
async fn codes_received_rows(pool: &SqlitePool) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT entity_type, entity_id, severity, event_payload_json FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(EVENT_CODES_RECEIVED)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn seed_bytes(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// One OFFLINE_LOCAL_ACK document of an open offline session: an undrained backlog, which
/// makes the replenish refuse BEFORE the wire ("drain first").
async fn seed_undrained_offline_doc(pool: &SqlitePool) {
    let session_id = OfflineSessionId::new();
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, ?, '2026-12-09T00:00:00Z')",
    )
    .bind(DbOfflineSessionId(session_id))
    .bind(FN)
    .bind(OfflineSessionState::Open.as_str())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO fiscal_documents( \
            document_id, request_id, fiscal_number, lnd, doc_type, state, \
            backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, \
            offline_session_id, offline_fiscal_no, offline_fiscal_date \
         ) VALUES ( \
            ?, ?, ?, 5, 'SELL', 'OFFLINE_LOCAL_ACK', \
            'b', 't', 'OFFLINE', '2026-12-09T00:00:00Z', \
            '{}', ?, ?, 1, '2026-12-09T00:00:00Z' \
         )",
    )
    .bind(DbDocumentId(DocumentId::new()))
    .bind(Uuid::now_v7().as_bytes().to_vec())
    .bind(FN)
    .bind(vec![0u8; 32])
    .bind(DbOfflineSessionId(session_id))
    .execute(pool)
    .await
    .unwrap();
}

// ─── Fix A ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_accepted_code_request_is_recorded_in_the_audit_log() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let pool = app.db().clone();

    // The manual command's entry: `replenish`.
    let stub = new_scripted();
    stub.push_ask_codes(Ok(codes_resp(&["code-A", "code-B", "code-C"])));
    let svc =
        OfflineCodeReplenishService::new(app.clone(), stub.clone(), Arc::new(det_signing_ctx()));
    let summary = svc.replenish(FN, TN, 1, 3).await.expect("accepted");
    assert_eq!(summary.codes_received, 3);

    let rows = codes_received_rows(&pool).await;
    assert_eq!(rows.len(), 1, "exactly one OFFLINE_CODES_RECEIVED row");
    let (entity_type, entity_id, severity, payload_text) = &rows[0];
    assert_eq!(entity_type, "node_state");
    assert_eq!(entity_id, FN);
    assert_eq!(severity, "INFO");
    for code in ["code-A", "code-B", "code-C"] {
        assert!(
            !payload_text.contains(code),
            "no code value in the payload: {payload_text}"
        );
    }
    let payload: serde_json::Value = serde_json::from_str(payload_text).unwrap();
    assert_eq!(payload["fiscal_number"], FN);
    assert_eq!(payload["codes_received"], 3);
    assert_eq!(payload["inserted"], 3);
    assert_eq!(payload["deduped"], 0);
    assert_eq!(
        payload["lnd_at_write"], 7,
        "the witness's ordinal (next_lnd)"
    );
    assert_eq!(payload["requested_by"], "operator");

    // The running service's entry: `replenish_signed_by(.., RequestedBy::Service)`.
    let stub2 = new_scripted();
    stub2.push_ask_codes(Ok(codes_resp(&["code-D", "code-E"])));
    let sign_ctx = det_signing_ctx();
    OfflineCodeReplenishService::replenish_signed_by(
        &app,
        stub2.as_ref(),
        &sign_ctx,
        FN,
        TN,
        1,
        2,
        RequestedBy::Service,
    )
    .await
    .expect("accepted");

    let rows = codes_received_rows(&pool).await;
    assert_eq!(rows.len(), 2, "one row per accepted request");
    let payload: serde_json::Value = serde_json::from_str(&rows[1].3).unwrap();
    assert_eq!(payload["codes_received"], 2);
    assert_eq!(payload["requested_by"], "service");
}

#[tokio::test]
async fn an_accepted_code_request_is_recorded_in_the_same_transaction_as_the_codes() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let pool = app.db().clone();
    let seed_before = seed_bytes(&pool).await;

    // Failure seam (test-only): the audit insert of this one event aborts. If the row were
    // written outside the storing transaction, the codes / seed / witness would survive.
    sqlx::query(
        "CREATE TRIGGER test_fail_codes_received BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'OFFLINE_CODES_RECEIVED' \
         BEGIN SELECT RAISE(ABORT, 'test: audit write refused'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    let stub = new_scripted();
    stub.push_ask_codes(Ok(codes_resp(&["code-A", "code-B"])));
    let svc =
        OfflineCodeReplenishService::new(app.clone(), stub.clone(), Arc::new(det_signing_ctx()));
    let res = svc.replenish(FN, TN, 1, 2).await;
    assert!(
        matches!(res, Err(ReplenishError::Internal(_))),
        "the storing transaction must fail with the audit write: {res:?}"
    );

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?"
        )
        .await,
        0,
        "codes rolled back with the audit row"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM chain_seed_transitions WHERE fiscal_number = ?"
        )
        .await,
        0,
        "witness rolled back with the audit row"
    );
    assert_eq!(
        seed_bytes(&pool).await,
        seed_before,
        "seed advance rolled back"
    );
    assert!(codes_received_rows(&pool).await.is_empty());
}

#[tokio::test]
async fn a_refused_code_request_records_no_codes_received() {
    // (a) Pre-wire refusal: an undrained offline backlog → "drain first", nothing sent.
    {
        let (_dir, app) = boot_app().await;
        seed_fn(&app).await;
        let pool = app.db().clone();
        seed_undrained_offline_doc(&pool).await;

        let stub = new_scripted();
        stub.push_ask_codes(Ok(codes_resp(&["code-A"])));
        let svc = OfflineCodeReplenishService::new(
            app.clone(),
            stub.clone(),
            Arc::new(det_signing_ctx()),
        );
        let res = svc.replenish(FN, TN, 1, 1).await;
        assert!(
            matches!(res, Err(ReplenishError::UndrainedOfflineBacklog { .. })),
            "pre-wire refusal expected: {res:?}"
        );
        assert!(stub.calls().is_empty(), "nothing went on the wire");
        assert!(codes_received_rows(&pool).await.is_empty());
    }

    // (b) The tax service rejects: no codes, no row.
    {
        let (_dir, app) = boot_app().await;
        seed_fn(&app).await;
        let pool = app.db().clone();

        let stub = new_scripted();
        stub.push_ask_codes(Err(DpsError::Server {
            code: -8,
            message: "rejected".into(),
        }));
        let svc = OfflineCodeReplenishService::new(
            app.clone(),
            stub.clone(),
            Arc::new(det_signing_ctx()),
        );
        let res = svc.replenish(FN, TN, 1, 1).await;
        assert!(
            matches!(res, Err(ReplenishError::DpsServer { .. })),
            "{res:?}"
        );
        assert!(codes_received_rows(&pool).await.is_empty());
    }
}

// ─── Fix B: the scheduled drain does not repeat the same skip row ────────────

/// A second register on the same gateway (config + node_state), ONLINE.
async fn seed_second_register(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN2)
    .execute(pool)
    .await
    .unwrap();
    node_state::upsert_initial(pool, FN2, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
}

async fn skip_rows(pool: &SqlitePool, fiscal_number: &str, event_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ?",
    )
    .bind(fiscal_number)
    .bind(event_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Throwaway drain deps: every skip path returns before any wire call, and the stub's empty
/// queue panics if one is ever made.
struct DrainDeps {
    dps: StubDpsChannel,
    signing_ctx: prro::services::write_path::stage_sign::SigningContext,
    fn_sign: CheckSignBlob,
}

fn drain_deps() -> DrainDeps {
    DrainDeps {
        dps: StubDpsChannel::with_queue(Vec::new()),
        signing_ctx: det_signing_ctx(),
        fn_sign: CheckSignBlob(vec![0xAB, 0xCD]),
    }
}

/// One tick of the supervisor's drain loop for one register: the scheduled entry.
async fn scheduled_tick(app: &App, deps: &DrainDeps, fiscal_number: &str) {
    let view = RuntimeView {
        dps: &deps.dps,
        signing_ctx: &deps.signing_ctx,
        fn_sign: &deps.fn_sign,
    };
    match app
        .drain_offline_backlog_scheduled(fiscal_number, &view)
        .await
        .expect("scheduled drain")
    {
        ScheduledDrainOutcome::Ran(summary) => assert_eq!(summary.backlog_size_before(), 0),
        ScheduledDrainOutcome::SkippedBackoff { .. } => {
            panic!("a skip is not a hold: no backoff expected")
        }
    }
}

#[tokio::test]
async fn a_register_that_is_simply_online_gets_one_skip_row_not_one_per_tick() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let deps = drain_deps();

    for _ in 0..5 {
        scheduled_tick(&app, &deps, FN).await;
    }

    assert_eq!(
        skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await,
        1,
        "five ticks on an ONLINE register → one skip row"
    );
    assert_eq!(deps.dps.call_count(), 0);
}

#[tokio::test]
async fn after_another_node_event_the_next_skip_is_recorded_again() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let deps = drain_deps();

    scheduled_tick(&app, &deps, FN).await;
    scheduled_tick(&app, &deps, FN).await;
    assert_eq!(skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await, 1);

    // Another node-level event on the register, through a real writer: an accepted code
    // request writes OFFLINE_CODES_RECEIVED on the register's `node_state` entity.
    let stub = new_scripted();
    stub.push_ask_codes(Ok(codes_resp(&["code-A"])));
    let svc =
        OfflineCodeReplenishService::new(app.clone(), stub.clone(), Arc::new(det_signing_ctx()));
    svc.replenish(FN, TN, 1, 1).await.expect("accepted");

    scheduled_tick(&app, &deps, FN).await;
    scheduled_tick(&app, &deps, FN).await;
    assert_eq!(
        skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await,
        2,
        "the skip after another node event is recorded again — once"
    );
}

#[tokio::test]
async fn two_registers_do_not_hide_each_others_skips() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    seed_second_register(app.db()).await;
    let deps = drain_deps();

    for _ in 0..3 {
        scheduled_tick(&app, &deps, FN).await;
        scheduled_tick(&app, &deps, FN2).await;
    }

    assert_eq!(skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await, 1);
    assert_eq!(
        skip_rows(app.db(), FN2, SKIP_NOT_GOING_ONLINE).await,
        1,
        "the other register's skip must not hide this register's first skip"
    );
}

#[tokio::test]
async fn a_different_skip_kind_after_the_first_is_recorded() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let deps = drain_deps();

    scheduled_tick(&app, &deps, FN).await;
    assert_eq!(skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await, 1);

    // GOING_ONLINE with no offline session → the empty-backlog skip.
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(NodeMode::GoingOnline.as_str())
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    scheduled_tick(&app, &deps, FN).await;
    scheduled_tick(&app, &deps, FN).await;

    assert_eq!(skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await, 1);
    assert_eq!(
        skip_rows(app.db(), FN, SKIP_EMPTY_BACKLOG).await,
        1,
        "a different skip kind is written, then not repeated"
    );
}

/// The explicit entry (`App::drain_offline_backlog_with` → `backlog_drain::drain`) keeps
/// recording its skip every time: an explicit drain is an event of its own. Only the
/// supervisor's scheduled entry de-duplicates.
#[tokio::test]
async fn an_explicit_drain_records_its_skip_every_time() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let deps = drain_deps();
    let view = RuntimeView {
        dps: &deps.dps,
        signing_ctx: &deps.signing_ctx,
        fn_sign: &deps.fn_sign,
    };

    for _ in 0..2 {
        let summary = app
            .drain_offline_backlog_with(FN, &view)
            .await
            .expect("explicit drain");
        assert_eq!(summary.backlog_size_before(), 0);
    }

    assert_eq!(
        skip_rows(app.db(), FN, SKIP_NOT_GOING_ONLINE).await,
        2,
        "two explicit drains → two skip rows"
    );
}

// ─── A code request the tax service did not accept ───────────────────────────

/// `(event_type, severity, payload)` of every unaccepted-request row on the register's
/// `node_state` entity, oldest first.
async fn unaccepted_rows(pool: &SqlitePool) -> Vec<(String, String, serde_json::Value)> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT event_type, severity, event_payload_json FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? \
           AND event_type IN ('OFFLINE_CODES_REQUEST_REFUSED', 'OFFLINE_CODES_REQUEST_AMBIGUOUS') \
         ORDER BY audit_id",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(e, s, p)| (e, s, serde_json::from_str(&p).unwrap()))
        .collect()
}

#[tokio::test]
async fn a_code_request_rejected_by_the_tax_service_is_recorded_as_refused() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let stub = new_scripted();
    stub.push_ask_codes(Err(DpsError::Server {
        code: -8,
        message: "rejected".into(),
    }));
    let svc =
        OfflineCodeReplenishService::new(app.clone(), stub.clone(), Arc::new(det_signing_ctx()));
    let res = svc.replenish(FN, TN, 1, 1).await;
    assert!(
        matches!(res, Err(ReplenishError::DpsServer { code: -8, .. })),
        "{res:?}"
    );

    let rows = unaccepted_rows(app.db()).await;
    assert_eq!(rows.len(), 1, "exactly one row: {rows:?}");
    let (event, severity, payload) = &rows[0];
    assert_eq!(event, "OFFLINE_CODES_REQUEST_REFUSED");
    assert_eq!(severity, "WARNING");
    assert_eq!(payload["fiscal_number"], FN);
    assert_eq!(payload["dps_code"], -8);
    assert_eq!(payload["dps_message"], "rejected");
    assert_eq!(payload["requested_by"], "operator");
    assert!(codes_received_rows(app.db()).await.is_empty());
}

#[tokio::test]
async fn a_code_request_without_an_answer_is_recorded_as_ambiguous() {
    let (_dir, app) = boot_app().await;
    seed_fn(&app).await;
    let stub = new_scripted();
    stub.push_ask_codes(Err(DpsError::Transport("connection reset".into())));
    let svc =
        OfflineCodeReplenishService::new(app.clone(), stub.clone(), Arc::new(det_signing_ctx()));
    let res = svc.replenish(FN, TN, 1, 1).await;
    assert!(
        matches!(res, Err(ReplenishError::DpsTransport(_))),
        "{res:?}"
    );

    let rows = unaccepted_rows(app.db()).await;
    assert_eq!(rows.len(), 1, "exactly one row: {rows:?}");
    let (event, severity, payload) = &rows[0];
    assert_eq!(event, "OFFLINE_CODES_REQUEST_AMBIGUOUS");
    assert_eq!(severity, "CRITICAL");
    assert_eq!(payload["fiscal_number"], FN);
    assert!(
        payload["error"]
            .as_str()
            .unwrap()
            .contains("connection reset"),
        "{payload}"
    );
    assert!(payload["reason"].is_string());
    assert_eq!(payload["requested_by"], "operator");
    assert!(codes_received_rows(app.db()).await.is_empty());
}

#[tokio::test]
async fn an_accepted_or_pre_wire_refused_code_request_records_neither_refused_nor_ambiguous() {
    // Accepted.
    {
        let (_dir, app) = boot_app().await;
        seed_fn(&app).await;
        let stub = new_scripted();
        stub.push_ask_codes(Ok(codes_resp(&["code-A"])));
        let svc = OfflineCodeReplenishService::new(
            app.clone(),
            stub.clone(),
            Arc::new(det_signing_ctx()),
        );
        svc.replenish(FN, TN, 1, 1).await.expect("accepted");
        assert!(unaccepted_rows(app.db()).await.is_empty());
    }
    // Refused before the wire ("drain first"): nothing changed, nothing recorded.
    {
        let (_dir, app) = boot_app().await;
        seed_fn(&app).await;
        seed_undrained_offline_doc(app.db()).await;
        let stub = new_scripted();
        stub.push_ask_codes(Ok(codes_resp(&["code-A"])));
        let svc = OfflineCodeReplenishService::new(
            app.clone(),
            stub.clone(),
            Arc::new(det_signing_ctx()),
        );
        let res = svc.replenish(FN, TN, 1, 1).await;
        assert!(
            matches!(res, Err(ReplenishError::UndrainedOfflineBacklog { .. })),
            "{res:?}"
        );
        assert!(unaccepted_rows(app.db()).await.is_empty());
    }
}
