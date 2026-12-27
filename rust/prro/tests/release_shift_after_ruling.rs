//! The senior cashier's close of a shift left in `REQUIRES_MANUAL_RECONCILIATION` after the
//! operator's `NotAcceptedOffline` ruling: a `Z_REPORT` by a senior cashier releases the shift
//! back to `OPENED` and the normal Z closes it (operator decisions 2026-12-09).
//!
//! The stuck register is reproduced from the real flow (demo, 2026-12-09): an online shift
//! with an accepted sale → offline → two offline sales and the shift's Z → the drain's first
//! document is rejected `-5` → the shift goes `CLOSING_LOCAL_PENDING_DRAIN →
//! REQUIRES_MANUAL_RECONCILIATION` (edge 14), the node `STOP_MODE` →
//! `resolve-operator-pending --resolution not-accepted-offline` → the node `GOING_ONLINE`, the
//! offline session `DRAINING`; the shift's own Z is cancelled with the sales, so the shift stays in
//! manual reconciliation (without that Z the ruling returns it — `ruled_session_completes.rs`).
//! Nothing — the drain, the online convergence, the start — takes it further; every sale is
//! refused. Only a SENIOR cashier's Z releases it (`services::reconciliation::shift_release`,
//! the pre-step in `services::write_path::inline`) — and only when every precondition holds.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::cashier_roles::{self, CashierRole};
use prro::db::repositories::delivery_reservation::OperatorResolution;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{
    fiscal_documents, fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig,
};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::{online_convergence, ReconciliationRuntime, RuntimeView};
use prro::services::write_path::inline;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::App;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000457";
const TN: &str = "12345678";
const CASHIER: &str = "test-cashier";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const ONLINE_SELL: &str = r#"{"items":[{"code":"item-1","name":"Online item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const ONLINE_TOTAL: i64 = 15000;
const OFFLINE_SELL: &str = r#"{"items":[{"code":"item-7","name":"Offline bread","price_kop":2500,"quantity_thousandths":2000,"sum_kop":5000}],"payments":[{"name":"Cash","sum_kop":5000,"type_code":"0"}]}"#;
const OFFLINE_TOTAL: i64 = 5000;

// ─── A real ATTACHED CMS around given content (no key: the signature value is stubbed) ───

const TEST_CERT_DER: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/SELF_SIGNED_ENC_6929.cer"
));

struct StubRawSigner;
impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

fn attached_cms(content: &[u8]) -> Vec<u8> {
    let signer = StubRawSigner;
    CmsSigner {
        cert_der: TEST_CERT_DER,
        signer: &signer,
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        content,
        CmsBuildOptions {
            attached: true,
            signing_time: Some(std::time::SystemTime::now()),
        },
    )
    .expect("attached CMS over the committed test cert")
    .cms_der
}

struct AttachedCmsCrypto;

#[async_trait]
impl CryptoProvider for AttachedCmsCrypto {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        Ok(SignedCmsBytes(attached_cms(request.canonical_xml)))
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("verify_dstu is not exercised here");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("unwrap_envelope is not exercised here");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("fetch_cert_by_ski is not exercised here");
    }
}

fn signing_ctx() -> SigningContext {
    SigningContext {
        provider: Arc::new(AttachedCmsCrypto) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test("operator-1".into(), [0u8; 32], vec![]),
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
}

fn fn_sign() -> CheckSignBlob {
    CheckSignBlob(vec![0xAB, 0xCD])
}

// ─── The tax service, stubbed ───

/// `send_chk` answers from its queue, or — the queue empty — accepts under a fresh id.
/// `lastChk` answers from its queue, or — the queue empty — with the last check it accepted.
struct TaxServiceStub {
    send_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    last_accepted_id: Mutex<Option<String>>,
    send_calls: AtomicUsize,
    last_calls: AtomicUsize,
}

impl TaxServiceStub {
    fn new() -> Self {
        Self {
            send_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            last_accepted_id: Mutex::new(None),
            send_calls: AtomicUsize::new(0),
            last_calls: AtomicUsize::new(0),
        }
    }
    /// A tax service whose latest accepted check is `id`.
    fn remembering(id: &str) -> Self {
        let s = Self::new();
        *s.last_accepted_id.lock().unwrap() = Some(id.to_string());
        s
    }
    fn push_send(&self, r: Result<CheckAck, DpsError>) {
        self.send_q.lock().unwrap().push_back(r);
    }
    fn push_last(&self, r: Result<CheckAck, DpsError>) {
        self.last_q.lock().unwrap().push_back(r);
    }
    fn send_calls(&self) -> usize {
        self.send_calls.load(Ordering::SeqCst)
    }
    fn last_calls(&self) -> usize {
        self.last_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for TaxServiceStub {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.send_calls.fetch_add(1, Ordering::SeqCst);
        let answer = self
            .send_q
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(ack(&format!("SFN-AUTO-{n}"), vec![])));
        if let Ok(a) = &answer {
            *self.last_accepted_id.lock().unwrap() = Some(a.id.clone());
        }
        answer
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.last_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(scripted) = self.last_q.lock().unwrap().pop_front() {
            return scripted;
        }
        let id = self
            .last_accepted_id
            .lock()
            .unwrap()
            .clone()
            .expect("lastChk: nothing scripted or accepted");
        Ok(ack(&id, vec![0xDE; 64]))
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("ping is not exercised here")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("info_rro is not exercised here")
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("ask_offline_codes is not exercised here")
    }
}

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.to_string(),
        id_sign: vec![],
        data_sign,
    }
}

fn reject_minus_5() -> Result<CheckAck, DpsError> {
    Err(DpsError::Server {
        code: -5,
        message: "offline id in online mode".into(),
    })
}

// ─── The register ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("release.db")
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

/// A register with no shift yet: its config and `node_state` ONLINE / CLOSED.
async fn seed_register(pool: &SqlitePool) {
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
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(pool)
    .await
    .unwrap();
}

/// One document through the real write path against `stub`: its state, or the refusal.
async fn submit(
    app: &App,
    op: &str,
    payload: &str,
    total: Option<i64>,
    idem: &str,
    stub: &TaxServiceStub,
) -> Result<DocState, String> {
    submit_as(app, CASHIER, op, payload, total, idem, stub).await
}

/// [`submit`] signed by `cashier`.
async fn submit_as(
    app: &App,
    cashier: &str,
    op: &str,
    payload: &str,
    total: Option<i64>,
    idem: &str,
    stub: &TaxServiceStub,
) -> Result<DocState, String> {
    let gate = prro::services::time_budget::system_gate();
    submit_gated(app, cashier, op, payload, total, idem, stub, gate).await
}

#[allow(clippy::too_many_arguments)]
async fn submit_gated(
    app: &App,
    cashier: &str,
    op: &str,
    payload: &str,
    total: Option<i64>,
    idem: &str,
    stub: &TaxServiceStub,
    budget_gate: prro::services::time_budget::TimeBudgetGate<'_>,
) -> Result<DocState, String> {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
    let now = chrono::Utc::now().to_rfc3339();
    inbox::insert(
        app.db(),
        &NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: idem.into(),
            payload_json: payload.into(),
            payload_sha256_canonical,
            correlation_id: None,
            signed_by_cashier_id: Some(cashier.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some(now.clone()),
            total_sum_kop: total,
        },
    )
    .await
    .unwrap();
    let row = InboxRow {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        status: "NEW".into(),
        payload_json: payload.into(),
        payload_sha256_canonical,
        correlation_id: None,
        received_at: now.clone(),
        signed_by_cashier_id: Some(cashier.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some(now),
        total_sum_kop: total,
    };
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    inline::run(
        app.db(),
        app.db_secure(),
        stub,
        &signing_ctx(),
        &fn_sign(),
        &guard,
        &row,
        budget_gate,
    )
    .await
    .map(|o| o.document_state)
    .map_err(|e| format!("{e:?}"))
}

/// An online document accepted under `sfn`.
async fn online(app: &App, op: &str, payload: &str, total: Option<i64>, idem: &str, sfn: &str) {
    let stub = TaxServiceStub::new();
    stub.push_send(Ok(ack(sfn, vec![])));
    stub.push_last(Ok(ack(sfn, vec![0xDE; 64])));
    assert_eq!(
        submit(app, op, payload, total, idem, &stub).await,
        Ok(DocState::Ack),
        "{op} {idem} → ACK"
    );
}

async fn offline_sale(app: &App, idem: &str) {
    let stub = TaxServiceStub::new();
    assert_eq!(
        submit(app, "SELL", OFFLINE_SELL, Some(OFFLINE_TOTAL), idem, &stub).await,
        Ok(DocState::OfflineLocalAck),
        "offline sale {idem} → OFFLINE_LOCAL_ACK"
    );
    assert_eq!(stub.send_calls(), 0, "an offline sale sends nothing");
}

/// One tick of the supervisor's backlog drain against `stub`.
async fn drain(app: &App, stub: &TaxServiceStub) {
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    app.drain_offline_backlog_scheduled(
        FN,
        &RuntimeView {
            dps: stub,
            signing_ctx: &ctx,
            fn_sign: &fn_sign,
        },
    )
    .await
    .expect("drain tick");
}

/// One start, as the supervisor runs it, against `stub`.
async fn start(app: &App, stub: &TaxServiceStub) {
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: stub,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    }))
    .await
    .expect("the start succeeds");
}

/// One online-convergence tick against `stub`.
async fn converge(app: &App, stub: &TaxServiceStub) {
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    online_convergence::run_tick_for_fn(
        app.db(),
        &RuntimeView {
            dps: stub,
            signing_ctx: &ctx,
            fn_sign: &fn_sign,
        },
        FN,
    )
    .await
    .expect("convergence tick");
}

async fn scalar_str(pool: &SqlitePool, sql: &str) -> String {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn node_mode(pool: &SqlitePool) -> String {
    scalar_str(pool, "SELECT mode FROM node_state WHERE fiscal_number = ?").await
}

async fn node_shift_state(pool: &SqlitePool) -> String {
    scalar_str(
        pool,
        "SELECT shift_state FROM node_state WHERE fiscal_number = ?",
    )
    .await
}

async fn shift_row_state(pool: &SqlitePool) -> String {
    scalar_str(
        pool,
        "SELECT s.state FROM shifts s JOIN node_state n ON n.current_shift_id = s.shift_id \
         WHERE n.fiscal_number = ?",
    )
    .await
}

async fn session_states(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY rowid")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn audit_count(pool: &SqlitePool, event: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Everything the release could move, to prove a refusal moved nothing.
async fn snapshot(pool: &SqlitePool) -> String {
    let node: (String, String, Option<Vec<u8>>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT mode, shift_state, current_shift_id, last_known_unsigned_xml_sha256 \
         FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let shifts: Vec<String> =
        sqlx::query_scalar("SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY rowid")
            .bind(FN)
            .fetch_all(pool)
            .await
            .unwrap();
    let docs: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT lnd, state, chain_superseded_at FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    format!(
        "{node:?} {shifts:?} {docs:?} {:?}",
        session_states(pool).await
    )
}

/// The flow seen live on the demo, 2026-12-09, up to the operator's ruling.
///
/// Online SHIFT_OPEN (`SFN-OPEN`) + sale (`SFN-1`) → offline → two offline sales (the first
/// also issues the session's opening document) and the shift's Z → the probe returns the register to
/// `GOING_ONLINE` → the drain: when `begin_accepted`, the opening document is accepted
/// (`SFN-BEGIN`) and the first sale is rejected `-5`; otherwise the opening document itself is
/// rejected `-5` → `STOP_MODE`, shift in manual reconciliation → the ruling
/// `NotAcceptedOffline`.
async fn ruled_register(begin_accepted: bool) -> (tempfile::TempDir, App) {
    let (dir, app) = boot_app().await;
    seed_register(app.db()).await;
    online(
        &app,
        "SHIFT_OPEN",
        SHIFT_OPEN_PAYLOAD,
        None,
        "idem-open",
        "SFN-OPEN",
    )
    .await;
    online(
        &app,
        "SELL",
        ONLINE_SELL,
        Some(ONLINE_TOTAL),
        "idem-online-1",
        "SFN-1",
    )
    .await;
    let codes: Vec<String> = (0..10).map(|i| format!("RS-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed codes");
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    offline_sale(&app, "idem-offline-1").await;
    offline_sale(&app, "idem-offline-2").await;
    let offline_z = TaxServiceStub::new();
    assert_eq!(
        submit(&app, "Z_REPORT", "{}", None, "idem-offline-z", &offline_z).await,
        Ok(DocState::OfflineLocalAck),
        "fixture: the shift closed offline"
    );

    let probe = TaxServiceStub::new();
    return_online_probe::run_tick_for_fn(app.db(), &probe, FN, &fn_sign())
        .await
        .expect("probe tick");
    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE", "fixture: probe");

    let stub = TaxServiceStub::remembering("SFN-1");
    if begin_accepted {
        stub.push_send(Ok(ack("SFN-BEGIN", vec![])));
    }
    stub.push_send(reject_minus_5());
    drain(&app, &stub).await;
    assert_eq!(
        node_mode(app.db()).await,
        "STOP_MODE",
        "fixture: the drain stopped"
    );
    assert_eq!(
        node_shift_state(app.db()).await,
        "REQUIRES_MANUAL_RECONCILIATION",
        "fixture: edge 14"
    );

    let rid: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .expect("fixture: the rejected document's reservation awaits the ruling");
    let rid: [u8; 16] = rid.try_into().unwrap();
    prro::admin::resolve_operator_pending(
        app.db(),
        FN,
        rid,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");
    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE", "fixture: ruled");
    assert_eq!(
        shift_row_state(app.db()).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    (dir, app)
}

/// The tax service as it stands after the ruling: its latest check is `latest`.
fn tax_service(latest: &str) -> TaxServiceStub {
    TaxServiceStub::remembering(latest)
}

/// The cached role of `cashier` (as the tax service answered it).
async fn set_role(pool: &SqlitePool, cashier: &str, senior: bool) {
    cashier_roles::replace_for_register(
        pool,
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: cashier.into(),
            senior,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-09T20:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
}

/// A Z_REPORT by `cashier`, the tax service's latest check being `stub`'s.
async fn z_by(
    app: &App,
    cashier: &str,
    idem: &str,
    stub: &TaxServiceStub,
) -> Result<DocState, String> {
    submit_as(app, cashier, "Z_REPORT", "{}", None, idem, stub).await
}

/// The released shift's Z: accepted as `SFN-Z`.
fn z_accepting_tax_service() -> TaxServiceStub {
    let stub = TaxServiceStub::remembering("SFN-1");
    stub.push_send(Ok(ack("SFN-Z", vec![])));
    stub
}

async fn release_audit(pool: &SqlitePool) -> serde_json::Value {
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&payload).unwrap()
}

async fn sfn_hash(pool: &SqlitePool, sfn: &str) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE server_fiscal_no = ?",
    )
    .bind(sfn)
    .fetch_one(pool)
    .await
    .unwrap()
}

// ═══════════════════════════════ T1 ═══════════════════════════════

/// The stuck register: nothing takes it out of manual reconciliation, a sale is refused; a
/// SENIOR cashier's Z releases the shift and closes it.
#[tokio::test]
async fn t1_a_ruled_register_is_closed_by_a_senior_cashiers_z() {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;

    // The drain finishes the offline session beside the shift (the tax service never learned of it,
    // so no END); neither it, nor the online convergence, nor the start moves the shift.
    let stub = tax_service("SFN-1");
    drain(&app, &stub).await;
    converge(&app, &stub).await;
    start(&app, &stub).await;
    assert_eq!(stub.send_calls(), 0, "nothing is sent for a stuck register");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        node_shift_state(pool).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    assert_eq!(
        shift_row_state(pool).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    assert_eq!(session_states(pool).await.last().unwrap(), "CLOSED");
    let before = snapshot(pool).await;
    let sale = submit(
        &app,
        "SELL",
        ONLINE_SELL,
        Some(ONLINE_TOTAL),
        "idem-stuck",
        &tax_service("SFN-1"),
    )
    .await;
    assert!(
        sale.is_err(),
        "a sale on the shift in manual reconciliation is refused: {sale:?}"
    );
    assert_eq!(
        snapshot(pool).await,
        before,
        "the refused sale changed nothing"
    );

    // The senior cashier's Z: the release, then the normal Z.
    let tip_before_z = sfn_hash(pool, "SFN-1").await;
    let z = z_by(&app, CASHIER, "idem-z", &z_accepting_tax_service()).await;
    assert_eq!(
        z,
        Ok(DocState::Ack),
        "the senior cashier's Z closes the released shift"
    );
    assert_eq!(node_shift_state(pool).await, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await.last().unwrap(), "CLOSED");
    assert_eq!(
        audit_count(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION").await,
        1
    );
    assert_eq!(audit_count(pool, "SHIFT_RELEASE_REFUSED").await, 0);

    // The Z chains from our tip — the last document the tax service accepted.
    let (z_prev, z_shift): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT previous_hash, shift_id FROM fiscal_documents WHERE server_fiscal_no = 'SFN-Z'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        z_prev, tip_before_z,
        "the Z's previous hash is our tip (SFN-1)"
    );

    // The Z counted only what the tax service accepted: the one online sale.
    let shift_id = prro::db::models::ids::ShiftId::from_bytes(z_shift.try_into().unwrap());
    let counted = fiscal_documents::list_shift_issued_receipts(pool, FN, shift_id)
        .await
        .unwrap();
    let counted_sum: i64 = counted
        .iter()
        .map(|(_, payload, _)| {
            serde_json::from_str::<serde_json::Value>(payload).unwrap()["payments"][0]["sum_kop"]
                .as_i64()
                .unwrap()
        })
        .sum();
    assert_eq!((counted.len(), counted_sum), (1, ONLINE_TOTAL));
    let audit = release_audit(pool).await;
    assert_eq!(audit["next_z_preview"]["SELL"]["receipts"], 1);
    assert_eq!(audit["next_z_preview"]["SELL"]["sum_kop"], ONLINE_TOTAL);

    // The release lists the receipts to re-issue, with their items (the cancelled Z is no receipt
    // to re-issue; the list carries it all the same).
    let ruled_out: Vec<&serde_json::Value> = audit["ruled_out_receipts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["doc_type"] != "Z_REPORT")
        .collect();
    assert_eq!(ruled_out.len(), 2, "both offline sales: {ruled_out:#?}");
    for r in ruled_out {
        assert_eq!(r["doc_type"], "SELL");
        assert_eq!(r["total_sum_kop"], OFFLINE_TOTAL);
        assert!(r["offline_fiscal_no"].as_i64().is_some());
        assert_eq!(r["items"][0]["name"], "Offline bread");
        assert_eq!(r["items"][0]["quantity_thousandths"], 2000);
        assert_eq!(r["items"][0]["price_kop"], 2500);
    }

    // The ledger is clean, and the next shift opens.
    prro::db::invariant_scan::assert_clean(pool).await;
    online(
        &app,
        "SHIFT_OPEN",
        SHIFT_OPEN_PAYLOAD,
        None,
        "idem-open-2",
        "SFN-OPEN-2",
    )
    .await;
    assert_eq!(node_shift_state(pool).await, "OPENED");
}

/// An ordinary cashier's Z on the shift in manual reconciliation is refused; nothing moves
/// and the tax service is not asked.
#[tokio::test]
async fn an_ordinary_cashiers_z_is_refused_and_changes_nothing() {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, false).await;
    let before = snapshot(pool).await;
    let stub = z_accepting_tax_service();
    let z = z_by(&app, CASHIER, "idem-z-ordinary", &stub).await;
    let err = z.expect_err("an ordinary cashier cannot close a shift after manual reconciliation");
    assert!(err.contains("SHIFT_RELEASE_NEEDS_SENIOR_CASHIER"), "{err}");
    assert_eq!(snapshot(pool).await, before);
    assert_eq!(
        (stub.send_calls(), stub.last_calls()),
        (0, 0),
        "the tax service is not asked"
    );
    assert_eq!(
        audit_count(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION").await,
        0
    );
}

/// A sale by the senior cashier on the shift in manual reconciliation stays refused: only a
/// Z releases.
#[tokio::test]
async fn a_senior_cashiers_sale_on_the_shift_stays_refused() {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    let before = snapshot(pool).await;
    let sale = submit(
        &app,
        "SELL",
        ONLINE_SELL,
        Some(ONLINE_TOTAL),
        "idem-sale-senior",
        &tax_service("SFN-1"),
    )
    .await;
    assert!(sale.is_err(), "{sale:?}");
    assert_eq!(snapshot(pool).await, before);
    assert_eq!(
        audit_count(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION").await,
        0
    );
}

// ═══════════ refusals, one per precondition (through the Z trigger) ═══════════

/// `tamper` the ruled register, then a senior cashier's Z against `stub` must be refused
/// with `code`, change nothing and leave one `SHIFT_RELEASE_REFUSED` row.
async fn assert_refused(begin_accepted: bool, tamper: &str, stub: TaxServiceStub, code: &str) {
    let (_dir, app) = ruled_register(begin_accepted).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    if !tamper.is_empty() {
        sqlx::raw_sql(tamper).execute(pool).await.expect("tamper");
    }
    let before = snapshot(pool).await;
    let z = z_by(&app, CASHIER, "idem-z-refused", &stub).await;
    let err = z.expect_err("the release must be refused");
    assert!(err.contains(code), "expected {code}, got {err}");
    assert_eq!(snapshot(pool).await, before, "a refusal changes nothing");
    assert_eq!(stub.send_calls(), 0, "no Z is sent");
    assert_eq!(audit_count(pool, "SHIFT_RELEASE_REFUSED").await, 1);
    assert_eq!(
        audit_count(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION").await,
        0
    );
    // The refusal row says what stopped the release, for the operator.
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'SHIFT_RELEASE_REFUSED'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["fiscal_number"], FN, "{payload}");
    assert_eq!(payload["code"], code, "{payload}");
    assert!(
        payload["message"].as_str().is_some_and(|m| m.len() > 10),
        "the refusal names its reason: {payload}"
    );
}

#[tokio::test]
async fn p2_a_stopped_register_is_not_released() {
    assert_refused(
        false,
        "UPDATE node_state SET mode = 'STOP_MODE'",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_NODE_MODE",
    )
    .await;
}

#[tokio::test]
async fn p3_a_pending_delivery_reservation_is_not_released_over() {
    assert_refused(
        false,
        // The ledger's own guard forbids APPLIED → PENDING_APPLY; the test builds the state.
        "DROP TRIGGER delivery_reservation_apply_state_transition; \
         UPDATE delivery_reservation SET apply_state = 'PENDING_APPLY' \
         WHERE rowid = (SELECT MAX(rowid) FROM delivery_reservation)",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_DELIVERY_PENDING",
    )
    .await;
}

#[tokio::test]
async fn p4_a_shift_open_not_accepted_is_not_released() {
    assert_refused(
        false,
        "UPDATE fiscal_documents SET state = 'KVT2', server_fiscal_no = NULL \
         WHERE doc_type = 'SHIFT_OPEN'",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED",
    )
    .await;
}

/// With the tax service's number the opening IS accepted, whatever confirmation it waits for: such a
/// wait does not end while the shift is in manual reconciliation (PERSON-4).
#[tokio::test]
async fn p4_a_numbered_opening_waiting_for_its_confirmation_is_accepted() {
    for state in ["SENT", "KVT1", "KVT2"] {
        let (_dir, app) = ruled_register(false).await;
        let pool = app.db();
        set_role(pool, CASHIER, true).await;
        let changed = sqlx::query(
            "UPDATE fiscal_documents SET state = ? \
             WHERE doc_type = 'SHIFT_OPEN' AND server_fiscal_no IS NOT NULL",
        )
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1, "fixture");
        let z = z_by(&app, CASHIER, "idem-z", &z_accepting_tax_service()).await;
        assert_eq!(
            audit_count(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION").await,
            1,
            "{state}: {z:?}"
        );
        assert_eq!(audit_count(pool, "SHIFT_RELEASE_REFUSED").await, 0);
    }
}

#[tokio::test]
async fn p5_a_shift_with_a_closing_document_is_not_released() {
    assert_refused(
        false,
        "UPDATE fiscal_documents SET doc_type = 'Z_REPORT', state = 'KVT1' \
         WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents WHERE state = 'CANCELLED')",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT",
    )
    .await;
}

#[tokio::test]
async fn p6_an_undelivered_offline_document_is_not_released_over() {
    assert_refused(
        false,
        "UPDATE fiscal_documents SET state = 'OFFLINE_LOCAL_ACK' \
         WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents \
                      WHERE state = 'CANCELLED' AND doc_type = 'SELL')",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT",
    )
    .await;
}

/// P6's ruling clause: the held offline document WITHOUT `chain_superseded_at` (the
/// operator did not rule on it) — while another document of the shift carries the marker,
/// so P7 alone would not catch it.
#[tokio::test]
async fn p6_a_held_document_the_operator_did_not_rule_on_is_not_released_over() {
    assert_refused(
        false,
        "UPDATE fiscal_documents SET chain_superseded_at = NULL \
         WHERE state = 'REQUIRES_MANUAL_RECONCILIATION'; \
         UPDATE fiscal_documents SET chain_superseded_at = '2026-12-09 20:00:00' \
         WHERE state = 'CANCELLED'",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT",
    )
    .await;
}

#[tokio::test]
async fn p7_no_ruling_no_release() {
    assert_refused(
        false,
        "UPDATE fiscal_documents SET state = 'CANCELLED' \
         WHERE state = 'REQUIRES_MANUAL_RECONCILIATION'; \
         UPDATE fiscal_documents SET chain_superseded_at = NULL",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_NO_RULING",
    )
    .await;
}

#[tokio::test]
async fn p8_a_seed_that_is_not_the_chain_tip_is_not_released() {
    assert_refused(
        false,
        "UPDATE node_state SET last_known_unsigned_xml_sha256 = zeroblob(32)",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_SEED_NOT_CHAIN_TIP",
    )
    .await;
}

#[tokio::test]
async fn p9_a_tax_service_whose_latest_check_is_not_ours_is_not_released() {
    let stub = tax_service("SFN-1");
    stub.push_last(Ok(ack(
        "FOREIGN-ID",
        attached_cms(b"<RQ V=\"1\">SOMEONE ELSE'S CHECK</RQ>"),
    )));
    assert_refused(false, "", stub, "SHIFT_RELEASE_TIP_DIVERGED").await;
}

/// A check that cannot be opened, under an id we do not know: the tax service was not understood —
/// "could not be checked now", not a divergence.
#[tokio::test]
async fn p9_an_unopenable_latest_check_under_an_unknown_id_is_not_a_divergence() {
    let stub = tax_service("SFN-1");
    stub.push_last(Ok(ack("FOREIGN-ID", b"not a CMS".to_vec())));
    assert_refused(false, "", stub, "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE").await;
}

/// "No document of this register", in both shapes, though the tax service numbered the shift's own
/// documents: the answer is behind — "could not be checked now", not a divergence.
#[tokio::test]
async fn p9_an_empty_answer_is_not_a_divergence_in_either_shape() {
    for answer in [Ok(ack("", vec![])), Err(DpsError::NotFound)] {
        let stub = tax_service("SFN-1");
        stub.push_last(answer);
        assert_refused(false, "", stub, "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE").await;
    }
}

/// The tax service holds the very document the operator ruled "not accepted": the release is
/// refused, and the row says what the check is.
#[tokio::test]
async fn p9_a_ruled_out_document_the_tax_service_holds_is_named_in_the_refusal() {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    let ruled_out: Vec<u8> = sqlx::query_scalar(
        "SELECT df.content FROM document_files df \
         JOIN fiscal_documents fd ON fd.document_id = df.document_id \
         WHERE df.kind = 'SIGNED_XML' AND fd.state = 'REQUIRES_MANUAL_RECONCILIATION' \
           AND fd.chain_superseded_at IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let stub = tax_service("SFN-1");
    stub.push_last(Ok(ack("THE-NUMBER-IT-GAVE", ruled_out)));
    let before = snapshot(pool).await;

    let refused = z_by(&app, CASHIER, "idem-z-ruled-out", &stub)
        .await
        .expect_err("the release must be refused");

    assert!(refused.contains("SHIFT_RELEASE_TIP_DIVERGED"), "{refused}");
    assert_eq!(snapshot(pool).await, before, "a refusal changes nothing");
    assert_eq!(stub.send_calls(), 0, "no Z is sent");
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'SHIFT_RELEASE_REFUSED'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["answer"], "own_ruled_out", "{payload}");
}

/// A request for offline codes whose answer was lost, built on the delivered tip (written by hand,
/// as the request writes its loss), and the tax service's latest check IS that request: the release
/// settles it with the answer it has — our tip moves to the request — and then the check is our
/// tip: released, and the Z closes the shift.
#[tokio::test]
async fn p9_a_lost_code_request_the_tax_service_holds_is_settled_before_the_check_is_judged() {
    const REQUEST: &[u8] = b"<RQ V=\"1\">T112</RQ>";
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    let (tip, tip_lnd): (Vec<u8>, i64) = sqlx::query_as(
        "SELECT unsigned_xml_sha256, lnd FROM fiscal_documents WHERE server_fiscal_no = 'SFN-1'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let request_hash = Sha256::digest(REQUEST);
    prro::db::repositories::audit_log::append(
        pool,
        "node_state",
        FN,
        "OFFLINE_CODES_REQUEST_AMBIGUOUS",
        prro::db::models::enums::Severity::Warning,
        None,
        Some(
            &serde_json::json!({
                "request_sha256": hex(&request_hash),
                "built_on_seed": hex(&tip),
                "accepted_lnd": tip_lnd,
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    let stub = z_accepting_tax_service();
    stub.push_last(Ok(ack("T112-ID", attached_cms(REQUEST))));

    let z = z_by(&app, CASHIER, "idem-z-after-codes", &stub).await;

    assert_eq!(z, Ok(DocState::Ack));
    assert_eq!(node_shift_state(pool).await, "CLOSED");
    let audit = release_audit(pool).await;
    assert_eq!(
        audit["tax_service_tip"]["dps_last_chk_id"], "T112-ID",
        "{audit}"
    );
    let witness: Vec<String> = sqlx::query_scalar(
        "SELECT source FROM chain_seed_transitions WHERE fiscal_number = ? AND new_seed = ?",
    )
    .bind(FN)
    .bind(&request_hash[..])
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(witness, ["T112_CONFIRMED_LATE"]);
    // And the Z is chained from the request.
    let z_previous: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT previous_hash FROM fiscal_documents WHERE server_fiscal_no = 'SFN-Z'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(z_previous.as_deref(), Some(&request_hash[..]));
}

#[tokio::test]
async fn p9_an_unreachable_tax_service_is_not_released() {
    let stub = tax_service("SFN-1");
    stub.push_last(Err(DpsError::Transport("tcp connect error".into())));
    assert_refused(false, "", stub, "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE").await;
}

/// The same refusal of a CLIENT's request — the ingress gate, `with_try_again_key_freed` — is "try
/// again later" (`503`): no row is left under the key, the refusal's own audit row stays, and
/// once the tax service answers the same key releases the shift and is its Z: one Z.
#[tokio::test]
async fn p9_an_unreachable_tax_service_frees_a_clients_key_and_the_same_key_is_the_z() {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    let freed = prro::services::time_budget::system_gate().with_try_again_key_freed();
    let z = |stub: TaxServiceStub| {
        let app = &app;
        async move {
            submit_gated(
                app,
                CASHIER,
                "Z_REPORT",
                "{}",
                None,
                "idem-z-later",
                &stub,
                freed,
            )
            .await
        }
    };
    let rows = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM ingress_inbox WHERE idempotency_key = 'idem-z-later'",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let before = snapshot(pool).await;
    for refusals in 1..=2 {
        let stub = tax_service("SFN-1");
        stub.push_last(Err(DpsError::Transport("tcp connect error".into())));
        let refused = z(stub).await.expect_err("the release must be refused");
        assert!(
            refused.contains("SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE"),
            "{refused}"
        );
        assert!(rows().await.is_empty(), "no row is left under the key");
        assert_eq!(
            (
                audit_count(pool, "SHIFT_RELEASE_REFUSED_AT_Z").await,
                audit_count(pool, "INGRESS_NEW_ROW_RELEASED").await
            ),
            (refusals, refusals)
        );
    }
    assert_eq!(snapshot(pool).await, before, "a refusal changes nothing");
    assert_eq!(z(z_accepting_tax_service()).await, Ok(DocState::Ack));
    assert_eq!(rows().await, ["DONE"]);
    let issued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'Z_REPORT' AND state = 'ACK'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(issued, 1, "one Z");
}

/// The latest check is our OLDER document (the shift's opening one): the answer is behind — "could
/// not be checked now", not a divergence.
#[tokio::test]
async fn p9_an_answer_that_is_behind_is_not_a_divergence() {
    let stub = tax_service("SFN-1");
    stub.push_last(Ok(ack("SFN-OPEN", b"not a CMS".to_vec())));
    assert_refused(false, "", stub, "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE").await;
}

/// The drain had the session's opening document accepted before the sale was rejected: the
/// tax service knows the session — not released before the drain has finished it.
#[tokio::test]
async fn p10_a_session_the_tax_service_knows_is_not_aborted() {
    assert_refused(
        true,
        "",
        tax_service("SFN-BEGIN"),
        "SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE",
    )
    .await;
}

// ═══════════════════ the seam's single caller ═══════════════════

/// The seam out of manual reconciliation is reached from TWO places only: the release core
/// (`shift_release.rs`, which the write path's Z pre-step in `inline.rs` calls) and the undo of
/// an online Z / close the tax service definitively refused
/// (`transition::undo_refused_shift_document`, operator decision 2026-12-13) — both through the
/// projection pair in `transition.rs`. The whitelist keeps no edge out.
#[test]
fn the_release_seam_has_a_single_caller() {
    use std::process::Command;
    let src = format!("{}/src", env!("CARGO_MANIFEST_DIR"));
    let pins: [(&str, &[&str]); 3] = [
        (
            "release_from_manual_reconciliation_tx",
            &["repositories/shifts.rs", "shift/transition.rs"],
        ),
        (
            "release_shift_from_manual_reconciliation",
            &["shift/transition.rs", "reconciliation/shift_release.rs"],
        ),
        (
            "release_after_ruling",
            &["reconciliation/shift_release.rs", "write_path/inline.rs"],
        ),
    ];
    for (needle, allowed) in pins {
        let out = Command::new("grep")
            .args(["-rn", needle, &src])
            .output()
            .expect("grep runs");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.is_empty(), "{needle} must exist");
        let offenders: Vec<&str> = text
            .lines()
            .filter(|l| {
                let mut parts = l.strip_prefix(src.as_str()).unwrap_or(l).splitn(3, ':');
                let p = parts.next().unwrap_or("");
                let code = parts.nth(1).unwrap_or("").trim_start();
                // Documentation that names the seam is not a call.
                !code.starts_with("//") && !allowed.iter().any(|a| p.ends_with(a))
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "{needle} reached outside {allowed:?}: {offenders:#?}"
        );
    }
    use prro::db::repositories::shifts::allowed_transition;
    for to in [
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::OpenedLocalPendingDrain,
        ShiftState::Opened,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closing,
        ShiftState::Closed,
        ShiftState::Error,
    ] {
        assert!(!allowed_transition(
            ShiftState::RequiresManualReconciliation,
            to
        ));
    }
}

// ═══════════ the edges the mutation gate found unpinned (PR #459) ═══════════

/// P1 reads BOTH the register's mirror and the shift row: a shift row that is not in manual
/// reconciliation (a mirror drift) is not released even though `node_state` says it is.
#[tokio::test]
async fn p1_a_shift_row_out_of_manual_reconciliation_is_not_released() {
    assert_refused(
        false,
        "UPDATE shifts SET state = 'OPENED' WHERE state = 'REQUIRES_MANUAL_RECONCILIATION'",
        tax_service("SFN-1"),
        "SHIFT_RELEASE_NOT_IN_MANUAL_RECONCILIATION",
    )
    .await;
}

/// The session to abort may rest OPEN or OPENING as well as DRAINING: each is aborted by the
/// release, and the Z then closes the shift.
async fn released_from_session_state(state: &str) {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    sqlx::query("UPDATE offline_sessions SET state = ? WHERE state = 'DRAINING'")
        .bind(state)
        .execute(pool)
        .await
        .expect("plant the session state");
    assert_eq!(session_states(pool).await.last().unwrap(), state);
    let z = z_by(&app, CASHIER, "idem-z-session", &z_accepting_tax_service()).await;
    assert_eq!(
        z,
        Ok(DocState::Ack),
        "released from a session resting {state}"
    );
    assert_eq!(session_states(pool).await.last().unwrap(), "ABORTED");
    assert_eq!(node_shift_state(pool).await, "CLOSED");
}

#[tokio::test]
async fn a_session_resting_open_is_aborted_by_the_release() {
    released_from_session_state("OPEN").await;
}

#[tokio::test]
async fn a_session_resting_opening_is_aborted_by_the_release() {
    released_from_session_state("OPENING").await;
}

/// The receipts to re-issue carry the offline fiscal number the customer holds — the code the
/// tax service issued — not our internal ordinal of it.
#[tokio::test]
async fn the_receipts_to_reissue_carry_the_tax_services_offline_code() {
    let (_dir, app) = ruled_register(false).await;
    let pool = app.db();
    set_role(pool, CASHIER, true).await;
    let z = z_by(&app, CASHIER, "idem-z-codes", &z_accepting_tax_service()).await;
    assert_eq!(z, Ok(DocState::Ack));
    let audit = release_audit(pool).await;
    let receipts = audit["ruled_out_receipts"]
        .as_array()
        .expect("ruled_out_receipts listed");
    assert!(!receipts.is_empty(), "{audit}");
    for r in receipts {
        let code = r["offline_code"].as_str().unwrap_or_default();
        assert!(
            code.starts_with("RS-CODE-"),
            "each receipt names the tax service's code: {r}"
        );
    }
}
