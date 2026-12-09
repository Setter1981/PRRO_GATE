//! Where `prro admin reset-stop-mode` sends a register.
//!
//! `GOING_ONLINE` means "an offline session is being drained": sales are refused in it, the
//! return-online probe skips it, and only the backlog drain takes a register out of it — and the
//! drain does nothing for a register with no open/draining offline session. So a register sent to
//! `GOING_ONLINE` with nothing to drain stays there and cannot sell.
//!
//! The first test drives, after the reset, ONE pass of every piece of background work the
//! supervisor runs that could move a node's mode (`runtime/supervisor.rs`): the boot
//! reconciliation a restart runs before any loop, the backlog drain, the return-online probe, the
//! online convergence, the held-evidence probe and the 24h auto-Z. The other loops (inbox reaper,
//! backup, registry reload, cashier-roles refresh, automatic offline-code request) do not write
//! `node_state.mode`. Then a sale goes through the live write path.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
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
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::runtime::key_loader::build_fn_sign;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::{held_evidence_probe, ReconciliationRuntime, RuntimeView};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

const FN: &str = "4000000077";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const NOW: &str = "2026-06-09T12:30:00Z";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
/// Real DER DSTU-4145 cert so `build_fn_sign` (real CMS over the FN) succeeds.
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── A tax service that accepts everything ─────────────────────────────────

/// Answers any number of calls: `send_chk` → a fresh Sent ack, `last_chk` → KVT1 evidence for the
/// last one. The tests never contact the real tax service.
struct AcceptingDps {
    sends: AtomicUsize,
}

impl AcceptingDps {
    fn new() -> Self {
        Self {
            sends: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl DpsChannel for AcceptingDps {
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }

    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("DPS-SFN-{n}"),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn last_chk(&self, _f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let n = self.sends.load(Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("DPS-SFN-{}", n.saturating_sub(1)),
            id_sign: vec![],
            data_sign: vec![0xA0u8.wrapping_add(n as u8); 64],
        })
    }

    async fn ping(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn status_rro(&self, _f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }

    async fn info_rro(&self, _f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("stub: no operator list".into()))
    }

    async fn ask_offline_codes(&self, _e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal(
            "stub: codes are seeded, not asked".into(),
        ))
    }
}

// ─── App + registry + write path ────────────────────────────────────────────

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
listen  = "127.0.0.1:8444"
"#
    )
}

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("reset.db");
    std::mem::forget(dir);
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"));
    App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap()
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

/// A booted register: FN config, one cashier, an ONLINE node with a closed shift (the
/// post-reconcile baseline), and the live write path built exactly as the supervisor builds it.
struct Register {
    app: App,
    registry: Arc<BindingsRegistry>,
    write_path: Arc<dyn WritePathEntry>,
}

async fn register() -> Register {
    let app = boot_app().await;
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
    let dps: Arc<dyn DpsChannel> = Arc::new(AcceptingDps::new());
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
            .await
            .expect("build_from_db"),
    );
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let write_path = production_write_path_with_clock(
        app.clone(),
        registry.clone(),
        Arc::new(FixedClock::from_rfc3339(NOW)),
    );
    Register {
        app,
        registry,
        write_path,
    }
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
        business_ts: Some("2026-06-09T12:00:00Z".into()),
        total_sum_kop: total,
    }
}

/// Insert a fresh inbox row and drive it through the live write path.
async fn drive(r: &Register, entry: NewInboxEntry) -> Result<FiscalOutcome, FiscalError> {
    let row: InboxRow = match inbox::insert(r.app.db(), &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    r.write_path.fiscalize(&row).await
}

async fn open_online_shift(r: &Register) {
    let open = drive(
        r,
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-reset-OPEN", None),
    )
    .await
    .expect("SHIFT_OPEN must reach ACK online");
    assert_eq!(open.document_state, DocState::Ack);
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What the supervisor's tier-2 escalation (or any other halt) leaves: the node in `STOP_MODE`.
async fn put_in_stop_mode(pool: &SqlitePool) {
    let rows = sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(rows, 1);
}

async fn open_or_draining_sessions(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING')",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// One pass of every piece of supervisor work that could move the node's mode, in the order a
/// restart runs them (boot reconciliation first), each with the register's own binding and a
/// freshly built `fn_sign`, exactly as `runtime/supervisor.rs` builds them.
async fn one_pass_of_the_supervisor(r: &Register) {
    let b = r.registry.get(FN).expect("register binding");
    let fn_sign = build_fn_sign(&b.sign_ctx.session, FN).expect("fn_sign");
    let view = || RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    let clock = FixedClock::from_rfc3339(NOW);

    // Boot reconciliation (supervisor 5c, what a restart runs before any loop).
    r.app
        .reconcile_pending_with(ReconciliationRuntime::single_fn(view()))
        .await
        .expect("boot reconciliation");
    // Backlog drain loop.
    r.app
        .drain_offline_backlog_scheduled(FN, &view())
        .await
        .expect("drain tick");
    // Return-online probe loop.
    return_online_probe::run_tick_for_fn(r.app.db(), b.dps.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    // Online convergence loop.
    r.app
        .converge_online_for_fn(FN, &view())
        .await
        .expect("convergence tick");
    // Held-evidence probe loop.
    held_evidence_probe::run_tick_for_fn(r.app.db(), &view(), FN)
        .await
        .expect("held-evidence probe tick");
    // 24h auto-Z loop.
    r.app
        .auto_z_close_over_limit_for_fn(FN, &clock, &view())
        .await
        .expect("auto-Z tick");
}

// ════════════════════════════════════════════════════════════════════════

/// An ONLINE-origin register with an open online shift and NO offline session, halted in
/// `STOP_MODE`, reset by the operator: after one pass of the supervisor's background work a sale
/// must be accepted. Sending it to `GOING_ONLINE` leaves it there for good — nothing drains, so
/// nothing promotes it — and every sale is refused with `NODE_GOING_ONLINE`.
#[tokio::test]
async fn after_a_stop_is_reset_a_register_without_an_offline_session_can_sell_again() {
    let r = register().await;
    open_online_shift(&r).await;
    assert_eq!(open_or_draining_sessions(r.app.db()).await, 0);
    put_in_stop_mode(r.app.db()).await;

    prro::admin::reset_stop_mode(r.app.db(), FN, "tax service reachable again; checked")
        .await
        .expect("reset from STOP_MODE");

    one_pass_of_the_supervisor(&r).await;

    let sale = drive(
        &r,
        entry("SELL", SELL_PAYLOAD, "idem-reset-SELL-1", Some(TOTAL_KOP)),
    )
    .await;
    let mode = node_mode(r.app.db()).await;
    match sale {
        Ok(outcome) => assert_eq!(outcome.document_state, DocState::Ack, "the sale is issued"),
        Err(e) => panic!("the sale after the reset was refused (node mode {mode}): {e:?}"),
    }
    assert_eq!(mode, "ONLINE");
}

/// A register halted with an OPEN offline session and an undrained offline sale: the reset sends
/// it to `GOING_ONLINE`, and one pass of the supervisor's drain (tax service accepting) drains the
/// backlog, closes the session and promotes the node to `ONLINE`.
#[tokio::test]
async fn with_an_open_offline_session_a_reset_goes_through_the_drain() {
    let r = register().await;
    open_online_shift(&r).await;
    prro::admin::go_offline(r.app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..20).map(|j| format!("RESET-CODE-{j}")).collect();
    prro::admin::seed_dps_offline_codes(r.app.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    let offline_sale = drive(
        &r,
        entry("SELL", SELL_PAYLOAD, "idem-reset-SELL-OFF", Some(TOTAL_KOP)),
    )
    .await
    .expect("offline sale");
    assert_eq!(offline_sale.document_state, DocState::OfflineLocalAck);
    // The sale and the session's opening document rest undrained.
    assert!(docs_in_state(r.app.db(), "OFFLINE_LOCAL_ACK").await >= 1);
    put_in_stop_mode(r.app.db()).await;

    let outcome = prro::admin::reset_stop_mode(r.app.db(), FN, "tax service reachable again")
        .await
        .expect("reset from STOP_MODE");
    assert_eq!(outcome.mode_after, "GOING_ONLINE");
    assert_eq!(node_mode(r.app.db()).await, "GOING_ONLINE");

    let b = r.registry.get(FN).expect("register binding");
    let fn_sign = build_fn_sign(&b.sign_ctx.session, FN).expect("fn_sign");
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    let ran = r
        .app
        .drain_offline_backlog_scheduled(FN, &view)
        .await
        .expect("drain tick");
    assert!(
        matches!(ran, prro::ScheduledDrainOutcome::Ran(_)),
        "the drain runs: {ran:?}"
    );
    assert_eq!(docs_in_state(r.app.db(), "OFFLINE_LOCAL_ACK").await, 0);
    assert_eq!(open_or_draining_sessions(r.app.db()).await, 0);
    assert_eq!(node_mode(r.app.db()).await, "ONLINE");
}

async fn docs_in_state(pool: &SqlitePool, state: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND state = ?",
    )
    .bind(FN)
    .bind(state)
    .fetch_one(pool)
    .await
    .unwrap()
}

// ─── Database-only registers (no write path needed) ─────────────────────────

/// A register with its config and an ONLINE node with an open shift — the real migration set,
/// nothing else.
async fn bare_register() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("reset_bare.db"))
        .await
        .expect("open_pool runs migrations");
    fn_cfg::insert(&pool, &fn_config())
        .await
        .expect("seed FN config");
    sqlx::query(
        "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd) \
         VALUES (?, 'ONLINE', 'OPENED', 100)",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    (dir, pool)
}

async fn seed_session(pool: &SqlitePool, state: &str) {
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, ?, '2026-06-09T11:00:00Z')",
    )
    .bind(uuid::Uuid::now_v7().as_bytes().to_vec())
    .bind(FN)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
}

async fn reset_audits(pool: &SqlitePool) -> Vec<serde_json::Value> {
    let rows: Vec<String> = sqlx::query_scalar(
        // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` —
        // globally unique and monotonic, so it is a total order on its own.
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'ADMIN_STOP_MODE_RESET' ORDER BY audit_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|p| serde_json::from_str(p).unwrap())
        .collect()
}

/// The audit row and the command's outcome say where the register was sent, in both cases.
#[tokio::test]
async fn the_reset_records_where_it_sent_the_register() {
    for (session, want) in [(None, "ONLINE"), (Some("OPEN"), "GOING_ONLINE")] {
        let (_d, pool) = bare_register().await;
        if let Some(state) = session {
            seed_session(&pool, state).await;
        }
        put_in_stop_mode(&pool).await;

        let outcome = prro::admin::reset_stop_mode(&pool, FN, "operator checked the cause")
            .await
            .expect("reset from STOP_MODE");
        assert_eq!(outcome.mode_after, want, "outcome, session {session:?}");
        assert_eq!(node_mode(&pool).await, want, "node, session {session:?}");
        let audits = reset_audits(&pool).await;
        assert_eq!(audits.len(), 1, "one audit row, session {session:?}");
        assert_eq!(audits[0]["mode_before"], "STOP_MODE");
        assert_eq!(audits[0]["mode_after"], want, "audit, session {session:?}");
        assert_eq!(audits[0]["reason"], "operator checked the cause");
    }
}

/// Only a session still to be drained (`OPENING`, `OPEN`, `DRAINING`) sends the register through
/// the drain; a finished one (`CLOSED`, `ABORTED`) is not a backlog.
#[tokio::test]
async fn the_target_follows_the_offline_session_state() {
    for (state, want) in [
        ("OPENING", "GOING_ONLINE"),
        ("OPEN", "GOING_ONLINE"),
        ("DRAINING", "GOING_ONLINE"),
        ("CLOSED", "ONLINE"),
        ("ABORTED", "ONLINE"),
    ] {
        let (_d, pool) = bare_register().await;
        seed_session(&pool, state).await;
        put_in_stop_mode(&pool).await;

        let outcome = prro::admin::reset_stop_mode(&pool, FN, "operator checked the cause")
            .await
            .expect("reset from STOP_MODE");
        assert_eq!(outcome.mode_after, want, "session {state}");
        assert_eq!(node_mode(&pool).await, want, "session {state}");
    }
}

/// The pre-read sees `STOP_MODE`, but by the time the reset's transaction runs another writer has
/// moved the node (here to `BLOCKED`). The reset must fail loud and change nothing: its CAS is
/// guarded by `WHERE mode = 'STOP_MODE'`.
#[tokio::test]
async fn a_register_that_left_stop_mode_meanwhile_is_not_touched() {
    let (_d, pool) = bare_register().await;
    put_in_stop_mode(&pool).await;

    // The other writer holds the write lock with its change not yet committed: the reset's
    // pre-read still sees STOP_MODE, and its `BEGIN IMMEDIATE` waits (busy_timeout 5 s).
    let mut other = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *other)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET mode = 'BLOCKED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&mut *other)
        .await
        .unwrap();
    let reset_pool = pool.clone();
    let reset = tokio::spawn(async move {
        prro::admin::reset_stop_mode(&reset_pool, FN, "operator checked the cause").await
    });
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    sqlx::query("COMMIT").execute(&mut *other).await.unwrap();
    drop(other);

    let err = reset
        .await
        .unwrap()
        .expect_err("the node left STOP_MODE: the reset must not apply");
    // Normally the reset's pre-read ran while the other change was uncommitted, so it is the
    // CAS guard that refuses ("race detected"). On a machine so loaded that the reset task
    // first ran only after the commit, the pre-read refuses instead (`NotInStopMode`). Both
    // are "not applied"; the test must not depend on which one a scheduler produced.
    assert!(
        matches!(&err, prro::admin::AdminError::Infrastructure(m) if m.contains("race detected"))
            || matches!(&err, prro::admin::AdminError::NotInStopMode { .. }),
        "the reset refused because the node is no longer in STOP_MODE: {err:?}"
    );
    assert_eq!(node_mode(&pool).await, "BLOCKED");
    assert!(reset_audits(&pool).await.is_empty(), "no reset recorded");
}
