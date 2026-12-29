//! Automatic entry into OFFLINE when the tax service cannot be reached
//! (`services::offline_sync::auto_entry`, wired at the head of the write path's pre-mint lane).
//!
//! Before a request of a register that is ONLINE is served, a connection to the tax service
//! is tried. If it cannot be opened — every one of the configured attempts — and the register
//! may work offline, it is moved OFFLINE by the operator command's own machinery and the
//! request is served as an offline one; nothing was signed or sent for it, so nothing can be
//! issued twice. If the register may not work offline now, the request is refused before
//! anything is minted and can be retried. Off unless the production binding turns it on.
//!
//! These run the REAL write path (`InlineWritePath`) over a stub tax service and a stub
//! connection probe.

#![allow(dead_code)]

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

async fn doc_count_by_type(pool: &SqlitePool, doc_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn doc_count_by_request_id(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Force the FN's current OPEN offline session `opened_at` to `ts` — the durable
/// anchor for the 36h session budget (go_offline stamps real Utc::now, so tests
/// override it to place the session at a controlled age vs the FixedClock).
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

/// Re-anchor the FN's SHIFT_OPEN doc `business_ts` — the durable anchor for the
/// 24h shift budget. Used to keep the shift budget FRESH while isolating the
/// offline-session / month axes (the shift budget is the widest wedge and is
/// checked first, so a stale shift would mask the axis under test).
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

async fn seed_codes(pool: &SqlitePool, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("AE-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
}

/// Boot → online SHIFT_OPEN (business_ts = OPEN_TS) with the given clock → the
/// wired write path (injected clock). Leaves the node ONLINE; callers GO_OFFLINE
/// + seed as needed.
// ── the stub connection probe ──────────────────────────────────────────────
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Answers from a script; once the script is used up, `then`.
struct Probe {
    script: Mutex<VecDeque<bool>>,
    then: Mutex<bool>,
    calls: AtomicUsize,
}

impl Probe {
    fn always(answer: bool) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(VecDeque::new()),
            then: Mutex::new(answer),
            calls: AtomicUsize::new(0),
        })
    }
    fn set(&self, answer: bool) {
        *self.then.lock().unwrap() = answer;
    }
    fn script(&self, answers: &[bool]) {
        *self.script.lock().unwrap() = answers.iter().copied().collect();
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsReachability for Probe {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.script.lock().unwrap().pop_front() {
            Some(answer) => answer,
            None => *self.then.lock().unwrap(),
        }
    }
}

/// Three attempts make an outage in these tests (the config default).
const ATTEMPTS: usize = 3;

/// A stub tax service that acknowledges `acks` documents (the SHIFT_OPEN first).
fn dps(acks: &[&str]) -> Arc<StubDpsChannel> {
    Arc::new(
        StubDpsChannel::with_queue(acks.iter().map(|sfn| Ok(ack(sfn))).collect())
            .with_last_chk_queue(acks.iter().map(|sfn| Ok(kvt1(sfn))).collect()),
    )
}

struct Rig {
    app: App,
    wp: Arc<dyn WritePathEntry>,
    probe: Arc<Probe>,
    dps: Arc<StubDpsChannel>,
}

/// Boot a register with the automatic entry on (the stub probe answers "reachable").
async fn rig(acks: &[&str]) -> Rig {
    let app = boot_app().await;
    let dps = dps(acks);
    let registry = build_registry(&app, dps.clone()).await;
    seed_boot_baseline(app.db()).await;
    let probe = Probe::always(true);
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(
            app.clone(),
            Arc::new(registry),
            Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
        )
        .with_reachability(probe.clone()),
    );
    Rig {
        app,
        wp,
        probe,
        dps,
    }
}

/// The same with the shift opened online.
async fn rig_with_open_shift(acks_after_open: &[&str]) -> Rig {
    let mut acks = vec!["DPS-SFN-OPEN"];
    acks.extend_from_slice(acks_after_open);
    let rig = rig(&acks).await;
    let open = drive(
        &*rig.wp,
        rig.app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN must ACK");
    assert_eq!(open.document_state, DocState::Ack);
    rig
}

fn sell(idem: &str) -> NewInboxEntry {
    entry("SELL", SELL_PAYLOAD, idem, Some(TOTAL_KOP))
}

async fn mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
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

async fn audit(pool: &SqlitePool, event_type: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT severity, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY rowid",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn inbox_state(pool: &SqlitePool, request_id: &[u8; 16]) -> String {
    sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

/// How many inbox rows `request_id` has (0 once a refusal released it).
async fn inbox_rows(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Insert the inbox row and return it, so a test can drive the SAME request twice.
async fn inbox_row(pool: &SqlitePool, e: NewInboxEntry) -> InboxRow {
    match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    }
}

fn refused_code(result: Result<FiscalOutcome, FiscalError>) -> &'static str {
    match result {
        Err(FiscalError::OfflineRefused { code, .. }) => code,
        other => panic!("expected a retryable refusal, got {other:?}"),
    }
}

// ── an outage ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_outage_moves_the_register_offline_and_the_sale_is_issued_offline() {
    let rig = rig_with_open_shift(&[]).await;
    seed_codes(rig.app.db(), 5).await;
    let sent_before = rig.dps.call_count();
    let probes_before = rig.probe.calls();
    rig.probe.set(false);

    let outcome = drive(&*rig.wp, rig.app.db(), sell("idem-ae-1"))
        .await
        .expect("the sale is served offline");

    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(mode(rig.app.db()).await, "OFFLINE");
    assert_eq!(open_sessions(rig.app.db()).await, 1);
    // Every attempt was made before the outage was believed …
    assert_eq!(rig.probe.calls() - probes_before, ATTEMPTS);
    // … and nothing went to the tax service for this sale.
    assert_eq!(rig.dps.call_count(), sent_before);
    // Recorded as automatic — not as the operator's command.
    let entered = audit(rig.app.db(), "AUTO_GO_OFFLINE").await;
    assert_eq!(entered.len(), 1, "{entered:?}");
    // Routine recovery: nobody has to act.
    assert_eq!(entered[0].0, "WARNING");
    assert!(
        entered[0].1.contains("could not be reached"),
        "{}",
        entered[0].1
    );
    assert!(audit(rig.app.db(), "ADMIN_GO_OFFLINE").await.is_empty());
    // The session's opening document and the sale, both issued offline.
    assert_eq!(
        doc_count_by_type(rig.app.db(), "OFFLINE_SESSION_BEGIN").await,
        1
    );
    assert_eq!(doc_count_by_type(rig.app.db(), "SELL").await, 1);
}

#[tokio::test]
async fn once_offline_the_next_sale_is_not_probed() {
    let rig = rig_with_open_shift(&[]).await;
    seed_codes(rig.app.db(), 5).await;
    rig.probe.set(false);
    drive(&*rig.wp, rig.app.db(), sell("idem-ae-2a"))
        .await
        .expect("first");
    let probes = rig.probe.calls();

    let second = drive(&*rig.wp, rig.app.db(), sell("idem-ae-2b"))
        .await
        .expect("second");

    assert_eq!(second.document_state, DocState::OfflineLocalAck);
    assert_eq!(
        rig.probe.calls(),
        probes,
        "an OFFLINE register is not probed"
    );
    assert_eq!(audit(rig.app.db(), "AUTO_GO_OFFLINE").await.len(), 1);
    assert_eq!(open_sessions(rig.app.db()).await, 1);
}

#[tokio::test]
async fn a_register_the_operator_took_offline_is_not_probed_either() {
    let rig = rig_with_open_shift(&[]).await;
    seed_codes(rig.app.db(), 5).await;
    prro::admin::go_offline(rig.app.db(), FN, "net drop")
        .await
        .expect("the operator's command");
    let probes = rig.probe.calls();
    rig.probe.set(false);

    let outcome = drive(&*rig.wp, rig.app.db(), sell("idem-ae-3"))
        .await
        .expect("sale");

    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(rig.probe.calls(), probes);
    assert!(audit(rig.app.db(), "AUTO_GO_OFFLINE").await.is_empty());
    // A person's command keeps its severity.
    let commanded = audit(rig.app.db(), "ADMIN_GO_OFFLINE").await;
    assert_eq!(commanded.len(), 1, "{commanded:?}");
    assert_eq!(commanded[0].0, "CRITICAL");
}

// ── not an outage ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_reachable_service_costs_one_probe_and_the_sale_goes_online() {
    let rig = rig_with_open_shift(&["DPS-SFN-SELL"]).await;
    seed_codes(rig.app.db(), 5).await;
    let probes = rig.probe.calls();

    let outcome = drive(&*rig.wp, rig.app.db(), sell("idem-ae-4"))
        .await
        .expect("sale");

    assert_eq!(outcome.document_state, DocState::Ack);
    assert_eq!(rig.probe.calls() - probes, 1);
    assert_eq!(mode(rig.app.db()).await, "ONLINE");
    assert_eq!(open_sessions(rig.app.db()).await, 0);
    assert_eq!(
        free_codes(rig.app.db()).await,
        5,
        "no offline code was spent"
    );
}

#[tokio::test]
async fn a_blip_is_not_an_outage() {
    // The connection fails, then fails again, then opens: the last attempt decides.
    let rig = rig_with_open_shift(&["DPS-SFN-SELL"]).await;
    seed_codes(rig.app.db(), 5).await;
    let probes = rig.probe.calls();
    rig.probe.script(&[false, false, true]);

    let outcome = drive(&*rig.wp, rig.app.db(), sell("idem-ae-5"))
        .await
        .expect("sale");

    assert_eq!(outcome.document_state, DocState::Ack);
    assert_eq!(rig.probe.calls() - probes, 3);
    assert_eq!(mode(rig.app.db()).await, "ONLINE");
    assert!(audit(rig.app.db(), "AUTO_GO_OFFLINE").await.is_empty());
}

#[tokio::test]
async fn the_first_successful_attempt_ends_the_probing() {
    let rig = rig_with_open_shift(&["DPS-SFN-SELL"]).await;
    seed_codes(rig.app.db(), 5).await;
    let probes = rig.probe.calls();
    rig.probe.script(&[false, true]);

    drive(&*rig.wp, rig.app.db(), sell("idem-ae-6"))
        .await
        .expect("sale");

    assert_eq!(rig.probe.calls() - probes, 2);
    assert_eq!(mode(rig.app.db()).await, "ONLINE");
}

// ── an outage the register may not go offline into ─────────────────────────

/// Drive a sale into an outage and expect the retryable refusal that mints nothing.
async fn refused_sale(rig: &Rig, idem: &str, why: &str) {
    let docs_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents")
        .fetch_one(rig.app.db())
        .await
        .unwrap();
    let codes_before = free_codes(rig.app.db()).await;
    rig.probe.set(false);
    let row = inbox_row(rig.app.db(), sell(idem)).await;

    assert_eq!(
        refused_code(rig.wp.fiscalize(&row).await),
        "DPS_UNREACHABLE"
    );

    assert_eq!(
        mode(rig.app.db()).await,
        "ONLINE",
        "the register stays ONLINE"
    );
    assert_eq!(open_sessions(rig.app.db()).await, 0);
    let docs_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents")
        .fetch_one(rig.app.db())
        .await
        .unwrap();
    assert_eq!(docs_after, docs_before, "nothing is minted");
    assert_eq!(free_codes(rig.app.db()).await, codes_before);
    // The request is not burnt: the refusal created nothing, so its key is free again — the
    // inbox row released, once, with an Info row naming the refusal (PRRO_GATE-91d).
    assert_eq!(
        inbox_rows(rig.app.db(), &row.request_id).await,
        0,
        "the refused request's inbox row is released"
    );
    let released = audit(rig.app.db(), "INGRESS_NEW_ROW_RELEASED").await;
    assert_eq!(released.len(), 1, "{released:?}");
    assert_eq!(released[0].0, "INFO");
    assert!(
        released[0].1.contains("DPS_UNREACHABLE"),
        "{}",
        released[0].1
    );
    let noted = audit(rig.app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(noted[0].0, "WARNING");
    assert!(noted[0].1.contains(why), "{}", noted[0].1);
    assert!(audit(rig.app.db(), "AUTO_GO_OFFLINE").await.is_empty());
}

#[tokio::test]
async fn without_an_offline_code_the_sale_is_refused_and_nothing_is_minted() {
    let rig = rig_with_open_shift(&[]).await;
    refused_sale(&rig, "idem-ae-7", "NO_OFFLINE_CODES").await;
}

/// Codes the tax service never issued — `prro admin seed-codes` writes them ordinal only, with
/// no `dps_code` — are codes the session's BEGIN cannot take (`acquire_code_tx` skips them).
/// With only those the register was moved OFFLINE anyway and the sale refused there
/// (`OFFLINE_SESSION_BEGIN_PENDING`), the register left OFFLINE in an OPEN session. Now the
/// automatic entry counts what the BEGIN can take: the register stays ONLINE, the sale is
/// refused `DPS_UNREACHABLE`, `why=NO_OFFLINE_CODES`.
#[tokio::test]
async fn ordinal_only_codes_do_not_move_the_register_offline() {
    let rig = rig_with_open_shift(&[]).await;
    prro::admin::seed_offline_codes(rig.app.db(), FN, 1, 5, "drill")
        .await
        .expect("seed-codes");
    rig.probe.set(false);
    let row = inbox_row(rig.app.db(), sell("idem-ae-ordinal")).await;

    let answer = match rig.wp.fiscalize(&row).await {
        Err(FiscalError::OfflineRefused { code, .. }) => code.to_string(),
        other => format!("{other:?}"),
    };
    let mode_now = mode(rig.app.db()).await;
    let sessions = open_sessions(rig.app.db()).await;
    assert_eq!(
        (answer.as_str(), mode_now.as_str(), sessions),
        ("DPS_UNREACHABLE", "ONLINE", 0),
        "(the caller's answer, the register's mode, its OPEN offline sessions)"
    );
    let noted = audit(rig.app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert!(noted[0].1.contains("NO_OFFLINE_CODES"), "{}", noted[0].1);
    assert!(audit(rig.app.db(), "AUTO_GO_OFFLINE").await.is_empty());
    assert_eq!(
        doc_count_by_type(rig.app.db(), "OFFLINE_SESSION_BEGIN").await,
        0
    );
}

#[tokio::test]
async fn a_register_not_enabled_for_offline_work_is_not_moved_offline() {
    let rig = rig_with_open_shift(&[]).await;
    seed_codes(rig.app.db(), 5).await;
    sqlx::query("UPDATE fiscal_number_config SET offline_enabled = 0 WHERE fiscal_number = ?")
        .bind(FN)
        .execute(rig.app.db())
        .await
        .unwrap();
    refused_sale(&rig, "idem-ae-8", "OFFLINE_NOT_ENABLED").await;
}

#[tokio::test]
async fn a_used_up_monthly_limit_keeps_the_register_online() {
    let rig = rig_with_open_shift(&[]).await;
    seed_codes(rig.app.db(), 5).await;
    // 168 hours of offline work earlier this month (the clock is 2026-07-07T12:30Z).
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', '2026-07-01T00:00:00Z', '2026-07-08T00:00:00Z')",
    )
    .bind(FN)
    .execute(rig.app.db())
    .await
    .unwrap();
    refused_sale(&rig, "idem-ae-9", "MONTH_LIMIT_REACHED").await;
}

#[tokio::test]
async fn a_shift_is_not_opened_into_an_outage() {
    let rig = rig(&[]).await;
    seed_codes(rig.app.db(), 5).await;
    rig.probe.set(false);
    let row = inbox_row(
        rig.app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-10", None),
    )
    .await;

    assert_eq!(
        refused_code(rig.wp.fiscalize(&row).await),
        "DPS_UNREACHABLE"
    );

    assert_eq!(mode(rig.app.db()).await, "ONLINE");
    assert_eq!(doc_count_by_type(rig.app.db(), "SHIFT_OPEN").await, 0);
    let noted = audit(rig.app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert!(noted[0].1.contains("SHIFT_NOT_OPENED"), "{}", noted[0].1);
}

#[tokio::test]
async fn a_refused_request_is_served_when_the_service_answers_again() {
    let rig = rig_with_open_shift(&["DPS-SFN-SELL"]).await;
    // No offline code: the outage cannot be answered by going offline.
    rig.probe.set(false);
    let row = inbox_row(rig.app.db(), sell("idem-ae-11")).await;
    assert_eq!(
        refused_code(rig.wp.fiscalize(&row).await),
        "DPS_UNREACHABLE"
    );
    // The refusal freed the key (PRRO_GATE-91d): the SAME request — the same idempotency key
    // and payload — is recorded afresh, as the ingress records a first request.
    assert_eq!(inbox_rows(rig.app.db(), &row.request_id).await, 0);

    rig.probe.set(true);
    let again = inbox_row(rig.app.db(), sell("idem-ae-11")).await;
    let outcome = rig
        .wp
        .fiscalize(&again)
        .await
        .expect("the SAME request, retried");

    assert_eq!(outcome.document_state, DocState::Ack);
    assert_eq!(
        doc_count_by_request_id(rig.app.db(), &again.request_id).await,
        1
    );
    assert_eq!(doc_count_by_type(rig.app.db(), "SELL").await, 1);
    assert_eq!(mode(rig.app.db()).await, "ONLINE");
}

// ── off unless turned on ───────────────────────────────────────────────────

/// A local port nothing listens on — for the rest of this test process, not only at the moment
/// it is picked.
///
/// Picking a port with a listener and dropping it left the port free: under load another test
/// could take it and listen, so the "unreachable" endpoint answered. The port is now held by a
/// socket bound with `SO_REUSEADDR` and never listening: a connect to it is refused, and the
/// kernel hands it to no other port-0 bind. A test that listens on it itself goes through
/// [`listen_on`].
async fn closed_port() -> std::net::SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    // Held, never listening, until the test process exits.
    std::mem::forget(socket);
    addr
}

/// A listener on a port from [`closed_port`] (`SO_REUSEADDR`, as the reservation needs). Once
/// it is dropped the port is closed again — and still reserved, so nothing else starts
/// listening there.
fn listen_on(addr: std::net::SocketAddr) -> tokio::net::TcpListener {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind(addr).unwrap();
    socket.listen(64).unwrap()
}

/// The binding exactly as production builds it (no injected probe), over a config whose
/// endpoint is unreachable.
async fn production_rig(offline_section: &str, acks: &[&str]) -> (App, Arc<dyn WritePathEntry>) {
    let dead = closed_port().await;
    let app = boot_app_with(&format!(
        "[supervisor]\nenabled = false\n[supervisor.dps]\nendpoint = \"http://{dead}\"\n\n[offline]\n{offline_section}"
    ))
    .await;
    let registry = build_registry(&app, dps(acks)).await;
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
    ));
    (app, wp)
}

// Pins the entry turned OFF by an explicit `false` (off was the default until 2026-12-27).
#[tokio::test]
async fn off_by_default_an_unreachable_endpoint_changes_nothing_before_the_wire() {
    // The config names an endpoint nothing listens on and turns the entry off: no probe, the
    // register stays ONLINE and the documents go to the (stub) wire.
    let (app, wp) = production_rig(
        "auto_enter_on_unreachable = false",
        &["DPS-SFN-OPEN", "DPS-SFN-SELL"],
    )
    .await;
    assert!(!app.config().offline.auto_enter_on_unreachable);
    drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-12o", None),
    )
    .await
    .expect("open");
    seed_codes(app.db(), 5).await;

    let outcome = drive(&*wp, app.db(), sell("idem-ae-12"))
        .await
        .expect("sale");

    assert_eq!(outcome.document_state, DocState::Ack);
    assert_eq!(mode(app.db()).await, "ONLINE");
    assert!(audit(app.db(), "AUTO_GO_OFFLINE").await.is_empty());
}

/// The two automatic settings of `[offline]` are on when the file does not name them — with the
/// section, without it, and in the `Default` a config is built from in code; an explicit `false`
/// stays off, each for itself.
#[test]
fn both_automatic_settings_are_on_when_absent_and_an_explicit_false_stays_off() {
    let parse = |offline: &str| {
        let o = AppConfig::from_toml(&format!("{}\n{offline}\n", cfg_toml("/tmp/x.db")))
            .expect("config")
            .offline;
        assert_eq!(o.auto_replenish().enabled, o.auto_replenish_codes);
        (o.auto_enter_on_unreachable, o.auto_replenish_codes)
    };
    assert_eq!(parse(""), (true, true), "no [offline] at all");
    assert_eq!(parse("[offline]\nemergency_regime = false"), (true, true));
    let in_code = prro::config::OfflineCfg::default();
    assert!(in_code.auto_enter_on_unreachable && in_code.auto_replenish_codes);
    assert_eq!(
        parse("[offline]\nauto_enter_on_unreachable = false"),
        (false, true)
    );
    assert_eq!(
        parse("[offline]\nauto_replenish_codes = false"),
        (true, false)
    );
}

#[tokio::test]
async fn by_default_the_production_binding_probes_the_configured_endpoint() {
    // Nothing of the entry in the config: the real probe finds the outage before the wire.
    let (app, wp) = production_rig("", &[]).await;
    seed_codes(app.db(), 5).await;
    let open = inbox_row(
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-15o", None),
    )
    .await;
    assert_eq!(refused_code(wp.fiscalize(&open).await), "DPS_UNREACHABLE");
    let noted = audit(app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert_eq!(noted.len(), 1);
    assert!(
        noted[0].1.contains("\"probe_attempts\":3"),
        "{}",
        noted[0].1
    );
}

#[tokio::test]
async fn turned_on_in_config_the_production_binding_probes_the_configured_endpoint() {
    // The same unreachable endpoint with the entry turned on: the REAL probe (a TCP
    // connection to the configured endpoint) finds the outage. No shift is open, so the
    // register may not go offline — the refusal and its note are what shows the probe ran.
    let (app, wp) = production_rig(
        "auto_enter_on_unreachable = true\nauto_enter_probe_attempts = 2\nauto_enter_probe_timeout_ms = 500",
        &[],
    )
    .await;
    seed_codes(app.db(), 5).await;
    let open = inbox_row(
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-13o", None),
    )
    .await;
    assert_eq!(refused_code(wp.fiscalize(&open).await), "DPS_UNREACHABLE");
    assert_eq!(mode(app.db()).await, "ONLINE");
    let noted = audit(app.db(), "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert_eq!(noted.len(), 1);
    assert!(noted[0].1.contains("SHIFT_NOT_OPENED"), "{}", noted[0].1);
    assert!(
        noted[0].1.contains("\"probe_attempts\":2"),
        "{}",
        noted[0].1
    );
}

#[tokio::test]
async fn with_the_real_probe_the_register_goes_offline_when_the_endpoint_stops_listening() {
    // The configured endpoint is a local port this test listens on — reachable while the
    // shift is opened, then closed: the production-built probe (TCP to that endpoint) sees
    // the outage and the sale is issued offline. The documents themselves go to the stub.
    let endpoint = closed_port().await;
    let listener = listen_on(endpoint);
    let app = boot_app_with(&format!(
        "[supervisor]\nenabled = false\n[supervisor.dps]\nendpoint = \"http://{endpoint}\"\n\n\
         [offline]\nauto_enter_on_unreachable = true\nauto_enter_probe_attempts = 2\nauto_enter_probe_timeout_ms = 500"
    ))
    .await;
    let registry = build_registry(&app, dps(&["DPS-SFN-OPEN"])).await;
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
    ));
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-14o", None),
    )
    .await
    .expect("the endpoint listens: the shift opens online");
    assert_eq!(open.document_state, DocState::Ack);
    assert_eq!(mode(app.db()).await, "ONLINE");
    seed_codes(app.db(), 5).await;

    drop(listener);
    let outcome = drive(&*wp, app.db(), sell("idem-ae-14"))
        .await
        .expect("served offline");

    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(mode(app.db()).await, "OFFLINE");
    assert_eq!(audit(app.db(), "AUTO_GO_OFFLINE").await.len(), 1);
}

#[test]
fn the_probe_settings_are_kept_within_bounds() {
    let parse = |offline: &str| {
        AppConfig::from_toml(&format!(
            "{}\n[offline]\n{offline}\n",
            cfg_toml("/tmp/x.db")
        ))
        .expect("config")
        .offline
    };
    let defaults = parse("");
    assert!(defaults.auto_enter_on_unreachable, "on by default");
    assert_eq!(
        defaults.auto_enter_probe(),
        (3, Duration::from_millis(1500), Duration::from_millis(300))
    );
    let on = parse("auto_enter_on_unreachable = true\nauto_enter_probe_attempts = 5\nauto_enter_probe_timeout_ms = 800");
    assert!(on.auto_enter_on_unreachable);
    assert_eq!(on.auto_enter_probe().0, 5);
    assert_eq!(on.auto_enter_probe().1, Duration::from_millis(800));
    let low = parse("auto_enter_probe_attempts = 0\nauto_enter_probe_timeout_ms = 1");
    assert_eq!(low.auto_enter_probe().0, 1);
    assert_eq!(low.auto_enter_probe().1, Duration::from_millis(100));
    let high = parse("auto_enter_probe_attempts = 99\nauto_enter_probe_timeout_ms = 999999");
    assert_eq!(high.auto_enter_probe().0, 10);
    assert_eq!(high.auto_enter_probe().1, Duration::from_millis(10_000));
}

// ── the real probe ─────────────────────────────────────────────────────────

#[test]
fn the_probe_address_is_the_endpoints_host_and_port() {
    let at = |endpoint: &str| {
        TcpReachability::for_endpoint(endpoint).map(|p| (p.host().to_string(), p.port()))
    };
    assert_eq!(
        at("https://cabinet.tax.gov.ua:9443"),
        Some(("cabinet.tax.gov.ua".into(), 9443))
    );
    assert_eq!(
        at("  https://dps.example:8609/  "),
        Some(("dps.example".into(), 8609))
    );
    // The scheme's own port when none is written.
    assert_eq!(at("https://dps.example"), Some(("dps.example".into(), 443)));
    assert_eq!(at("http://dps.example"), Some(("dps.example".into(), 80)));
    assert_eq!(at("http://[::1]:50051"), Some(("::1".into(), 50051)));
    assert_eq!(at("not an address"), None);
    assert_eq!(at(""), None);
}

#[tokio::test]
async fn the_real_probe_tells_a_listening_port_from_a_closed_one() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap();
    let closed = closed_port().await;
    let probe = |addr: std::net::SocketAddr| {
        TcpReachability::for_endpoint(&format!("http://{addr}")).expect("address")
    };

    assert!(probe(open).reachable(Duration::from_secs(2)).await);
    assert!(!probe(closed).reachable(Duration::from_secs(2)).await);
    // A name that does not resolve is not reachable either.
    let nowhere = TcpReachability::for_endpoint("https://no-such-host.invalid:9443").unwrap();
    assert!(!nowhere.reachable(Duration::from_secs(2)).await);
}

// ── an address per register ────────────────────────────────────────────────

#[tokio::test]
async fn the_probe_goes_to_the_registers_own_address_not_to_the_gateways_main_one() {
    // The gateway's main address answers (a local port this test listens on); the register
    // is a TEST one routed to another address, where nothing listens. The outage that
    // matters to THIS register is its own address's.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let main = listener.local_addr().unwrap();
    let dead = closed_port().await;
    let app = boot_app_with(&format!(
        "[supervisor]\nenabled = false\n[supervisor.dps]\nendpoint = \"http://{main}\"\n\n\
         [offline]\nauto_enter_on_unreachable = true\nauto_enter_probe_attempts = 2\nauto_enter_probe_timeout_ms = 500"
    ))
    .await;
    let channel = dps(&[]);
    let registry = build_registry(&app, channel.clone())
        .await
        .with_main_endpoint(&format!("http://{main}"))
        .with_route_for(&[FN.to_string()], channel, &format!("http://{dead}"));
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
    ));
    seed_codes(app.db(), 5).await;
    let open = inbox_row(
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-route", None),
    )
    .await;

    assert_eq!(refused_code(wp.fiscalize(&open).await), "DPS_UNREACHABLE");
    drop(listener);
}

// ── the rehearsal of 2026-12-14: a relay that accepts TCP and closes it ───────

/// A link relay in the mode seen at the rehearsal: it accepts every TCP connection and closes it
/// at once. Returns its address and how many connections it has accepted.
async fn accept_and_close_relay() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (addr, accepted)
}

/// The production probe for the register's `https` address, behind a switch that lets the
/// shift be opened first (the rehearsal's shift was opened while the link was up).
struct LinkThenRelay {
    link_up: std::sync::atomic::AtomicBool,
    real: TcpReachability,
}

#[async_trait]
impl DpsReachability for LinkThenRelay {
    async fn reachable(&self, timeout: Duration) -> bool {
        if self.link_up.load(Ordering::SeqCst) {
            return true;
        }
        self.real.reachable(timeout).await
    }
}

#[tokio::test]
async fn a_relay_that_accepts_tcp_and_closes_it_is_an_outage_caught_before_anything_is_minted() {
    let (relay, accepted) = accept_and_close_relay().await;
    let app = boot_app().await;
    let dps = dps(&["DPS-SFN-OPEN"]);
    let registry = build_registry(&app, dps.clone()).await;
    seed_boot_baseline(app.db()).await;
    let probe = Arc::new(LinkThenRelay {
        link_up: std::sync::atomic::AtomicBool::new(true),
        real: TcpReachability::for_endpoint(&format!("https://{relay}")).unwrap(),
    });
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(
            app.clone(),
            Arc::new(registry),
            Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
        )
        .with_reachability(probe.clone()),
    );
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-relay-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN must ACK");
    assert_eq!(open.document_state, DocState::Ack);
    let sent_before = dps.call_count();

    // The relay goes into accept-and-close. A register that may not work offline (no offline
    // code): the sale is refused before anything is minted and the register stays usable.
    probe.link_up.store(false, Ordering::SeqCst);
    let sale = inbox_row(app.db(), sell("idem-relay-1")).await;
    assert_eq!(refused_code(wp.fiscalize(&sale).await), "DPS_UNREACHABLE");
    assert!(
        accepted.load(Ordering::SeqCst) >= 1,
        "the probe reached the relay"
    );
    assert_eq!(mode(app.db()).await, "ONLINE");
    assert_eq!(doc_count_by_type(app.db(), "SELL").await, 0);
    // The refusal created nothing: its key is free again (PRRO_GATE-91d).
    assert_eq!(inbox_rows(app.db(), &sale.request_id).await, 0);
    assert_eq!(dps.call_count(), sent_before, "nothing was sent");

    // With offline codes the SAME request (sent again, recorded afresh) is served offline: the
    // register moved OFFLINE, the receipt issued offline, and not one wire call for it.
    seed_codes(app.db(), 5).await;
    let sale = inbox_row(app.db(), sell("idem-relay-1")).await;
    let outcome = wp
        .fiscalize(&sale)
        .await
        .expect("the sale is served offline");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert!(outcome.offline.is_some(), "answered as an offline receipt");
    assert_eq!(mode(app.db()).await, "OFFLINE");
    assert_eq!(audit(app.db(), "AUTO_GO_OFFLINE").await.len(), 1);
    assert_eq!(doc_count_by_request_id(app.db(), &sale.request_id).await, 1);
    assert_eq!(dps.call_count(), sent_before, "nothing was sent");
    let sending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND state = 'SENDING'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(sending, 0, "no document is held");
}

#[tokio::test]
async fn a_register_on_the_main_address_is_probed_there() {
    // The mirror image: the main address is dead, another register's route is alive —
    // this register talks to the main one, so for it the service is unreachable.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let alive = listener.local_addr().unwrap();
    let dead = closed_port().await;
    let app = boot_app_with(&format!(
        "[supervisor]\nenabled = false\n[supervisor.dps]\nendpoint = \"http://{alive}\"\n\n\
         [offline]\nauto_enter_on_unreachable = true\nauto_enter_probe_attempts = 2\nauto_enter_probe_timeout_ms = 500"
    ))
    .await;
    let channel = dps(&[]);
    // What the registry records wins over the config: the main address is the dead one.
    let registry = build_registry(&app, channel.clone())
        .await
        .with_main_endpoint(&format!("http://{dead}"))
        .with_route_for(
            &["4999999999".to_string()],
            channel,
            &format!("http://{alive}"),
        );
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
    ));
    seed_codes(app.db(), 5).await;
    let open = inbox_row(
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-ae-main", None),
    )
    .await;

    assert_eq!(refused_code(wp.fiscalize(&open).await), "DPS_UNREACHABLE");
    drop(listener);
}

// ── a send that never left: aborted, and the same request issued offline ─────────

use prro::db::invariant_scan::Violation;
use prro::db::repositories::fiscal_documents;
use prro::runtime::ingress::replay::{resolve_replay, ReplayResolution};
use prro::transports::dps::dto::{
    CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::{DpsError, GrpcDpsChannel, RawSendObservation};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The tax-service side of the rehearsal: the shift opens through the stub; once `cut`, every
/// send goes through `wire` — a REAL `GrpcDpsChannel`, whose observation the transport mints.
struct Link {
    stub: Arc<StubDpsChannel>,
    wire: GrpcDpsChannel,
    cut: std::sync::atomic::AtomicBool,
}

impl Link {
    fn is_cut(&self) -> bool {
        self.cut.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for Link {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        if self.is_cut() {
            self.wire.send_chk(e).await
        } else {
            self.stub.send_chk(e).await
        }
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        if self.is_cut() {
            self.wire.send_chk_observed(e).await
        } else {
            self.stub.send_chk_observed(e).await
        }
    }
    async fn last_chk(&self, s: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.stub.last_chk(s).await
    }
    async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.stub.ping(e).await
    }
    async fn status_rro(&self, s: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.stub.status_rro(s).await
    }
    async fn info_rro(&self, s: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.stub.info_rro(s).await
    }
    async fn ask_offline_codes(&self, e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.stub.ask_offline_codes(e).await
    }
}

struct LinkRig {
    app: App,
    wp: Arc<dyn WritePathEntry>,
    link: Arc<Link>,
    stub: Arc<StubDpsChannel>,
}

/// A register with its shift opened online, the probe FORCED to pass (so a failure hits the
/// send itself), and the wire of the cut link pointed at `wire_endpoint`.
async fn link_rig(wire_endpoint: &str, acks_after_open: &[&str], open: bool) -> LinkRig {
    let app = boot_app().await;
    let mut acks = vec!["DPS-SFN-OPEN"];
    acks.extend_from_slice(acks_after_open);
    let stub = dps(&acks);
    let link = Arc::new(Link {
        stub: stub.clone(),
        wire: GrpcDpsChannel::connect_lazy(wire_endpoint, Duration::from_secs(5)).unwrap(),
        cut: std::sync::atomic::AtomicBool::new(false),
    });
    let registry = build_registry(&app, link.clone()).await;
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(
            app.clone(),
            Arc::new(registry),
            Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
        )
        .with_reachability(Probe::always(true)),
    );
    if open {
        let opened = drive(
            &*wp,
            app.db(),
            entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-nl-OPEN", None),
        )
        .await
        .expect("online SHIFT_OPEN must ACK");
        assert_eq!(opened.document_state, DocState::Ack);
    }
    LinkRig {
        app,
        wp,
        link,
        stub,
    }
}

/// A server that reads until the request's own bytes (the `check_sign`, uncompressed in the
/// gRPC message) arrived — the request WAS written — then closes without answering.
async fn close_after_the_request_arrived() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await;
                let mut seen = 0usize;
                let mut buf = [0u8; 4096];
                // Preface (24) + settings + the request's HEADERS frame (its path alone is
                // ~50 bytes): past 150 bytes the request is on the wire.
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen += n,
                    }
                    if seen > 150 {
                        return;
                    }
                }
            });
        }
    });
    addr
}

async fn doc_state_of(pool: &SqlitePool, request_id: &[u8; 16]) -> Option<String> {
    sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE request_id = ?")
        .bind(&request_id[..])
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn node_seed(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(certainty, evidence kind, evidence text, apply state)` of the request's reservation.
async fn reservation_of(
    pool: &SqlitePool,
    request_id: &[u8; 16],
) -> (String, String, String, String) {
    sqlx::query_as(
        "SELECT r.submission_certainty, r.evidence_kind, r.evidence_text, r.apply_state \
         FROM delivery_reservation r JOIN fiscal_documents fd ON fd.document_id = r.document_id \
         WHERE fd.request_id = ?",
    )
    .bind(&request_id[..])
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn active_pointer(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT active_delivery_reservation_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The replay of the request (the same key and payload, as a 1C retry sends it).
async fn replay(pool: &SqlitePool, e: NewInboxEntry) -> ReplayResolution {
    match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Replay(row) => resolve_replay(&row, pool).await.unwrap(),
        other => panic!("expected a replay, got {other:?}"),
    }
}

#[tokio::test]
async fn a_send_that_never_left_is_aborted_and_the_same_request_is_issued_offline() {
    let (relay, accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], true).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    let seed_before = node_seed(pool).await;
    let sent_before = rig.stub.call_count();
    rig.link.cut.store(true, Ordering::SeqCst);

    let sale = inbox_row(pool, sell("idem-nl-1")).await;
    let outcome = rig
        .wp
        .fiscalize(&sale)
        .await
        .expect("the same request is issued offline");

    // The answer: the offline receipt.
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert!(outcome.offline.is_some(), "answered as an offline receipt");
    assert!(
        accepted.load(Ordering::SeqCst) >= 1,
        "the send reached the relay"
    );
    assert_eq!(
        rig.stub.call_count(),
        sent_before,
        "nothing reached the tax service"
    );
    // The first document: aborted, never issued; its reservation released, the register NOT stopped.
    assert_eq!(
        doc_state_of(pool, &sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    assert_eq!(
        reservation_of(pool, &sale.request_id).await,
        (
            "SUBMITTED_UNKNOWN".to_string(),
            "NoResponse".to_string(),
            "LocalHandshakeFailure".to_string(),
            "APPLIED".to_string()
        )
    );
    assert_eq!(active_pointer(pool).await, None, "the fence is released");
    assert_eq!(mode(pool).await, "OFFLINE");
    // The re-issue: the SAME request under its derived id, offline.
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    assert_eq!(
        doc_state_of(pool, &derived).await.as_deref(),
        Some("OFFLINE_LOCAL_ACK")
    );
    assert_eq!(
        doc_count_by_type(pool, "SELL").await,
        2,
        "the aborted one and the re-issue"
    );
    // D2: the aborted document never moved the seed — the offline chain starts from the seed
    // the sale found.
    let begin_prev: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT previous_hash FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        begin_prev, seed_before,
        "the seed the abort left is the seed it found"
    );
    // Every move audited.
    assert_eq!(audit(pool, "SEND_NEVER_LEFT_ABORTED").await.len(), 1);
    assert_eq!(audit(pool, "AUTO_GO_OFFLINE").await.len(), 1);
    assert_eq!(audit(pool, "SEND_NEVER_LEFT_REISSUED").await.len(), 1);
    assert_eq!(inbox_state(pool, &sale.request_id).await, "DONE");
    // The replay of the original request answers the offline receipt.
    match replay(pool, sell("idem-nl-1")).await {
        ReplayResolution::Completed(r) => assert!(r.issued_offline, "{r:?}"),
        other => panic!("the replay must answer the offline receipt, got {other:?}"),
    }
    let answer = fiscal_documents::terminal_outcome_by_request_id(pool, &sale.request_id)
        .await
        .unwrap()
        .expect("the request's answer");
    assert_eq!(answer.state, DocState::OfflineLocalAck);
    assert!(answer.issued_offline);
    assert_eq!(prro::db::invariant_scan::scan(pool).await.unwrap(), vec![]);
}

/// Operator decision 2026-12-16 — the permission to sell excisable goods is judged when a request
/// is CONVERTED at the ingress. An excise sale accepted while the register was allowed to sell
/// excisable goods, whose send then never leaves, is re-issued offline from the payload it was
/// accepted with — even though the setting was switched off in between (a new request is refused).
#[tokio::test]
async fn an_accepted_excise_sale_is_reissued_offline_after_the_permission_was_switched_off() {
    use prro::runtime::ingress::convert::{convert_to_signer_payload, ConvertError};
    use prro::runtime::ingress::dto::CanonicalCommand;

    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], false).await;
    let pool = rig.app.db();
    let secure = rig.app.db_secure();
    // The default tax table (`ГБ` = group 5, excise 5 %), before the shift opens.
    prro::runtime::bootstrap::bootstrap_fn_defaults(secure, FN)
        .await
        .expect("default tax groups and payment forms");
    prro::admin_w4_z0::set_excise_sale_by(pool, FN, Some(true), None, None)
        .await
        .expect("allowed");
    let opened = drive(
        &*rig.wp,
        pool,
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-xs-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN must ACK");
    assert_eq!(opened.document_state, DocState::Ack);
    seed_codes(pool, 5).await;

    // The sale as the ingress converts it while the register may sell excisable goods.
    let sale_cmd = |idem: &str| -> CanonicalCommand {
        serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "fiscal_number": FN,
            "command_type": "SELL",
            "idempotency_key": idem,
            "cashier_id": CASHIER,
            "department": null,
            "return_check_number": null,
            "payload": {
                "direction": "SALE",
                "goods": [{"name": "Пиво", "quantity_milli": 1000, "price_kopecks": TOTAL_KOP,
                           "tax_group_1": 5, "tax_group_2": 0, "article_code": 7,
                           "uktzed": "2203001000"}],
                "payments": [{"type": "CASH", "amount_kopecks": TOTAL_KOP}],
                "totals": {"sale_kopecks": TOTAL_KOP, "return_kopecks": 0},
            }
        }))
        .expect("the command parses")
    };
    let converted = convert_to_signer_payload(&sale_cmd("idem-xs-1"), FN, pool, secure)
        .await
        .expect("accepted while allowed");
    let sale = inbox_row(
        pool,
        entry(
            "SELL",
            &converted.payload_json,
            "idem-xs-1",
            Some(TOTAL_KOP),
        ),
    )
    .await;

    // Switched off before the write path serves it: a NEW request is refused now.
    prro::admin_w4_z0::set_excise_sale_by(pool, FN, Some(false), None, None)
        .await
        .expect("not allowed");
    assert!(matches!(
        convert_to_signer_payload(&sale_cmd("idem-xs-2"), FN, pool, secure).await,
        Err(ConvertError::ExciseSaleNotAllowed { tax_group: 5, .. })
    ));

    // The send never leaves: aborted, and the same request issued offline.
    rig.link.cut.store(true, Ordering::SeqCst);
    let outcome = rig
        .wp
        .fiscalize(&sale)
        .await
        .expect("the accepted request is issued offline");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(
        doc_state_of(pool, &sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    assert_eq!(
        doc_state_of(pool, &derived).await.as_deref(),
        Some("OFFLINE_LOCAL_ACK")
    );
    let reissued: String =
        sqlx::query_scalar("SELECT payload_json FROM fiscal_documents WHERE request_id = ?")
            .bind(&derived[..])
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        reissued, converted.payload_json,
        "the payload it was accepted with"
    );
    assert_eq!(audit(pool, "SEND_NEVER_LEFT_REISSUED").await.len(), 1);
    assert_eq!(prro::db::invariant_scan::scan(pool).await.unwrap(), vec![]);
}

#[tokio::test]
async fn a_send_that_never_left_on_a_register_that_may_not_go_offline_is_refused_and_it_sells_on() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &["DPS-SFN-2"], true).await;
    let pool = rig.app.db();
    rig.link.cut.store(true, Ordering::SeqCst);

    // No offline code: the register may not go offline.
    let sale = inbox_row(pool, sell("idem-nl-2")).await;
    assert_eq!(
        refused_code(rig.wp.fiscalize(&sale).await),
        "DPS_UNREACHABLE"
    );
    assert_eq!(
        doc_state_of(pool, &sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    assert_eq!(mode(pool).await, "ONLINE", "not stopped");
    assert_eq!(active_pointer(pool).await, None, "the fence is released");
    assert_eq!(inbox_state(pool, &sale.request_id).await, "REJECTED");
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    assert_eq!(
        doc_state_of(pool, &derived).await,
        None,
        "nothing re-issued"
    );
    let not_entered = audit(pool, "AUTO_GO_OFFLINE_NOT_ENTERED").await;
    let hit = not_entered
        .iter()
        .any(|(_, p)| p.contains("SEND_NEVER_LEFT") && p.contains("NO_OFFLINE_CODES"));
    assert!(hit, "{not_entered:?}");
    assert!(matches!(
        replay(pool, sell("idem-nl-2")).await,
        ReplayResolution::Failed(_)
    ));

    // The link is back: the next sale goes online and is acknowledged.
    rig.link.cut.store(false, Ordering::SeqCst);
    let next = drive(&*rig.wp, pool, sell("idem-nl-3"))
        .await
        .expect("the register sells on");
    assert_eq!(next.document_state, DocState::Ack);
    assert_eq!(prro::db::invariant_scan::scan(pool).await.unwrap(), vec![]);
}

/// A crash between the abort (committed) and the re-issue: the boot sweep converges the
/// request to a refusal from its ledger (the aborted document, no re-issue) — it never issues
/// anything itself (D-R1: the reaper never re-fiscalizes; the cashier may already have rung the
/// sale again). Zero documents issued for the request, never two.
#[tokio::test]
async fn a_crash_between_the_abort_and_the_reissue_ends_in_a_refusal_never_a_second_receipt() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], true).await;
    let pool = rig.app.db();
    rig.link.cut.store(true, Ordering::SeqCst);
    let sale = inbox_row(pool, sell("idem-nl-4")).await;
    assert_eq!(
        refused_code(rig.wp.fiscalize(&sale).await),
        "DPS_UNREACHABLE"
    );
    // The state a crash right after the abort leaves: the document ABORTED (its reservation
    // applied), the request's inbox row still PROCESSING, nothing re-issued yet.
    sqlx::query("UPDATE ingress_inbox SET status = 'PROCESSING' WHERE request_id = ?")
        .bind(&sale.request_id[..])
        .execute(pool)
        .await
        .unwrap();
    // While it rests so, a replay is told the truth: not issued.
    assert!(matches!(
        replay(pool, sell("idem-nl-4")).await,
        ReplayResolution::Failed(_)
    ));
    seed_codes(pool, 5).await;

    let reaped = prro::services::reconciliation::inbox_reaper::sweep(pool, None)
        .await
        .unwrap();
    assert_eq!(reaped.failed_terminalised, 1, "{reaped:?}");
    assert_eq!(inbox_state(pool, &sale.request_id).await, "REJECTED");
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    assert_eq!(
        doc_state_of(pool, &derived).await,
        None,
        "boot issues nothing"
    );
    let issued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'SELL' \
         AND state NOT IN ('ABORTED','REJECTED','CANCELLED')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(issued, 0);
    assert!(matches!(
        replay(pool, sell("idem-nl-4")).await,
        ReplayResolution::Failed(_)
    ));
    assert_eq!(prro::db::invariant_scan::scan(pool).await.unwrap(), vec![]);
}

/// A failure AFTER the request was written stays what it was: ambiguous, the document held,
/// the register stopped — nothing aborted, nothing re-issued. And the scan's rule holds: an
/// ABORTED document over such a reservation would be a violation.
#[tokio::test]
async fn a_send_that_failed_after_the_request_was_written_stays_held() {
    let server = close_after_the_request_arrived().await;
    let rig = link_rig(&format!("http://{server}"), &[], true).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    rig.link.cut.store(true, Ordering::SeqCst);

    let sale = inbox_row(pool, sell("idem-nl-5")).await;
    let outcome = rig
        .wp
        .fiscalize(&sale)
        .await
        .expect("a held send answers in progress");
    assert_eq!(outcome.document_state, DocState::Sending);
    assert_eq!(mode(pool).await, "STOP_MODE");
    let (certainty, kind, text, apply) = reservation_of(pool, &sale.request_id).await;
    assert_eq!(
        (certainty.as_str(), kind.as_str(), apply.as_str()),
        ("SUBMITTED_UNKNOWN", "NoResponse", "PENDING_APPLY")
    );
    assert_ne!(text, "LocalHandshakeFailure");
    assert!(audit(pool, "SEND_NEVER_LEFT_ABORTED").await.is_empty());
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    assert_eq!(doc_state_of(pool, &derived).await, None);

    // The scan's rule: this document ABORTED (a raw bypass) is a violation.
    sqlx::query("UPDATE fiscal_documents SET state = 'ABORTED' WHERE request_id = ?")
        .bind(&sale.request_id[..])
        .execute(pool)
        .await
        .unwrap();
    let violations = prro::db::invariant_scan::scan(pool).await.unwrap();
    let hit = violations
        .iter()
        .any(|v| matches!(v, Violation::AbortedOverSubmittedUnknown { .. }));
    assert!(hit, "{violations:?}");
}

/// A shift open whose send never left keeps the hold (operator F4: only sale, return and
/// service cash are re-issued).
#[tokio::test]
async fn a_shift_open_whose_send_never_left_keeps_the_hold() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], false).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    rig.link.cut.store(true, Ordering::SeqCst);

    let open = inbox_row(
        pool,
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-nl-open-cut", None),
    )
    .await;
    let outcome = rig.wp.fiscalize(&open).await.expect("held: in progress");
    assert_eq!(outcome.document_state, DocState::Sending);
    assert_eq!(mode(pool).await, "STOP_MODE");
    assert_eq!(
        doc_state_of(pool, &open.request_id).await.as_deref(),
        Some("SENDING")
    );
    assert!(audit(pool, "SEND_NEVER_LEFT_ABORTED").await.is_empty());
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Put a SELL document under `request_id` in `state`, resting as an offline-issued sale rests
/// (its own offline number and code; an lnd far above the register's). Returns its id (hex).
async fn plant_sale_doc(pool: &SqlitePool, request_id: &[u8; 16], state: &str) -> String {
    let document_id: [u8; 16] = *RequestId::new().as_bytes();
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
         state, backend_profile_id, transport_profile_id, fs_mode, business_ts, total_sum_kop, \
         payload_json, payload_sha256_canonical, offline_fiscal_no, offline_dps_code) \
         VALUES (?, ?, ?, 900, 'SELL', ?, 'b', 't', 'OFFLINE', ?, ?, ?, ?, 1, 'PLANTED-CODE')",
    )
    .bind(&document_id[..])
    .bind(&request_id[..])
    .bind(FN)
    .bind(state)
    .bind(OPEN_TS)
    .bind(TOTAL_KOP)
    .bind(SELL_PAYLOAD)
    .bind(&[0u8; 32][..])
    .execute(pool)
    .await
    .unwrap();
    hex(&document_id)
}

/// Documents of `request_id` or its re-issue that were issued (neither aborted, refused nor
/// cancelled).
async fn issued_for(pool: &SqlitePool, request_id: &[u8; 16]) -> i64 {
    let derived = fiscal_documents::reissue_request_id(request_id);
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE request_id IN (?, ?) \
         AND state NOT IN ('ABORTED','REJECTED','CANCELLED')",
    )
    .bind(&request_id[..])
    .bind(&derived[..])
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn all_docs(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The re-issue IS issued (`OFFLINE_LOCAL_ACK`) but the sub-run's answer is a failure: the
/// original request is answered by the issued re-issue — never refused. CONSTRUCTED: the sub-run
/// writes nothing after its offline commit, so no fault seam reaches past it; the re-issue's
/// document is put in place first, and the smallest public entry that reaches the branch is
/// driven — `WritePathEntry::fiscalize` over the real never-left send. The sub-run's acquire meets
/// the issued document and refuses (`terminal_document_for_request_id`).
#[tokio::test]
async fn an_issued_reissue_behind_a_failed_answer_is_the_answer_never_a_refusal() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], true).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    rig.link.cut.store(true, Ordering::SeqCst);
    let sale = inbox_row(pool, sell("idem-nl-6")).await;
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    let planted = plant_sale_doc(pool, &derived, "OFFLINE_LOCAL_ACK").await;

    let outcome = rig
        .wp
        .fiscalize(&sale)
        .await
        .expect("the issued re-issue is the answer");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(hex(outcome.document_id.as_bytes()), planted);
    assert_eq!(
        outcome.offline.and_then(|o| o.fiscal_no).as_deref(),
        Some("PLANTED-CODE")
    );
    assert_eq!(
        doc_state_of(pool, &sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    assert_eq!(inbox_state(pool, &sale.request_id).await, "DONE");
    assert_eq!(audit(pool, "SEND_NEVER_LEFT_REISSUED").await.len(), 1);
    match replay(pool, sell("idem-nl-6")).await {
        ReplayResolution::Completed(r) => {
            assert!(r.issued_offline, "{r:?}");
            assert_eq!(r.document_id, planted);
        }
        other => panic!("the replay must answer the issued re-issue, got {other:?}"),
    }
    assert_eq!(issued_for(pool, &sale.request_id).await, 1);
}

/// The twin: the re-issue's document is NOT issued (`ABORTED`) — the request stays refused.
#[tokio::test]
async fn a_reissue_that_was_not_issued_leaves_the_request_refused() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], true).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    rig.link.cut.store(true, Ordering::SeqCst);
    let sale = inbox_row(pool, sell("idem-nl-7")).await;
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    plant_sale_doc(pool, &derived, "ABORTED").await;

    assert!(rig.wp.fiscalize(&sale).await.is_err());
    assert_eq!(inbox_state(pool, &sale.request_id).await, "REJECTED");
    assert!(audit(pool, "SEND_NEVER_LEFT_REISSUED").await.is_empty());
    assert!(matches!(
        replay(pool, sell("idem-nl-7")).await,
        ReplayResolution::Failed(_)
    ));
    assert_eq!(issued_for(pool, &sale.request_id).await, 0);
}

/// A crash after the re-issue was issued, before the original request's row was closed (a
/// trigger fails the close transaction, standing in for the crash): the first answer is still the
/// offline receipt; the boot inbox sweep converges the original row `DONE` through the redirect —
/// its replay answers the re-issue, nothing is minted, the ledger is clean.
#[tokio::test]
async fn a_crash_after_the_reissue_before_the_original_row_closed_converges_at_boot() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], true).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    rig.link.cut.store(true, Ordering::SeqCst);
    sqlx::query(
        "CREATE TRIGGER crash_before_close BEFORE UPDATE OF status ON ingress_inbox \
         WHEN NEW.status = 'DONE' AND NEW.idempotency_key = 'idem-nl-8' \
         BEGIN SELECT RAISE(ABORT, 'crash before the original row is closed'); END",
    )
    .execute(pool)
    .await
    .unwrap();

    let sale = inbox_row(pool, sell("idem-nl-8")).await;
    let outcome = rig
        .wp
        .fiscalize(&sale)
        .await
        .expect("the re-issue is issued");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    // What the crash leaves: the original document aborted, its row PROCESSING, the re-issue
    // issued (its own row PROCESSING, as every offline document's until the drain or the reaper).
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    assert_eq!(
        doc_state_of(pool, &sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    assert_eq!(inbox_state(pool, &sale.request_id).await, "PROCESSING");
    assert_eq!(
        doc_state_of(pool, &derived).await.as_deref(),
        Some("OFFLINE_LOCAL_ACK")
    );
    assert_eq!(inbox_state(pool, &derived).await, "PROCESSING");
    assert!(audit(pool, "SEND_NEVER_LEFT_REISSUED").await.is_empty());
    sqlx::query("DROP TRIGGER crash_before_close")
        .execute(pool)
        .await
        .unwrap();
    let docs_before = all_docs(pool).await;

    let reaped = prro::services::reconciliation::inbox_reaper::sweep(pool, None)
        .await
        .unwrap();
    assert_eq!(
        (reaped.failed_terminalised, reaped.no_doc_terminalised),
        (0, 0),
        "{reaped:?}"
    );
    assert_eq!(inbox_state(pool, &sale.request_id).await, "DONE");
    assert_eq!(inbox_state(pool, &derived).await, "DONE");
    assert_eq!(all_docs(pool).await, docs_before, "the sweep mints nothing");
    match replay(pool, sell("idem-nl-8")).await {
        ReplayResolution::Completed(r) => {
            assert!(r.issued_offline, "{r:?}");
            assert_eq!(r.document_id, hex(outcome.document_id.as_bytes()));
        }
        other => panic!("the replay must answer the re-issue, got {other:?}"),
    }
    assert_eq!(issued_for(pool, &sale.request_id).await, 1);
    assert_eq!(prro::db::invariant_scan::scan(pool).await.unwrap(), vec![]);
}

/// The replay of the ORIGINAL request while its re-issue is on its way through the drain
/// (sending, sent, confirming, held for retry): the completed answer the first pass gave — the
/// re-issue as an offline receipt (its offline number and business time, `issued_offline`), not
/// the tax service's id the drain may have stamped, never a drift. The original's own document
/// was online (aborted, no offline number): only the re-issue's own row says how it was issued.
/// The drain states are put on the re-issue's row directly.
#[tokio::test]
async fn the_replay_of_the_original_answers_the_reissue_while_it_drains() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let rig = link_rig(&format!("https://{relay}"), &[], true).await;
    let pool = rig.app.db();
    seed_codes(pool, 5).await;
    rig.link.cut.store(true, Ordering::SeqCst);
    let sale = inbox_row(pool, sell("idem-nl-9")).await;
    let first = rig.wp.fiscalize(&sale).await.expect("re-issued offline");
    assert_eq!(inbox_state(pool, &sale.request_id).await, "DONE");
    let derived = fiscal_documents::reissue_request_id(&sale.request_id);
    let (code, business_ts): (String, String) = sqlx::query_as(
        "SELECT offline_dps_code, business_ts FROM fiscal_documents WHERE request_id = ?",
    )
    .bind(&derived[..])
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        first.offline.as_ref().and_then(|o| o.fiscal_no.as_deref()),
        Some(code.as_str())
    );

    for state in ["SENDING", "SENT", "KVT1", "KVT2", "ERROR_RETRYABLE"] {
        sqlx::query(
            "UPDATE fiscal_documents SET state = ?, server_fiscal_no = 'DPS-DRAINED' \
             WHERE request_id = ?",
        )
        .bind(state)
        .bind(&derived[..])
        .execute(pool)
        .await
        .unwrap();
        match replay(pool, sell("idem-nl-9")).await {
            ReplayResolution::Completed(r) => {
                assert!(r.issued_offline, "{state}: {r:?}");
                assert_eq!(r.document_state, "OFFLINE_LOCAL_ACK", "{state}");
                assert_eq!(r.document_id, hex(first.document_id.as_bytes()), "{state}");
                assert_eq!(r.fiscal_id.as_deref(), Some(code.as_str()), "{state}");
                // Its business time, as an answer shows it (`YYYY-MM-DD HH:MM:SS`, UTC).
                let business_at = chrono::DateTime::parse_from_rfc3339(&business_ts)
                    .expect("business_ts is RFC 3339")
                    .with_timezone(&chrono::Utc)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
                assert_eq!(
                    r.fiscal_ts.as_deref(),
                    Some(business_at.as_str()),
                    "{state}"
                );
                assert_eq!(r.sale_total_kopecks, TOTAL_KOP as u64, "{state}");
            }
            other => panic!("{state}: the replay must answer the re-issue, got {other:?}"),
        }
    }
}

/// A tax service that accepts every document (ids `SFN-0`, `SFN-1`, …; `lastChk` answers the
/// last one, confirmed) and reports the register online: enough for a shift open, a drain and the
/// return online. Once `cut`, every send goes through `wire` (the relay).
struct AcceptingLink {
    wire: GrpcDpsChannel,
    cut: std::sync::atomic::AtomicBool,
    accepted: AtomicUsize,
    last: Mutex<Option<String>>,
}

#[async_trait]
impl DpsChannel for AcceptingLink {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        if self.cut.load(Ordering::SeqCst) {
            return self.wire.send_chk(e).await;
        }
        let id = format!("SFN-{}", self.accepted.fetch_add(1, Ordering::SeqCst));
        *self.last.lock().unwrap() = Some(id.clone());
        Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        if self.cut.load(Ordering::SeqCst) {
            return self.wire.send_chk_observed(e).await;
        }
        prro::transports::dps::dto::scripted_observation(self.send_chk(e).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        match self.last.lock().unwrap().clone() {
            Some(id) => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: vec![0xDE; 64],
            }),
            None => Err(DpsError::Transport("nothing accepted yet".into())),
        }
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("ping is not exercised here".into()))
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("no operator list here".into()))
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("codes are seeded here".into()))
    }
}

/// Two sales in a row on one register whose sends never left, the register back online between
/// them (its first re-issue drained): both are re-issued offline, each under its own derived
/// request id — two offline receipts, each the answer of its own original.
#[tokio::test]
async fn two_never_left_sales_in_a_row_are_two_reissues_under_their_own_ids() {
    let (relay, _accepted) = accept_and_close_relay().await;
    let app = boot_app().await;
    let link = Arc::new(AcceptingLink {
        wire: GrpcDpsChannel::connect_lazy(&format!("https://{relay}"), Duration::from_secs(5))
            .unwrap(),
        cut: std::sync::atomic::AtomicBool::new(false),
        accepted: AtomicUsize::new(0),
        last: Mutex::new(None),
    });
    let registry = build_registry(&app, link.clone()).await;
    seed_boot_baseline(app.db()).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(
            app.clone(),
            Arc::new(registry),
            Arc::new(FixedClock::from_rfc3339(CLOCK_FRESH)),
        )
        .with_reachability(Probe::always(true)),
    );
    let pool = app.db();
    let opened = drive(
        &*wp,
        pool,
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-nl2-OPEN", None),
    )
    .await
    .expect("online SHIFT_OPEN");
    assert_eq!(opened.document_state, DocState::Ack);
    seed_codes(pool, 10).await;

    // The first: never left, re-issued offline.
    link.cut.store(true, Ordering::SeqCst);
    let sale1 = inbox_row(pool, sell("idem-nl2-1")).await;
    let first = wp.fiscalize(&sale1).await.expect("the first is re-issued");
    assert_eq!(first.document_state, DocState::OfflineLocalAck);
    assert_eq!(mode(pool).await, "OFFLINE");

    // The link is back: the return online drains the session (the first re-issue with it).
    link.cut.store(false, Ordering::SeqCst);
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    prro::services::offline_sync::return_online_probe::run_tick_for_fn(pool, &*link, FN, &fn_sign)
        .await
        .expect("probe tick");
    let ctx = FixtureLoader
        .load(CASHIER, Path::new("/tmp/k1.dat"), b"secret1")
        .await
        .unwrap();
    let view = prro::services::reconciliation::runtime::RuntimeView {
        dps: &*link,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    for tick in 0..3 {
        app.drain_offline_backlog_scheduled(FN, &view)
            .await
            .unwrap_or_else(|e| panic!("drain tick {tick}: {e:?}"));
        app.converge_online_for_fn(FN, &view)
            .await
            .unwrap_or_else(|e| panic!("convergence tick {tick}: {e:?}"));
        if mode(pool).await == "ONLINE" {
            break;
        }
    }
    assert_eq!(mode(pool).await, "ONLINE", "the register is back online");

    // The second: never left either, re-issued offline under ITS derived id.
    link.cut.store(true, Ordering::SeqCst);
    let sale2 = inbox_row(pool, sell("idem-nl2-2")).await;
    let second = wp.fiscalize(&sale2).await.expect("the second is re-issued");
    assert_eq!(second.document_state, DocState::OfflineLocalAck);

    let (d1, d2) = (
        fiscal_documents::reissue_request_id(&sale1.request_id),
        fiscal_documents::reissue_request_id(&sale2.request_id),
    );
    assert_ne!(d1, d2);
    for (original, derived) in [(&sale1, d1), (&sale2, d2)] {
        assert_eq!(
            doc_state_of(pool, &original.request_id).await.as_deref(),
            Some("ABORTED")
        );
        assert_eq!(inbox_state(pool, &original.request_id).await, "DONE");
        assert!(doc_state_of(pool, &derived).await.is_some());
        assert_eq!(issued_for(pool, &original.request_id).await, 1);
    }
    let offline_sales: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'SELL' \
         AND offline_fiscal_no IS NOT NULL AND state NOT IN ('ABORTED','REJECTED','CANCELLED')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(offline_sales, 2, "two offline receipts");
    assert_eq!(audit(pool, "SEND_NEVER_LEFT_REISSUED").await.len(), 2);
    let mut answered = Vec::new();
    for idem in ["idem-nl2-1", "idem-nl2-2"] {
        match replay(pool, sell(idem)).await {
            ReplayResolution::Completed(r) => {
                assert!(r.issued_offline, "{idem}: {r:?}");
                answered.push(r.document_id);
            }
            other => panic!("{idem}: the replay must answer its re-issue, got {other:?}"),
        }
    }
    assert_eq!(answered[0], hex(first.document_id.as_bytes()));
    assert_eq!(answered[1], hex(second.document_id.as_bytes()));
    assert_ne!(answered[0], answered[1]);
}

/// The issued re-issue behind a failed answer has gone further than its offline commit: the drain
/// (it does not take the register's write lease) has sent it, or it waits for a person's ruling. It
/// is issued all the same: the original request is answered by it — never refused, or the sale is
/// rung a second time. CONSTRUCTED as `an_issued_reissue_behind_a_failed_answer_is_the_answer_never_a_refusal`.
#[tokio::test]
async fn an_issued_reissue_past_its_offline_commit_is_the_answer_too() {
    for (state, now) in [
        ("SENT", DocState::Sent),
        (
            "REQUIRES_MANUAL_RECONCILIATION",
            DocState::RequiresManualReconciliation,
        ),
    ] {
        let (relay, _accepted) = accept_and_close_relay().await;
        let rig = link_rig(&format!("https://{relay}"), &[], true).await;
        let pool = rig.app.db();
        seed_codes(pool, 5).await;
        rig.link.cut.store(true, Ordering::SeqCst);
        let sale = inbox_row(pool, sell("idem-nl-10")).await;
        let derived = fiscal_documents::reissue_request_id(&sale.request_id);
        let planted = plant_sale_doc(pool, &derived, state).await;

        let outcome = rig.wp.fiscalize(&sale).await.unwrap_or_else(|e| {
            panic!("{state}: the re-issue is issued, its request was refused: {e:?}")
        });
        assert_eq!(outcome.document_state, now);
        assert_eq!(hex(outcome.document_id.as_bytes()), planted, "{state}");
        assert_eq!(inbox_state(pool, &sale.request_id).await, "DONE", "{state}");
        assert_eq!(issued_for(pool, &sale.request_id).await, 1, "{state}");
    }
}
