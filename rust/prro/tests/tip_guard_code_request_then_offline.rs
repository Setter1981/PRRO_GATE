//! The boot tip guard when a request for offline codes (T=112) is followed by offline sales.
//!
//! The tax service records a code request as the register's LATEST check, under an id the
//! gateway never learns. A register that got codes (online), then went offline and sold, has
//! an undelivered offline tail that chains FROM the code request: the request is the point up
//! to which our chain has been delivered, while the active chain tip is the last offline
//! document. A restart with the tax service reachable — the node `OFFLINE`, or `GOING_ONLINE`
//! before the first backlog document is accepted — must not block the register, and a register
//! already blocked this way must be lifted at the next start so the drain can run.
//!
//! The guard must still block what it exists for: a latest check that is not ours (foreign). A
//! code request that a SUBMITTED document has since followed is ours, and behind: the question is
//! asked again at the next start.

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
use prro::db::models::ids::{RequestId, ShiftId};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{
    fiscal_documents, fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig,
};
use prro::db::types::DbShiftId;
use prro::services::offline_sync::offline_code_replenish::OfflineCodeReplenishService;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::{
    boot_phase, tax_answer, ReconcileGuard, ReconciliationRuntime, RuntimeView,
};
use prro::services::write_path::inline;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::App;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000001";
const TN: &str = "12345678";
const CASHIER: &str = "test-cashier";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
/// How many offline codes each code request is granted.
const CODES: u32 = 20;

// ─── A real ATTACHED CMS around given content (no key: the signature value is stubbed) ───

/// Committed self-signed X.509 test cert (DER) — public, no key material.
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

/// The gateway's signature shape (ATTACHED, as `crypto/in_process.rs` builds it) around
/// `content` — `prro_crypto::cms::signed_data::extract_econtent` reads `content` back.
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

/// A signer whose output is a real attached CMS, so what the register sends can be read
/// back by content — as the tax service returns it from `lastChk`.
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

/// The id the tax service gives a code request — one the register never learns.
const CODE_REQUEST_ID: &str = "E5pXreje7gw";

/// `send_chk` answers from its queue, or — the queue empty — accepts under a fresh id.
/// `lastChk` answers from its queue, or — the queue empty — with the last check it accepted
/// (`send_chk`), or else with the last code request it granted.
struct TaxServiceStub {
    send_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    codes_q: Mutex<VecDeque<Result<OfflineCodesResponse, DpsError>>>,
    received_code_request: Mutex<Option<Vec<u8>>>,
    last_accepted_id: Mutex<Option<String>>,
    send_calls: AtomicUsize,
    last_calls: AtomicUsize,
}

impl TaxServiceStub {
    fn new() -> Self {
        Self {
            send_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            codes_q: Mutex::new(VecDeque::new()),
            received_code_request: Mutex::new(None),
            last_accepted_id: Mutex::new(None),
            send_calls: AtomicUsize::new(0),
            last_calls: AtomicUsize::new(0),
        }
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
            .unwrap_or_else(|| Ok(ack(&format!("DRAIN-SFN-{n}"), vec![])));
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
        if let Some(id) = self.last_accepted_id.lock().unwrap().clone() {
            return Ok(ack(&id, vec![0xDE; 64]));
        }
        let received = self.received_code_request.lock().unwrap().clone();
        let data_sign = received.expect("lastChk: nothing scripted, accepted or requested");
        Ok(ack(CODE_REQUEST_ID, data_sign))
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
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        let answer = self
            .codes_q
            .lock()
            .unwrap()
            .pop_front()
            .expect("codes_q empty");
        if answer.is_ok() {
            *self.received_code_request.lock().unwrap() = Some(envelope.check_sign);
        }
        answer
    }
}

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.to_string(),
        id_sign: vec![],
        data_sign,
    }
}

/// The code request, as the tax service returns it from `lastChk`.
fn code_request_check(request: &[u8]) -> Result<CheckAck, DpsError> {
    Ok(ack(CODE_REQUEST_ID, request.to_vec()))
}

fn foreign_check() -> Result<CheckAck, DpsError> {
    Ok(ack(
        "FOREIGN-ID",
        attached_cms(b"<RQ V=\"1\">SOMEONE ELSE'S CHECK</RQ>"),
    ))
}

// ─── The register ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("tip.db")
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

/// A register trading online: its config, an open shift, `node_state` ONLINE.
async fn seed_online_register(pool: &SqlitePool) {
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
    let shift_id = ShiftId::new();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, ?)",
    )
    .bind(DbShiftId(shift_id))
    .bind(FN)
    .bind(CASHIER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) VALUES (?, ?, ?, ?, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Opened.as_str())
    .bind(DbShiftId(shift_id))
    .execute(pool)
    .await
    .unwrap();
}

/// One SELL through the real write path against `stub`; the document's state when the write
/// path completed.
async fn sell(app: &App, n: i64, stub: &TaxServiceStub) -> DocState {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SELL_PAYLOAD.as_bytes()).into();
    let idempotency_key = format!("idem-tail-{n}");
    inbox::insert(
        app.db(),
        &NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: "SELL".into(),
            idempotency_key: idempotency_key.clone(),
            payload_json: SELL_PAYLOAD.into(),
            payload_sha256_canonical,
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some("2026-12-09T12:00:00Z".into()),
            total_sum_kop: Some(TOTAL_KOP),
        },
    )
    .await
    .unwrap();
    let row = InboxRow {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SELL".into(),
        idempotency_key,
        status: "NEW".into(),
        payload_json: SELL_PAYLOAD.into(),
        payload_sha256_canonical,
        correlation_id: None,
        received_at: "2026-12-09T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-09T12:00:00Z".into()),
        total_sum_kop: Some(TOTAL_KOP),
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
        prro::services::time_budget::system_gate(),
    )
    .await
    .unwrap_or_else(|e| panic!("sale {n} must complete: {e:?}"))
    .document_state
}

/// One online sale accepted under `server_fiscal_no = sfn`.
async fn sell_online(app: &App, n: i64, sfn: &str) {
    let stub = TaxServiceStub::new();
    stub.push_send(Ok(ack(sfn, vec![])));
    stub.push_last(Ok(ack(sfn, vec![0xDE; 64])));
    assert_eq!(sell(app, n, &stub).await, DocState::Ack, "sale {n} → ACK");
}

/// One offline sale: issued locally, nothing sent.
async fn sell_offline(app: &App, n: i64) {
    let stub = TaxServiceStub::new();
    assert_eq!(
        sell(app, n, &stub).await,
        DocState::OfflineLocalAck,
        "offline sale {n} → OFFLINE_LOCAL_ACK"
    );
    assert_eq!(stub.send_calls(), 0, "an offline sale sends nothing");
}

/// A real request for offline codes (signed, sent, granted; seed + witness written by the
/// service). Returns the request as the tax service received it.
async fn request_codes(app: &App, di: u32) -> Vec<u8> {
    let stub = TaxServiceStub::new();
    stub.codes_q
        .lock()
        .unwrap()
        .push_back(Ok(OfflineCodesResponse {
            codes: (0..CODES).map(|j| format!("code-{di}-{j}")).collect(),
        }));
    OfflineCodeReplenishService::replenish_signed_by(
        app,
        &stub,
        &signing_ctx(),
        FN,
        TN,
        di,
        CODES,
        prro::services::offline_sync::offline_code_replenish::RequestedBy::Operator,
    )
    .await
    .expect("the code request is granted");
    let request = stub.received_code_request.lock().unwrap().clone();
    request.expect("the tax service received the request")
}

/// The operator's door (and the automatic entry's machinery): `ONLINE → OFFLINE` + an OPEN
/// offline session.
async fn go_offline(app: &App) {
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// SFN-1 accepted online → a code request granted → the register goes offline → `offline`
/// offline sales (the first one also issues the session's opening document).
async fn code_request_then_offline_sales(offline: i64) -> (tempfile::TempDir, App, Vec<u8>) {
    let (dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell_online(&app, 1, "SFN-1").await;
    let request = request_codes(&app, 1).await;
    go_offline(&app).await;
    for n in 0..offline {
        sell_offline(&app, 100 + n).await;
    }
    (dir, app, request)
}

/// The return-online probe, as the supervisor runs it: the tax service answers → `GOING_ONLINE`.
async fn tax_service_answers_again(app: &App) {
    let stub = TaxServiceStub::new();
    return_online_probe::run_tick_for_fn(app.db(), &stub, FN, &fn_sign())
        .await
        .expect("probe tick");
    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE", "fixture: probe");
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

/// A start whose `lastChk` answers `answers` in order; returns how many times it was asked.
async fn start_answering(app: &App, answers: Vec<Result<CheckAck, DpsError>>) -> usize {
    let stub = TaxServiceStub::new();
    for a in answers {
        stub.push_last(a);
    }
    start(app, &stub).await;
    assert_eq!(stub.send_calls(), 0, "a start sends nothing here");
    stub.last_calls()
}

/// One tick of the supervisor's backlog drain against `stub`.
async fn drain(app: &App, stub: &TaxServiceStub) -> prro::ScheduledDrainOutcome {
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
    .expect("drain tick")
}

async fn run_guard(app: &App, answer: Result<CheckAck, DpsError>) -> boot_phase::TipGuardOutcome {
    let stub = TaxServiceStub::new();
    stub.push_last(answer);
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: &stub,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    boot_phase::run_boot_tip_guard(
        &ReconcileGuard::for_integration_test_only(),
        app.db(),
        FN,
        &view,
        true,
    )
    .await
    .expect("tip guard runs")
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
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

/// `(audit_id, severity, payload)` of every audit row of `event_type`, oldest first.
async fn audits(pool: &SqlitePool, event_type: &str) -> Vec<(i64, String, serde_json::Value)> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT audit_id, severity, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, s, p)| (id, s, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// The guard ran and found the tip consistent, `matched_by`; nothing blocked.
async fn assert_guard_ok(app: &App, matched_by: &str) {
    let stale = audits(app.db(), "TIP_GUARD_STALE_LEDGER").await;
    assert!(stale.is_empty(), "no stale-ledger block: {stale:?}");
    let ok = audits(app.db(), "TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "one TIP_GUARD_OK row: {ok:?}");
    assert_eq!(ok[0].1, "INFO");
    assert_eq!(ok[0].2["matched_by"], matched_by);
}

/// The guard blocked on a MISMATCH against `observed_id`.
async fn assert_blocked(app: &App, expected_sfn: &str, observed_id: &str) {
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    let stale = audits(app.db(), "TIP_GUARD_STALE_LEDGER").await;
    assert_eq!(stale.len(), 1, "one TIP_GUARD_STALE_LEDGER row: {stale:?}");
    assert_eq!(stale[0].1, "CRITICAL");
    assert_eq!(stale[0].2["divergence"], "MISMATCH");
    assert_eq!(stale[0].2["expected_server_fiscal_no"], expected_sfn);
    assert_eq!(stale[0].2["dps_last_chk_id"], observed_id);
    assert!(audits(app.db(), "TIP_GUARD_OK").await.is_empty());
}

/// The drain runs, empties the backlog and brings the register back `ONLINE`.
async fn assert_drains_to_online(app: &App) {
    let stub = TaxServiceStub::new();
    let ran = drain(app, &stub).await;
    assert!(
        matches!(ran, prro::ScheduledDrainOutcome::Ran(_)),
        "the drain runs: {ran:?}"
    );
    assert!(stub.send_calls() >= 2, "the backlog was sent");
    assert_eq!(docs_in_state(app.db(), "OFFLINE_LOCAL_ACK").await, 0);
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

// ─── The defect: a restart with an undelivered offline tail after a code request ───

#[tokio::test]
async fn after_a_code_request_and_offline_sales_a_restart_does_not_block_the_register() {
    let (_dir, app, request) = code_request_then_offline_sales(2).await;
    assert_eq!(node_mode(app.db()).await, "OFFLINE");
    assert_eq!(docs_in_state(app.db(), "OFFLINE_LOCAL_ACK").await, 3);

    let calls = start_answering(&app, vec![code_request_check(&request)]).await;

    assert_eq!(calls, 1, "the guard asked lastChk once");
    assert_eq!(
        node_mode(app.db()).await,
        "OFFLINE",
        "the register still trades offline"
    );
    assert_guard_ok(&app, "CHAIN_TIP_CONTENT").await;
}

#[tokio::test]
async fn going_online_with_the_backlog_not_yet_drained_a_restart_does_not_block_the_register() {
    let (_dir, app, request) = code_request_then_offline_sales(2).await;
    tax_service_answers_again(&app).await;

    // The boot defers a GOING_ONLINE register to the drain (branch d) without a wire
    // exchange, so the guard runs.
    let calls = start_answering(&app, vec![code_request_check(&request)]).await;

    assert_eq!(calls, 1, "the guard asked lastChk once");
    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE");
    assert_guard_ok(&app, "CHAIN_TIP_CONTENT").await;
    assert_drains_to_online(&app).await;
}

#[tokio::test]
async fn a_register_already_blocked_this_way_is_lifted_at_the_next_start() {
    let (_dir, app, request) = code_request_then_offline_sales(2).await;
    // Blocked by the guard on a MISMATCH — the same block a binary that did not recognise this
    // ledger shape left over the code request.
    let blocked = run_guard(&app, foreign_check()).await;
    assert!(
        matches!(blocked, boot_phase::TipGuardOutcome::Blocked { .. }),
        "{blocked:?}"
    );
    assert_eq!(node_mode(app.db()).await, "BLOCKED");

    // Restart: the recheck, then the guard after the reconciliation, both see the request.
    let calls = start_answering(
        &app,
        vec![code_request_check(&request), code_request_check(&request)],
    )
    .await;

    assert_eq!(calls, 2, "the recheck, then the guard");
    assert_eq!(
        node_mode(app.db()).await,
        "GOING_ONLINE",
        "the block is lifted"
    );
    let lifted = audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT").await;
    assert_eq!(lifted.len(), 1, "{lifted:?}");
    assert_eq!(lifted[0].2["matched_by"], "CHAIN_TIP_CONTENT");
    assert_eq!(lifted[0].2["mode_after"], "GOING_ONLINE");
    assert_eq!(lifted[0].2["expected_server_fiscal_no"], "SFN-1");
    assert_eq!(lifted[0].2["dps_last_chk_id"], CODE_REQUEST_ID);
    let ok = audits(app.db(), "TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "{ok:?}");
    assert!(ok[0].0 > lifted[0].0, "the guard ran after the lift");
    assert_eq!(ok[0].2["matched_by"], "CHAIN_TIP_CONTENT");
    // And the backlog goes out.
    assert_drains_to_online(&app).await;
}

// ─── What the guard still blocks ───

#[tokio::test]
async fn a_foreign_latest_check_with_an_offline_tail_still_blocks() {
    let (_dir, app, _request) = code_request_then_offline_sales(2).await;

    start_answering(&app, vec![foreign_check()]).await;

    assert_blocked(&app, "SFN-1", "FOREIGN-ID").await;
}

/// SFN-0 → code request → SFN-1 (submitted AFTER the request) → offline tail. The tax
/// service's latest check is SFN-1; an old code request there is a divergence.
async fn code_request_then_submitted_then_offline_sales() -> (tempfile::TempDir, App, Vec<u8>) {
    let (dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell_online(&app, 1, "SFN-0").await;
    let request = request_codes(&app, 1).await;
    sell_online(&app, 2, "SFN-1").await;
    go_offline(&app).await;
    sell_offline(&app, 100).await;
    sell_offline(&app, 101).await;
    (dir, app, request)
}

/// Not the delivered tip, and ours: the answer is behind — deferred, not blocked.
#[tokio::test]
async fn a_code_request_followed_by_a_submitted_document_is_not_the_delivered_tip() {
    let (_dir, app, request) = code_request_then_submitted_then_offline_sales().await;

    start_answering(&app, vec![code_request_check(&request)]).await;

    assert_eq!(node_mode(app.db()).await, "OFFLINE");
    assert!(audits(app.db(), "TIP_GUARD_STALE_LEDGER").await.is_empty());
    assert!(audits(app.db(), "TIP_GUARD_OK").await.is_empty());
    let behind = audits(app.db(), "TIP_GUARD_DEFERRED_ANSWER_BEHIND").await;
    assert_eq!(behind.len(), 1, "{behind:?}");
    assert_eq!(behind[0].2["expected_server_fiscal_no"], "SFN-1");
    assert_eq!(behind[0].2["dps_last_chk_id"], CODE_REQUEST_ID);
}

#[tokio::test]
async fn the_submitted_document_after_a_code_request_matches_by_number_with_an_offline_tail() {
    let (_dir, app, _request) = code_request_then_submitted_then_offline_sales().await;

    start_answering(&app, vec![Ok(ack("SFN-1", vec![0xDE; 64]))]).await;

    assert_eq!(node_mode(app.db()).await, "OFFLINE");
    assert_guard_ok(&app, "SERVER_FISCAL_NO").await;
}

#[tokio::test]
async fn a_partly_drained_backlog_matches_by_number() {
    let (_dir, app, _request) = code_request_then_offline_sales(2).await;
    tax_service_answers_again(&app).await;
    // The drain: the opening document is accepted, then the tax service answers "busy".
    let stub = TaxServiceStub::new();
    stub.push_send(Ok(ack("SFN-BEGIN", vec![])));
    stub.push_send(Err(DpsError::Server {
        code: -3,
        message: "busy".into(),
    }));
    drain(&app, &stub).await;
    let begin_state: String = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND server_fiscal_no = ?",
    )
    .bind(FN)
    .bind("SFN-BEGIN")
    .fetch_one(app.db())
    .await
    .unwrap();
    assert!(
        ["SENT", "KVT1", "KVT2", "ACK"].contains(&begin_state.as_str()),
        "fixture: the first backlog document is submitted ({begin_state})"
    );
    let unsubmitted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
           AND offline_fiscal_no IS NOT NULL AND server_fiscal_no IS NULL",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(unsubmitted, 2, "fixture: the two sales are not submitted");
    // A failed send mid-drain holds the document for resolution and stops the register; the
    // start leaves a stopped register alone (no tip question asked).
    assert_eq!(
        node_mode(app.db()).await,
        "STOP_MODE",
        "fixture: the drain stopped"
    );
    let calls = start_answering(&app, vec![]).await;
    assert_eq!(calls, 0, "no lastChk at start on a stopped register");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");

    // The tip question itself, as the guard and the recheck ask it: the tax service's latest
    // check is the submitted opening document → our tip, by number.
    let expected = fiscal_documents::last_submitted_server_fiscal_no(app.db(), FN)
        .await
        .unwrap()
        .expect("a submitted tip");
    assert_eq!(expected, "SFN-BEGIN");
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-BEGIN", vec![0xDE; 64])));
    let raw = tax_answer::ask(&stub, &fn_sign()).await;
    let mut conn = app.db().acquire().await.unwrap();
    let reading = tax_answer::read_for(&mut conn, FN, &tax_answer::Subject::Tip, &raw)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        boot_phase::tip_consistency(reading, &raw, &expected),
        boot_phase::TipConsistency::Consistent {
            dps_last_chk_id: "SFN-BEGIN".into(),
            matched_by: boot_phase::TipMatchedBy::ServerFiscalNo,
        }
    );
    // And the delivered tip is the submitted opening document — where the rest chains from.
    let begin_hash: Vec<u8> = sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE server_fiscal_no = 'SFN-BEGIN'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(delivered(app.db()).await, Some(begin_hash.clone()));
    assert_ne!(active(app.db()).await, Some(begin_hash));
}

// ─── The projection itself ───

async fn delivered(pool: &SqlitePool) -> Option<Vec<u8>> {
    fiscal_documents::delivered_chain_tip_unsigned_xml_sha256(pool, FN)
        .await
        .unwrap()
}

async fn active(pool: &SqlitePool) -> Option<Vec<u8>> {
    fiscal_documents::active_chain_tip_unsigned_xml_sha256(pool, FN)
        .await
        .unwrap()
}

/// `sha256(eContent)` of a check as the register signed it.
fn content_hash(cms: &[u8]) -> Vec<u8> {
    let content = prro_crypto::cms::signed_data::extract_econtent(cms).expect("attached CMS");
    Sha256::digest(&content).to_vec()
}

#[tokio::test]
async fn with_no_offline_tail_the_delivered_tip_is_the_active_tip() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;

    // One online document.
    sell_online(&app, 1, "SFN-1").await;
    let doc_hash: Vec<u8> =
        sqlx::query_scalar("SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE lnd = 1")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(delivered(app.db()).await, Some(doc_hash.clone()));
    assert_eq!(active(app.db()).await, Some(doc_hash));

    // A code request after it.
    let first = request_codes(&app, 1).await;
    assert_eq!(delivered(app.db()).await, Some(content_hash(&first)));
    assert_eq!(active(app.db()).await, Some(content_hash(&first)));

    // Two code requests in a row.
    let second = request_codes(&app, 2).await;
    assert_ne!(content_hash(&first), content_hash(&second));
    assert_eq!(delivered(app.db()).await, Some(content_hash(&second)));
    assert_eq!(active(app.db()).await, Some(content_hash(&second)));
}

#[tokio::test]
async fn two_code_requests_then_offline_sales_the_second_request_is_the_delivered_tip() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell_online(&app, 1, "SFN-1").await;
    let first = request_codes(&app, 1).await;
    let second = request_codes(&app, 2).await;
    go_offline(&app).await;
    sell_offline(&app, 100).await;
    sell_offline(&app, 101).await;

    assert_eq!(delivered(app.db()).await, Some(content_hash(&second)));
    assert_ne!(active(app.db()).await, Some(content_hash(&second)));

    // The guard: the second request is our delivered tip; the first is not, but it is ours —
    // explained, never a reason to block.
    let ok = run_guard(&app, code_request_check(&second)).await;
    assert_eq!(ok, boot_phase::TipGuardOutcome::TipConsistent);
    let first_shown = run_guard(&app, code_request_check(&first)).await;
    assert_eq!(
        first_shown,
        boot_phase::TipGuardOutcome::DeferredOwnRequest {
            expected: "SFN-1".into(),
            observed: CODE_REQUEST_ID.into(),
        }
    );
    assert!(audits(app.db(), "TIP_GUARD_STALE_LEDGER").await.is_empty());
}

/// Code request → offline sales → the first offline document is not accepted
/// (`NotAcceptedOffline`): the held document is rewound away (`chain_superseded_at`), its
/// successors cancelled, the seed back to the request — written by hand as that completion
/// leaves it. Then a NEW code request: it is the delivered tip, not the rewound-away tail.
#[tokio::test]
async fn after_a_rewind_and_a_new_code_request_the_new_request_is_the_delivered_tip() {
    let (_dir, app, first) = code_request_then_offline_sales(1).await;
    let pool = app.db();
    let held_lnd: i64 = sqlx::query_scalar(
        "SELECT MIN(lnd) FROM fiscal_documents WHERE offline_fiscal_no IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION', \
            chain_superseded_at = '2026-12-09T13:00:00Z' WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(held_lnd)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'CANCELLED' WHERE fiscal_number = ? AND lnd > ?",
    )
    .bind(FN)
    .bind(held_lnd)
    .execute(pool)
    .await
    .unwrap();
    let rewound: [u8; 32] = content_hash(&first).try_into().unwrap();
    prro::db::repositories::node_state::seed_prevhash(pool, FN, &rewound)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET mode = 'ONLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(delivered(pool).await, Some(content_hash(&first)));
    assert_eq!(active(pool).await, Some(content_hash(&first)));

    let second = request_codes(&app, 2).await;

    assert_eq!(delivered(pool).await, Some(content_hash(&second)));
    assert_eq!(active(pool).await, Some(content_hash(&second)));
    let outcome = run_guard(&app, code_request_check(&second)).await;
    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
}

// ─── A granted code request bounds the tail from below ───
//
// The shape below — an issued-but-unsubmitted chain document — is written by hand: an online
// document whose `SENT` went to `REQUIRES_MANUAL_RECONCILIATION` keeping its
// `server_fiscal_no` (production: `boot_phase::cas_sent_to_manual_reconciliation_from_probe`,
// the boot / online-convergence `lastChk` mismatch). It is in the chain (`is_issued`: the
// online lane keys on `server_fiscal_no`) and not submitted (that state is outside the
// submitted cohort). Whether the tax service grants a code request while such a document rests
// is UNVERIFIED here; the stub grants it.

/// `SFN-1` accepted, then `SFN-2` accepted and moved by hand to manual reconciliation (keeps
/// its number). Returns the `unsigned_xml_sha256` of `SFN-1`'s document.
async fn ack_then_held_for_manual_reconciliation(app: &App) -> Vec<u8> {
    seed_online_register(app.db()).await;
    sell_online(app, 1, "SFN-1").await;
    sell_online(app, 2, "SFN-2").await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION' \
         WHERE fiscal_number = ? AND server_fiscal_no = 'SFN-2'",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE server_fiscal_no = 'SFN-1'",
    )
    .fetch_one(app.db())
    .await
    .unwrap()
}

#[tokio::test]
async fn without_a_code_request_an_unsubmitted_document_above_the_submitted_tip_is_the_tail() {
    let (_dir, app) = boot_app().await;
    let sfn1_hash = ack_then_held_for_manual_reconciliation(&app).await;

    // No witness: only the "nothing submitted at or after it" bound — the held document is
    // the tail, so the delivered tip is SFN-1 (as before the witness bound).
    assert_eq!(delivered(app.db()).await, Some(sfn1_hash.clone()));
    assert_ne!(active(app.db()).await, Some(sfn1_hash));
    let outcome = run_guard(&app, Ok(ack("SFN-1", vec![0xDE; 64]))).await;
    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
}

#[tokio::test]
async fn an_unsubmitted_document_below_a_granted_code_request_is_not_the_tail() {
    let (_dir, app) = boot_app().await;
    ack_then_held_for_manual_reconciliation(&app).await;
    let request = request_codes(&app, 1).await;

    assert_eq!(delivered(app.db()).await, Some(content_hash(&request)));
    assert_eq!(active(app.db()).await, Some(content_hash(&request)));
    let outcome = run_guard(&app, code_request_check(&request)).await;
    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

#[tokio::test]
async fn an_unsubmitted_document_below_a_code_request_then_offline_sales_the_request_is_delivered()
{
    let (_dir, app) = boot_app().await;
    ack_then_held_for_manual_reconciliation(&app).await;
    let request = request_codes(&app, 1).await;
    go_offline(&app).await;
    sell_offline(&app, 100).await;
    sell_offline(&app, 101).await;

    assert_eq!(delivered(app.db()).await, Some(content_hash(&request)));
    assert_ne!(active(app.db()).await, Some(content_hash(&request)));
    let outcome = run_guard(&app, code_request_check(&request)).await;
    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
    assert_eq!(node_mode(app.db()).await, "OFFLINE");
}

/// Two code requests with the held document BETWEEN them: the bound is the NEWEST request.
#[tokio::test]
async fn the_newest_code_request_bounds_the_tail() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell_online(&app, 1, "SFN-1").await;
    let first = request_codes(&app, 1).await;
    sell_online(&app, 2, "SFN-2").await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION' \
         WHERE fiscal_number = ? AND server_fiscal_no = 'SFN-2'",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let second = request_codes(&app, 2).await;

    assert_ne!(content_hash(&first), content_hash(&second));
    assert_eq!(delivered(app.db()).await, Some(content_hash(&second)));
    assert_eq!(active(app.db()).await, Some(content_hash(&second)));
    let outcome = run_guard(&app, code_request_check(&second)).await;
    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
}

// ─── Which tail documents count: the filter of the projection ───
//
// In a ledger the gateway writes, the first document after the delivered point always chains
// from that point, so skipping a non-chain row at the head of the tail and taking the next
// one give the same `previous_hash`. These ledgers are shaped by hand so that the two differ:
// the first tail document is reshaped, and the right answer is the `previous_hash` of the
// SECOND one. They pin each exclusion of the filter (found unpinned by the CI mutation gate).

/// SFN-1 accepted → a code request granted → offline: the tail is [session begin, sale 100,
/// sale 101]. The FIRST tail document is reshaped with `set`. Returns the request's content
/// hash and the `previous_hash` of the SECOND tail document.
async fn tail_with_its_first_document_reshaped(
    set: &str,
) -> (tempfile::TempDir, App, Vec<u8>, Vec<u8>) {
    let (dir, app, request) = code_request_then_offline_sales(2).await;
    let tail: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT lnd, previous_hash FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_fiscal_no IS NOT NULL ORDER BY lnd ASC",
    )
    .bind(FN)
    .fetch_all(app.db())
    .await
    .unwrap();
    assert!(
        tail.len() >= 2,
        "an offline tail of at least two documents: {tail:?}"
    );
    assert_eq!(
        tail[0].1,
        content_hash(&request),
        "as written, the tail starts from the request"
    );
    let moved = sqlx::query(&format!(
        "UPDATE fiscal_documents SET {set} WHERE fiscal_number = ? AND lnd = ?"
    ))
    .bind(FN)
    .bind(tail[0].0)
    .execute(app.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(moved, 1);
    let second = tail[1].1.clone();
    assert_ne!(second, content_hash(&request));
    (dir, app, content_hash(&request), second)
}

/// A document that was never issued (signed, not committed offline) is not in the chain.
#[tokio::test]
async fn a_never_issued_document_at_the_head_of_the_tail_is_not_its_start() {
    let (_dir, app, request_hash, second) =
        tail_with_its_first_document_reshaped("state = 'SIGNED'").await;
    assert_eq!(delivered(app.db()).await, Some(second));
    assert_ne!(delivered(app.db()).await, Some(request_hash));
}

/// A document superseded by a rewind is not in the chain, though it stays issued.
#[tokio::test]
async fn a_superseded_document_at_the_head_of_the_tail_is_not_its_start() {
    let (_dir, app, request_hash, second) = tail_with_its_first_document_reshaped(
        "state = 'REQUIRES_MANUAL_RECONCILIATION', \
         chain_superseded_at = '2026-12-09T00:00:00Z'",
    )
    .await;
    // The request, not the superseded document's own hash: the tax service holds no superseded one.
    assert_eq!(delivered(app.db()).await, Some(request_hash));
    assert_ne!(delivered(app.db()).await, Some(second));
}

/// The same ledger as a "not accepted — deliver the rest" ruling on the first document leaves it
/// until the tail is re-chained: a start finds the tax service's latest check — the code request —
/// to be the delivered tip and does not block the register.
#[tokio::test]
async fn a_ruled_out_head_with_the_rest_kept_does_not_block_the_register() {
    let (_dir, app, request) = code_request_then_offline_sales(2).await;
    let ruled_out = sqlx::query(
        "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION', \
                chain_superseded_at = '2026-12-09T00:00:00Z' \
         WHERE lnd = (SELECT MIN(lnd) FROM fiscal_documents WHERE state = 'OFFLINE_LOCAL_ACK')",
    )
    .execute(app.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(ruled_out, 1);

    let guard = run_guard(&app, code_request_check(&request)).await;

    assert!(
        !matches!(guard, boot_phase::TipGuardOutcome::Blocked { .. }),
        "{guard:?}"
    );
    assert_eq!(node_mode(app.db()).await, "OFFLINE");
    assert_guard_ok(&app, "CHAIN_TIP_CONTENT").await;
    assert_eq!(docs_in_state(app.db(), "OFFLINE_LOCAL_ACK").await, 2);
}

/// A cancelled document is not in the chain.
#[tokio::test]
async fn a_cancelled_document_at_the_head_of_the_tail_is_not_its_start() {
    let (_dir, app, request_hash, second) =
        tail_with_its_first_document_reshaped("state = 'CANCELLED'").await;
    assert_eq!(delivered(app.db()).await, Some(second));
    assert_ne!(delivered(app.db()).await, Some(request_hash));
}
