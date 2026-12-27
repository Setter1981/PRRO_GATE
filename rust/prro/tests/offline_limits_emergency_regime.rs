//! The emergency regime for offline work (owner's ruling 2026-12-16), through the REAL write path
//! with an injected clock.
//!
//! "For the period of martial law, a state of emergency or force majeure, settlement operations
//! in offline mode and the use of fiscal numbers from the range are ALLOWED beyond the terms set
//! by the law (longer than 36 hours in a row and 168 hours in a month)" — Law 265/95-ВР,
//! section II, transitional point 13. "Point 13 lifts ONLY the time limit; it does not cancel the
//! requirement of reserved numbers."
//!
//! Pinned here:
//!   - with both offline limits lifted, a session past 36 h and a register past 168 h in the
//!     month still issue receipts offline and may still ENTER offline (the automatic entry and
//!     the operator's command); the time is still counted and keeps growing past the limit;
//!   - with the limits lifted and no offline code to spare, the receipt is refused and the
//!     automatic entry does not happen — the regime never removes the numbers requirement;
//!   - a lifted limit passed is recorded ONCE per crossing (per session / per register and
//!     month), derived from the audit log, so a rebuilt binding writes no second row; each
//!     crossing on its own (one limit passed, the other not: that limit's row only); with the
//!     limit enforced, or through a gate with no policy, nothing new is written;
//!   - an edge the regime does not lift: once the shift is closed offline (an offline Z — what
//!     the unconditional auto-Z does at 24 h), no new shift opens until the link returns.
//!
//! The harness mirrors `t3_time_budgets.rs`. "The session is 36 h old" / "the month is past
//! 168 h" is set through the DURABLE anchors (`offline_sessions.opened_at`, a seeded CLOSED
//! session) relative to the fixed clock. The tax service is a stub; nothing leaves the machine.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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
use prro::runtime::ingress::inline_binding::{production_write_path_with_clock, InlineWritePath};
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::offline_regime::{self, LiftedLimits};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::time_budget::{self, Clock, FixedClock};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000031";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const OPEN_TS: &str = "2026-07-07T12:00:00Z";
const CLOCK_FRESH: &str = "2026-07-07T12:30:00Z";

/// Both offline enforcement toggles OFF — the bullets of the ruling, by the per-limit keys.
const BOTH_TOGGLES_OFF: &str =
    "[offline]\nenforce_offline_session_36h = false\nenforce_offline_month_168h = false\n";
/// The same by the regime's own key.
const REGIME: &str = "[offline]\nemergency_regime = true\n";

const H: i64 = 3600;

fn cfg_toml(db_path: &str, extra: &str) -> String {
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

{extra}
"#
    )
}

async fn boot_app(extra: &str) -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("emergency_regime.db");
    std::mem::forget(dir);
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"), extra);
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

async fn build_registry(app: &App, dps: Arc<dyn DpsChannel>) -> BindingsRegistry {
    fn_cfg::insert(
        app.db(),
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
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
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

async fn rebuild_registry(app: &App) -> BindingsRegistry {
    BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        shift_open_only_dps(),
        &FixtureLoader,
    )
    .await
    .expect("rebuild registry")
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

fn sell(idem: &str) -> NewInboxEntry {
    entry("SELL", SELL_PAYLOAD, idem, Some(TOTAL_KOP))
}

async fn drive(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
    e: NewInboxEntry,
) -> Result<FiscalOutcome, FiscalError> {
    let row: InboxRow = match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await
}

fn refused(result: Result<FiscalOutcome, FiscalError>) -> &'static str {
    match result {
        Err(FiscalError::OfflineRefused { code, .. }) => code,
        other => panic!("expected a retryable refusal, got {other:?}"),
    }
}

async fn free_codes(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes \
         WHERE fiscal_number = ? AND consumed_at IS NULL AND dps_code IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn docs(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn audit(pool: &SqlitePool, event_type: &str) -> Vec<(String, serde_json::Value)> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT severity, event_payload_json FROM audit_log WHERE event_type = ? ORDER BY rowid",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(s, p)| {
            (
                s,
                p.map(|p| serde_json::from_str(&p).unwrap())
                    .unwrap_or_default(),
            )
        })
        .collect()
}

async fn set_session_opened_at(pool: &SqlitePool, ts: &str) {
    let n = sqlx::query(
        "UPDATE offline_sessions SET opened_at = ? WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(ts)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "expected exactly one OPEN session to re-anchor");
}

async fn set_shift_open_business_ts(pool: &SqlitePool, ts: &str) {
    let n = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? \
         WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(ts)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "expected exactly one SHIFT_OPEN doc to re-anchor");
}

/// An earlier CLOSED offline session of the register.
async fn seed_closed_session(pool: &SqlitePool, opened_at: &str, closed_at: &str) {
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', ?, ?)",
    )
    .bind(FN)
    .bind(opened_at)
    .bind(closed_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_codes(pool: &SqlitePool, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("ER-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}

/// Boot with `extra` config → the register ONLINE with its shift opened online (SHIFT_OPEN
/// business_ts = OPEN_TS) → the production write path over a fixed clock.
async fn boot_opened_shift(extra: &str, clock_ts: &str) -> (App, Arc<dyn WritePathEntry>) {
    let app = boot_app(extra).await;
    let registry = build_registry(&app, shift_open_only_dps()).await;
    seed_boot_baseline(app.db()).await;
    let wp = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(clock_ts)),
    );
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-er-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN must ACK");
    assert_eq!(open.document_state, DocState::Ack);
    (app, wp)
}

async fn rebind(app: &App, clock_ts: &str) -> Arc<dyn WritePathEntry> {
    production_write_path_with_clock(
        app.clone(),
        Arc::new(rebuild_registry(app).await),
        Arc::new(FixedClock::from_rfc3339(clock_ts)),
    )
}

/// The tax service cannot be reached.
struct Unreachable;
#[async_trait]
impl DpsReachability for Unreachable {
    async fn reachable(&self, _timeout: Duration) -> bool {
        false
    }
}

/// The register ONLINE, its shift open online, the automatic entry on with a probe that never
/// reaches the tax service.
async fn outage_rig(extra: &str, clock_ts: &str) -> (App, Arc<dyn WritePathEntry>) {
    let app = boot_app(extra).await;
    let registry = Arc::new(build_registry(&app, shift_open_only_dps()).await);
    seed_boot_baseline(app.db()).await;
    let online = production_write_path_with_clock(
        app.clone(),
        registry.clone(),
        Arc::new(FixedClock::from_rfc3339(clock_ts)),
    );
    let open = drive(
        &*online,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-er-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN must ACK");
    assert_eq!(open.document_state, DocState::Ack);
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(
            app.clone(),
            registry,
            Arc::new(FixedClock::from_rfc3339(clock_ts)),
        )
        .with_reachability(Arc::new(Unreachable)),
    );
    (app, wp)
}

// ════════════════════════════════════════════════════════════════════════════
// 36 h lifted: a session past 36 h still issues receipts; the time is still counted.
// Edge: an offline Z closes the shift and the next one opens beside it, past 36 h too.
// ════════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn with_the_limits_lifted_a_session_past_36h_still_issues_receipts_and_is_still_counted() {
    let (app, wp) = boot_opened_shift(BOTH_TOGGLES_OFF, CLOCK_FRESH).await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    // BEGIN, sale, Z, and the three the next shift's open is held to (its own, its Z, a BEGIN).
    seed_codes(app.db(), 6).await;
    // 36 h 01 s before the clock (12:30) — the shift itself is 30 min old.
    set_session_opened_at(app.db(), "2026-07-06T00:29:59Z").await;

    let outcome = drive(&*wp, app.db(), sell("idem-er-36-1"))
        .await
        .expect("a receipt past 36 h is issued when the limit is lifted");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);

    // Tracking is always on: the session reads past 36 h and keeps growing with the clock.
    let at = FixedClock::from_rfc3339(CLOCK_FRESH);
    let now = time_budget::compute_budgets_for_fn(app.db(), &at, FN)
        .await
        .unwrap();
    let later = time_budget::compute_budgets_for_fn(app.db(), &at.advance(H), FN)
        .await
        .unwrap();
    assert_eq!(now.session_seconds, Some(36 * H + 1));
    assert_eq!(later.session_seconds, Some(37 * H + 1));

    // Edge: the offline Z (what the unconditional auto-Z issues at 24 h) closes the shift
    // locally; the next shift opens beside it — the regime lifts the 36 h for the open too.
    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", r#"{}"#, "idem-er-36-Z", None),
    )
    .await
    .expect("the offline Z");
    assert_eq!(z.document_state, DocState::OfflineLocalAck);
    let next = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-er-36-OPEN2", None),
    )
    .await
    .expect("the next shift opens beside the closing one");
    assert_eq!(next.document_state, DocState::OfflineLocalAck);
}

// ════════════════════════════════════════════════════════════════════════════
// 168 h lifted: a register past 168 h this month still issues receipts offline and may still
// enter offline by the operator's command; the month keeps growing past the limit.
// ════════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn with_the_limits_lifted_a_register_past_168h_still_issues_and_the_month_keeps_growing() {
    let clock = "2026-07-08T00:30:00Z";
    let (app, _wp0) = boot_opened_shift(BOTH_TOGGLES_OFF, clock).await;
    // 167.5 h earlier this month, ending where the live session begins.
    seed_closed_session(app.db(), "2026-07-01T00:00:00Z", "2026-07-07T23:30:00Z").await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("the operator's go-offline past 168 h");
    seed_codes(app.db(), 5).await;
    set_session_opened_at(app.db(), "2026-07-07T23:30:00Z").await;
    set_shift_open_business_ts(app.db(), "2026-07-07T23:00:00Z").await;
    let wp = rebind(&app, clock).await;

    let outcome = drive(&*wp, app.db(), sell("idem-er-168-1"))
        .await
        .expect("a receipt past 168 h is issued when the limit is lifted");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);

    // The counters the status route serves (`register_health::counters`, the same function
    // `build_status` calls) keep growing past the limit.
    let at = FixedClock::from_rfc3339(clock);
    let used = prro::services::register_health::counters(app.db(), &at, FN)
        .await
        .unwrap()
        .offline_month_seconds_used;
    let used_later = prro::services::register_health::counters(app.db(), &at.advance(H), FN)
        .await
        .unwrap()
        .offline_month_seconds_used;
    assert_eq!(used, 168 * H + H / 2, "168.5 h");
    assert_eq!(used_later, used + H, "an hour later: one more hour");
    assert!(used > time_budget::OFFLINE_MONTH_MAX_SECONDS);
}

// ════════════════════════════════════════════════════════════════════════════
// 168 h lifted: the AUTOMATIC entry still moves a register past 168 h offline.
// ════════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn with_the_limits_lifted_an_outage_past_168h_still_moves_the_register_offline() {
    let clock = "2026-07-20T12:30:00Z";
    let (app, wp) = outage_rig(BOTH_TOGGLES_OFF, clock).await;
    set_shift_open_business_ts(app.db(), "2026-07-20T12:00:00Z").await;
    seed_closed_session(app.db(), "2026-07-01T00:00:00Z", "2026-07-08T00:00:00Z").await;
    seed_codes(app.db(), 5).await;
    let at = FixedClock::from_rfc3339(clock);
    let month = time_budget::compute_budgets_for_fn(app.db(), &at, FN)
        .await
        .unwrap()
        .month_seconds
        .unwrap();
    assert!(
        month >= time_budget::OFFLINE_MONTH_MAX_SECONDS,
        "premise: past 168 h ({month})"
    );

    let outcome = drive(&*wp, app.db(), sell("idem-er-auto-1"))
        .await
        .expect("the outage moves the register offline; the sale is issued offline");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(mode(app.db()).await, "OFFLINE");
    assert_eq!(audit(app.db(), "AUTO_GO_OFFLINE").await.len(), 1);
    assert!(audit(app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED")
        .await
        .is_empty());
}

// ════════════════════════════════════════════════════════════════════════════
// The regime never removes the numbers requirement: with the limits lifted and past them,
// a receipt that would take the code the shift's Z needs is refused; the Z still closes.
// ════════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn with_the_limits_lifted_a_receipt_without_a_spare_offline_code_is_refused() {
    let (app, wp) = boot_opened_shift(BOTH_TOGGLES_OFF, CLOCK_FRESH).await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    seed_codes(app.db(), 4).await;
    set_session_opened_at(app.db(), "2026-07-06T00:00:00Z").await; // 36.5 h — past the limit

    // The BEGIN and the first receipt take two codes; two are left — the close's.
    let first = drive(&*wp, app.db(), sell("idem-er-codes-1"))
        .await
        .expect("the first receipt");
    assert_eq!(first.document_state, DocState::OfflineLocalAck);
    assert_eq!(free_codes(app.db()).await, 2);

    let docs_before = docs(app.db()).await;
    let code = refused(drive(&*wp, app.db(), sell("idem-er-codes-2")).await);
    assert_eq!(
        code, "OFFLINE_CODE_RESERVE_HELD",
        "no spare offline code: refused, whatever the time limits"
    );
    assert_eq!(docs(app.db()).await, docs_before, "nothing minted");
    assert_eq!(free_codes(app.db()).await, 2, "no code taken");

    // The close path still has its code.
    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", r#"{}"#, "idem-er-codes-Z", None),
    )
    .await
    .expect("the offline Z");
    assert_eq!(z.document_state, DocState::OfflineLocalAck);
    assert_eq!(free_codes(app.db()).await, 1);
}

/// An empty pool before the session's first document: the first receipt is refused and nothing
/// is minted. Its code today is `OFFLINE_SESSION_BEGIN_PENDING` (the pre-mint refusal of the
/// session BEGIN, `inline::ensure_offline_session_begin`) — it does not say that the offline
/// numbers ran out (reported; the answer is not redesigned here).
#[tokio::test]
async fn with_the_limits_lifted_an_empty_pool_refuses_the_first_offline_receipt() {
    let (app, wp) = boot_opened_shift(BOTH_TOGGLES_OFF, CLOCK_FRESH).await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("the library go-offline does not ask for codes");
    set_session_opened_at(app.db(), "2026-07-06T00:00:00Z").await;
    let docs_before = docs(app.db()).await;

    let code = refused(drive(&*wp, app.db(), sell("idem-er-empty-1")).await);
    assert_eq!(code, "OFFLINE_SESSION_BEGIN_PENDING");
    assert_eq!(docs(app.db()).await, docs_before, "nothing minted");
}

// ════════════════════════════════════════════════════════════════════════════
// The regime never removes the numbers requirement: an outage with no offline code does not
// move the register offline, even with the limits lifted.
// ════════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn with_the_limits_lifted_an_outage_without_offline_codes_does_not_enter_offline() {
    let clock = "2026-07-20T12:30:00Z";
    let (app, wp) = outage_rig(BOTH_TOGGLES_OFF, clock).await;
    set_shift_open_business_ts(app.db(), "2026-07-20T12:00:00Z").await;
    seed_closed_session(app.db(), "2026-07-01T00:00:00Z", "2026-07-08T00:00:00Z").await;
    let docs_before = docs(app.db()).await;

    let code = refused(drive(&*wp, app.db(), sell("idem-er-nocodes-1")).await);

    assert_eq!(code, "DPS_UNREACHABLE");
    assert_eq!(mode(app.db()).await, "ONLINE", "not moved offline");
    assert_eq!(docs(app.db()).await, docs_before, "nothing minted");
    let noted = audit(app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(noted[0].1["why"], "NO_OFFLINE_CODES", "{noted:?}");
}

// ════════════════════════════════════════════════════════════════════════════
// The audit: one row per crossing of a lifted limit, derived from the audit log.
// ════════════════════════════════════════════════════════════════════════════

/// A register past 36 h in its session AND past 168 h in its month: 132 h closed earlier this
/// month, then a live session of 36.5 h (no gap between them); the shift is 30 min old.
async fn past_both_limits(extra: &str) -> (App, Arc<dyn WritePathEntry>) {
    let clock = "2026-07-08T00:30:00Z";
    let (app, _wp0) = boot_opened_shift(extra, clock).await;
    seed_closed_session(app.db(), "2026-07-01T00:00:00Z", "2026-07-06T12:00:00Z").await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    seed_codes(app.db(), 10).await;
    set_session_opened_at(app.db(), "2026-07-06T12:00:00Z").await;
    set_shift_open_business_ts(app.db(), "2026-07-08T00:00:00Z").await;
    let wp = rebind(&app, clock).await;
    (app, wp)
}

#[tokio::test]
async fn a_lifted_limit_passed_is_recorded_once_per_crossing() {
    let (app, wp) = past_both_limits(REGIME).await;

    for idem in ["idem-er-aud-1", "idem-er-aud-2"] {
        let outcome = drive(&*wp, app.db(), sell(idem)).await.expect(idem);
        assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    }
    // A binding rebuilt from the database alone (what a restart rebuilds), an hour later.
    let wp_later = rebind(&app, "2026-07-08T01:30:00Z").await;
    let outcome = drive(&*wp_later, app.db(), sell("idem-er-aud-3"))
        .await
        .expect("third");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);

    let session = audit(app.db(), offline_regime::EVENT_SESSION_36H_PASSED).await;
    assert_eq!(session.len(), 1, "one row for the session: {session:?}");
    let (severity, p) = &session[0];
    assert_eq!(severity, "WARNING");
    assert_eq!(p["fiscal_number"], FN);
    assert_eq!(p["limit"], "36h");
    assert_eq!(p["limit_hours"], 36);
    assert_eq!(p["used_seconds"], 36 * H + H / 2);
    assert_eq!(p["used_hours"], 36.5);
    assert_eq!(p["lifted_by"], "offline.emergency_regime");
    assert!(
        p["offline_session_id"]
            .as_str()
            .is_some_and(|s| s.len() == 32),
        "{p}"
    );

    let month = audit(app.db(), offline_regime::EVENT_MONTH_168H_PASSED).await;
    assert_eq!(
        month.len(),
        1,
        "one row for the register's month: {month:?}"
    );
    let (severity, p) = &month[0];
    assert_eq!(severity, "WARNING");
    assert_eq!(p["fiscal_number"], FN);
    assert_eq!(p["limit"], "168h");
    assert_eq!(p["month"], "2026-07");
    assert_eq!(p["limit_hours"], 168);
    assert_eq!(p["used_seconds"], 168 * H + H / 2);
    assert_eq!(p["used_hours"], 168.5);
    assert_eq!(p["lifted_by"], "offline.emergency_regime");

    // Called again directly — the same crossings, nothing new; a gate with no policy (nothing
    // lifted, `time_budget::system_gate`) writes nothing either.
    let at = FixedClock::from_rfc3339("2026-07-08T02:30:00Z");
    let budgets = time_budget::compute_budgets_for_fn(app.db(), &at, FN)
        .await
        .unwrap();
    let lifted = LiftedLimits {
        session_36h: Some(offline_regime::REGIME_KEY),
        month_168h: Some(offline_regime::REGIME_KEY),
    };
    offline_regime::record_crossings(app.db(), at.now_utc(), FN, lifted, &budgets)
        .await
        .unwrap();
    offline_regime::record_crossings(
        app.db(),
        at.now_utc(),
        FN,
        LiftedLimits::default(),
        &budgets,
    )
    .await
    .unwrap();
    let session_rows = audit(app.db(), offline_regime::EVENT_SESSION_36H_PASSED).await;
    assert_eq!(session_rows.len(), 1, "{session_rows:?}");
    let month_rows = audit(app.db(), offline_regime::EVENT_MONTH_168H_PASSED).await;
    assert_eq!(month_rows.len(), 1, "{month_rows:?}");

    // Another month is another crossing (the month key differs).
    let august = FixedClock::from_rfc3339("2026-08-31T00:00:00Z");
    let budgets = time_budget::compute_budgets_for_fn(app.db(), &august, FN)
        .await
        .unwrap();
    assert!(budgets.month_seconds.unwrap() >= time_budget::OFFLINE_MONTH_MAX_SECONDS);
    offline_regime::record_crossings(app.db(), august.now_utc(), FN, lifted, &budgets)
        .await
        .unwrap();
    let month = audit(app.db(), offline_regime::EVENT_MONTH_168H_PASSED).await;
    assert_eq!(month.len(), 2, "{month:?}");
    assert_eq!(month[1].1["month"], "2026-08");
    assert_eq!(
        audit(app.db(), offline_regime::EVENT_SESSION_36H_PASSED)
            .await
            .len(),
        1,
        "the same session is still the same crossing"
    );
}

#[tokio::test]
async fn with_the_limits_enforced_the_refusal_stands_and_no_regime_row_is_written() {
    let (app, wp) = past_both_limits("").await;

    let code = refused(drive(&*wp, app.db(), sell("idem-er-enf-1")).await);

    assert_eq!(code, "OFFLINE_SESSION_LIMIT_EXCEEDED");
    // A gate with no policy (nothing lifted — `time_budget::system_gate`, the fuzzer's) records
    // nothing either, past both limits.
    let at = FixedClock::from_rfc3339("2026-07-08T00:30:00Z");
    let budgets = time_budget::compute_budgets_for_fn(app.db(), &at, FN)
        .await
        .unwrap();
    assert!(budgets.session_seconds.unwrap() >= time_budget::OFFLINE_SESSION_MAX_SECONDS);
    assert!(budgets.month_seconds.unwrap() >= time_budget::OFFLINE_MONTH_MAX_SECONDS);
    offline_regime::record_crossings(
        app.db(),
        at.now_utc(),
        FN,
        LiftedLimits::default(),
        &budgets,
    )
    .await
    .unwrap();
    assert!(audit(app.db(), offline_regime::EVENT_SESSION_36H_PASSED)
        .await
        .is_empty());
    assert!(audit(app.db(), offline_regime::EVENT_MONTH_168H_PASSED)
        .await
        .is_empty());
}

/// ONE limit passed, the other not — the common case under the regime (the first 36 h of an
/// outage early in the month; many short outages adding up past 168 h): the crossing passed is
/// recorded on its own, the limit not passed gets no row.
#[tokio::test]
async fn a_lifted_36h_passed_with_the_month_under_168h_writes_only_the_session_row() {
    let (app, wp) = boot_opened_shift(REGIME, CLOCK_FRESH).await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    seed_codes(app.db(), 5).await;
    // 36.5 h before the clock (12:30); nothing else offline this month.
    set_session_opened_at(app.db(), "2026-07-06T00:00:00Z").await;
    let at = FixedClock::from_rfc3339(CLOCK_FRESH);
    let budgets = time_budget::compute_budgets_for_fn(app.db(), &at, FN)
        .await
        .unwrap();
    assert_eq!(budgets.session_seconds, Some(36 * H + H / 2), "premise");
    assert_eq!(budgets.month_seconds, Some(36 * H + H / 2), "premise");

    let outcome = drive(&*wp, app.db(), sell("idem-er-36-only-1"))
        .await
        .expect("a receipt past 36 h is issued when the limit is lifted");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);

    let session = audit(app.db(), offline_regime::EVENT_SESSION_36H_PASSED).await;
    assert_eq!(session.len(), 1, "one row for the session: {session:?}");
    let p = &session[0].1;
    assert_eq!(p["limit"], "36h");
    assert_eq!(p["used_seconds"], 36 * H + H / 2);
    assert_eq!(p["lifted_by"], "offline.emergency_regime");
    let month = audit(app.db(), offline_regime::EVENT_MONTH_168H_PASSED).await;
    assert!(month.is_empty(), "the month is under 168 h: {month:?}");
}

#[tokio::test]
async fn a_lifted_168h_passed_with_the_session_under_36h_writes_only_the_month_row() {
    let clock = "2026-07-08T00:30:00Z";
    let (app, _wp0) = boot_opened_shift(REGIME, clock).await;
    // 167.5 h earlier this month, ending where the live session begins (1 h before the clock).
    seed_closed_session(app.db(), "2026-07-01T00:00:00Z", "2026-07-07T23:30:00Z").await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    seed_codes(app.db(), 5).await;
    set_session_opened_at(app.db(), "2026-07-07T23:30:00Z").await;
    set_shift_open_business_ts(app.db(), "2026-07-07T23:00:00Z").await;
    let wp = rebind(&app, clock).await;
    let at = FixedClock::from_rfc3339(clock);
    let budgets = time_budget::compute_budgets_for_fn(app.db(), &at, FN)
        .await
        .unwrap();
    assert_eq!(budgets.session_seconds, Some(H), "premise");
    assert_eq!(budgets.month_seconds, Some(168 * H + H / 2), "premise");

    let outcome = drive(&*wp, app.db(), sell("idem-er-168-only-1"))
        .await
        .expect("a receipt past 168 h is issued when the limit is lifted");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);

    let month = audit(app.db(), offline_regime::EVENT_MONTH_168H_PASSED).await;
    assert_eq!(
        month.len(),
        1,
        "one row for the register's month: {month:?}"
    );
    let p = &month[0].1;
    assert_eq!(p["limit"], "168h");
    assert_eq!(p["month"], "2026-07");
    assert_eq!(p["used_seconds"], 168 * H + H / 2);
    assert_eq!(p["lifted_by"], "offline.emergency_regime");
    let session = audit(app.db(), offline_regime::EVENT_SESSION_36H_PASSED).await;
    assert!(session.is_empty(), "the session is under 36 h: {session:?}");
}

// ════════════════════════════════════════════════════════════════════════════
// The limits are on OFFLINE work: an ONLINE register sells online whatever the month says;
// entering offline past an enforced 168 h is refused — automatically and by the operator alike.
// ════════════════════════════════════════════════════════════════════════════

/// The document state of an issued document, or the refusal's code.
fn answer(result: Result<FiscalOutcome, FiscalError>) -> String {
    match result {
        Ok(o) => format!("{:?}", o.document_state),
        Err(FiscalError::OfflineRefused { code, .. }) => code.to_string(),
        Err(other) => format!("{other:?}"),
    }
}

/// A binding whose tax service acknowledges `acks` documents, in order.
async fn rebind_acking(app: &App, clock_ts: &str, acks: &[&str]) -> Arc<dyn WritePathEntry> {
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(acks.iter().map(|s| Ok(ack(s))).collect())
            .with_last_chk_queue(acks.iter().map(|s| Ok(kvt1(s))).collect()),
    );
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("registry");
    production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(clock_ts)),
    )
}

/// The register ONLINE, its shift opened online 30 minutes before the clock, and 168 h of
/// offline work behind it this month (one closed session, 1–8 July).
const CLOCK_PAST_MONTH: &str = "2026-07-20T12:30:00Z";
async fn online_past_168h(extra: &str) -> App {
    let (app, _wp0) = boot_opened_shift(extra, CLOCK_PAST_MONTH).await;
    set_shift_open_business_ts(app.db(), "2026-07-20T12:00:00Z").await;
    seed_closed_session(app.db(), "2026-07-01T00:00:00Z", "2026-07-08T00:00:00Z").await;
    assert_eq!(mode(app.db()).await, "ONLINE");
    app
}

async fn open_sessions(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn with_the_limits_enforced_an_online_register_past_168h_still_sells_online() {
    let app = online_past_168h("").await;
    assert!(
        time_budget::offline_month_used_up(
            app.db(),
            &FixedClock::from_rfc3339(CLOCK_PAST_MONTH),
            time_budget::EnforcementToggles::default(),
            FN,
        )
        .await
        .unwrap(),
        "premise: the month is used up and the limit enforced"
    );

    let wp = rebind_acking(&app, CLOCK_PAST_MONTH, &["DPS-SFN-SELL"]).await;
    assert_eq!(
        answer(drive(&*wp, app.db(), sell("idem-er-online-1")).await),
        "Ack",
        "an online sale of an ONLINE register is not refused for the month"
    );

    // Offline it is refused: the same register taken offline (the library door asks nothing).
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    seed_codes(app.db(), 5).await;
    let code = refused(drive(&*wp, app.db(), sell("idem-er-online-2")).await);
    assert_eq!(code, "OFFLINE_MONTH_LIMIT_EXCEEDED");
}

/// The 36 h check reads the register's OPEN session; whatever such a row says while the register
/// is ONLINE, an online sale is not judged by it.
#[tokio::test]
async fn with_the_limits_enforced_an_online_register_is_not_judged_by_an_open_session_row() {
    let (app, _wp0) = boot_opened_shift("", CLOCK_FRESH).await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (randomblob(16), ?, 'OPEN', '2026-07-05T23:30:00Z')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let budgets =
        time_budget::compute_budgets_for_fn(app.db(), &FixedClock::from_rfc3339(CLOCK_FRESH), FN)
            .await
            .unwrap();
    assert!(budgets.session_seconds.unwrap() >= time_budget::OFFLINE_SESSION_MAX_SECONDS);
    assert_eq!(mode(app.db()).await, "ONLINE");

    let wp = rebind_acking(&app, CLOCK_FRESH, &["DPS-SFN-SELL"]).await;
    assert_eq!(
        answer(drive(&*wp, app.db(), sell("idem-er-online-36")).await),
        "Ack",
        "an online sale of an ONLINE register is not refused for an offline session"
    );
}

#[tokio::test]
async fn the_operators_go_offline_past_an_enforced_168h_is_refused_like_the_automatic_entry() {
    use prro::admin::AdminError;
    use prro::operator_actions::{ActionRunner, OperatorAction};
    let app = online_past_168h("").await;
    seed_codes(app.db(), 5).await;
    let runner = ActionRunner::command_line(app.clone())
        .with_clock(Arc::new(FixedClock::from_rfc3339(CLOCK_PAST_MONTH)));
    let action = OperatorAction::GoOffline {
        fiscal_number: FN.into(),
        reason: "net drop".into(),
        for_s: 0,
    };

    match runner.execute(&action, None).await {
        Err(e @ AdminError::MonthLimitReached { .. }) => {
            assert!(e.to_string().contains("MONTH_LIMIT_REACHED"), "{e}")
        }
        other => panic!("expected the month refusal, got {other:?}"),
    }
    assert_eq!(mode(app.db()).await, "ONLINE", "nothing changed");
    assert_eq!(open_sessions(app.db()).await, 0, "no session opened");
}

#[tokio::test]
async fn with_the_limits_lifted_the_operators_go_offline_past_168h_is_allowed() {
    use prro::operator_actions::{ActionOutcome, ActionRunner, OperatorAction};
    let app = online_past_168h(REGIME).await;
    seed_codes(app.db(), 5).await;
    let runner = ActionRunner::command_line(app.clone())
        .with_clock(Arc::new(FixedClock::from_rfc3339(CLOCK_PAST_MONTH)));
    let action = OperatorAction::GoOffline {
        fiscal_number: FN.into(),
        reason: "net drop".into(),
        for_s: 0,
    };

    match runner.execute(&action, None).await {
        Ok(ActionOutcome::WentOffline(_)) => {}
        other => panic!("expected the register offline, got {other:?}"),
    }
    assert_eq!(mode(app.db()).await, "OFFLINE");
    assert_eq!(open_sessions(app.db()).await, 1);
}
