//! A tip-guard block lifts BY ITSELF on a restart when the tax service confirms our tip
//! (operator decision 2026-12-09: "whatever is simpler in operation").
//!
//! The blocks are put by the REAL writers (the boot tip guard, the `-11` send path); every
//! start is driven the way the supervisor drives it (`App::reconcile_pending_with`).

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
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::types::DbShiftId;
use prro::services::offline_sync::offline_code_replenish::OfflineCodeReplenishService;
use prro::services::reconciliation::{
    boot_phase, ReconcileGuard, ReconciliationRuntime, RuntimeView,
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
const CODE_REQUEST_ID: &str = "E5pXreje7gw";

// ─── A real ATTACHED CMS (public test cert, stubbed signature value) ───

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

struct TaxServiceStub {
    send_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    codes_q: Mutex<VecDeque<Result<OfflineCodesResponse, DpsError>>>,
    received_code_request: Mutex<Option<Vec<u8>>>,
    last_calls: AtomicUsize,
}

impl TaxServiceStub {
    fn new() -> Self {
        Self {
            send_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            codes_q: Mutex::new(VecDeque::new()),
            received_code_request: Mutex::new(None),
            last_calls: AtomicUsize::new(0),
        }
    }
    fn push_send(&self, r: Result<CheckAck, DpsError>) {
        self.send_q.lock().unwrap().push_back(r);
    }
    fn push_last(&self, r: Result<CheckAck, DpsError>) {
        self.last_q.lock().unwrap().push_back(r);
    }
    fn last_calls(&self) -> usize {
        self.last_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for TaxServiceStub {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send_q
            .lock()
            .unwrap()
            .pop_front()
            .expect("send_q empty")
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
        let next = self.last_q.lock().unwrap().pop_front();
        next.unwrap_or_else(|| Err(DpsError::Internal("lastChk not scripted".into())))
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("ping is not exercised here")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        unreachable!("status_rro is not exercised here")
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

fn foreign_check() -> Result<CheckAck, DpsError> {
    Ok(ack(
        "FOREIGN-ID",
        attached_cms(b"<RQ V=\"1\">SOMEONE ELSE'S CHECK</RQ>"),
    ))
}

// ─── The register ───

async fn boot_app(tip_guard_enabled: bool) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("start.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n\n\
             [backup]\ntip_guard_enabled = {tip_guard_enabled}\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    (dir, app)
}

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

/// One online SELL through the real write path; `send_answer` is the tax service's answer
/// to the send. Returns the document's state when the write path completed.
async fn sell(app: &App, n: i64, send_answer: Result<CheckAck, DpsError>) -> Option<DocState> {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SELL_PAYLOAD.as_bytes()).into();
    let idempotency_key = format!("idem-start-{n}");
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
            total_sum_kop: Some(15000),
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
        total_sum_kop: Some(15000),
    };
    let stub = TaxServiceStub::new();
    if let Ok(a) = &send_answer {
        stub.push_last(Ok(ack(&a.id, vec![0xDE; 64])));
    }
    stub.push_send(send_answer);
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    inline::run(
        app.db(),
        app.db_secure(),
        &stub,
        &signing_ctx(),
        &fn_sign(),
        &guard,
        &row,
        prro::services::time_budget::system_gate(),
    )
    .await
    .ok()
    .map(|o| o.document_state)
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

/// A start whose `lastChk` answers `answers` in order.
async fn start_answering(app: &App, answers: Vec<Result<CheckAck, DpsError>>) -> usize {
    let stub = TaxServiceStub::new();
    for a in answers {
        stub.push_last(a);
    }
    start(app, &stub).await;
    stub.last_calls()
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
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

/// A register trading online, with one ACK (`SFN-1`).
async fn register_with_one_ack(tip_guard_enabled: bool) -> (tempfile::TempDir, App) {
    let (dir, app) = boot_app(tip_guard_enabled).await;
    seed_online_register(app.db()).await;
    assert_eq!(
        sell(&app, 1, Ok(ack("SFN-1", vec![]))).await,
        Some(DocState::Ack)
    );
    (dir, app)
}

#[tokio::test]
async fn a_register_blocked_over_a_code_request_trades_again_after_a_restart() {
    let (_dir, app) = register_with_one_ack(true).await;
    // A real request for offline codes: seed + witness written by the service.
    let stub = TaxServiceStub::new();
    stub.codes_q
        .lock()
        .unwrap()
        .push_back(Ok(OfflineCodesResponse {
            codes: vec!["code-1".into(), "code-2".into()],
        }));
    let ctx = signing_ctx();
    OfflineCodeReplenishService::replenish_signed_by(
        &app,
        &stub,
        &ctx,
        FN,
        TN,
        1,
        2,
        prro::services::offline_sync::offline_code_replenish::RequestedBy::Operator,
    )
    .await
    .expect("the code request is accepted");
    let request = stub.received_code_request.lock().unwrap().clone().unwrap();

    // First start: the latest check is not ours → blocked by the real guard, with the MISMATCH
    // the binary before the fix wrote over every code request.
    start_answering(&app, vec![foreign_check()]).await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED");

    // Restart: the tax service answers with the code request (our chain tip by content) —
    // once for the recheck, once for the guard after the reconciliation.
    let calls = start_answering(
        &app,
        vec![
            Ok(ack(CODE_REQUEST_ID, request.clone())),
            Ok(ack(CODE_REQUEST_ID, request)),
        ],
    )
    .await;

    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(calls, 2, "the recheck, then the guard");
    let lifted = audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT").await;
    assert_eq!(lifted.len(), 1, "{lifted:?}");
    assert_eq!(lifted[0].1, "CRITICAL");
    assert_eq!(lifted[0].2["matched_by"], "CHAIN_TIP_CONTENT");
    assert_eq!(lifted[0].2["mode_after"], "ONLINE");
    assert_eq!(lifted[0].2["expected_server_fiscal_no"], "SFN-1");
    assert_eq!(lifted[0].2["dps_last_chk_id"], CODE_REQUEST_ID);
    let ok = audits(app.db(), "TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "{ok:?}");
    assert!(ok[0].0 > lifted[0].0, "the guard ran after the lift");
    assert_eq!(ok[0].2["matched_by"], "CHAIN_TIP_CONTENT");

    // And it trades.
    assert_eq!(
        sell(&app, 2, Ok(ack("SFN-2", vec![]))).await,
        Some(DocState::Ack),
        "a sale is accepted after the restart"
    );
}

#[tokio::test]
async fn a_real_divergence_stays_blocked_across_restarts() {
    let (_dir, app) = register_with_one_ack(true).await;
    start_answering(&app, vec![foreign_check()]).await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED");

    for restart in 1..=2usize {
        let calls = start_answering(&app, vec![foreign_check()]).await;
        assert_eq!(calls, 1, "the recheck only; the guard skips a blocked node");
        assert_eq!(node_mode(app.db()).await, "BLOCKED");
        let kept = audits(app.db(), "TIP_GUARD_BLOCK_KEPT_AT_BOOT").await;
        assert_eq!(kept.len(), restart, "one per restart: {kept:?}");
        assert_eq!(kept[restart - 1].1, "WARNING");
        assert_eq!(kept[restart - 1].2["dps_last_chk_id"], "FOREIGN-ID");
    }
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT")
        .await
        .is_empty());
}

#[tokio::test]
async fn a_register_blocked_for_another_reason_is_not_rechecked() {
    let (_dir, app) = register_with_one_ack(true).await;
    sell(
        &app,
        2,
        Err(DpsError::Server {
            code: -11,
            message: "ERROR_OFFLINE_168".into(),
        }),
    )
    .await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED", "fixture: -11 blocks");

    let calls = start_answering(&app, vec![]).await;

    assert_eq!(calls, 0, "no lastChk at start");
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_KEPT_AT_BOOT")
        .await
        .is_empty());
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT")
        .await
        .is_empty());
}

#[tokio::test]
async fn a_register_seeded_blocked_without_a_cause_is_not_rechecked() {
    let (_dir, app) = register_with_one_ack(true).await;
    sqlx::query("UPDATE node_state SET mode = 'BLOCKED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();

    let calls = start_answering(&app, vec![]).await;

    assert_eq!(calls, 0);
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_KEPT_AT_BOOT")
        .await
        .is_empty());
}

#[tokio::test]
async fn an_unreachable_tax_service_leaves_the_block_and_the_start_succeeds() {
    let (_dir, app) = register_with_one_ack(true).await;
    start_answering(&app, vec![foreign_check()]).await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED");

    // `start_answering` panics if the start fails.
    let calls = start_answering(
        &app,
        vec![Err(DpsError::Transport("connection refused".into()))],
    )
    .await;

    assert_eq!(calls, 1);
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_KEPT_AT_BOOT")
        .await
        .is_empty());
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT")
        .await
        .is_empty());
}

/// The start's recheck is told our OLDER document: the answer is behind, the block stays without a
/// "kept" row; the next start, told the truth, lifts it.
#[tokio::test]
async fn an_answer_that_is_behind_leaves_the_block_for_the_next_start() {
    let (_dir, app) = register_with_one_ack(true).await;
    assert_eq!(
        sell(&app, 2, Ok(ack("SFN-2", vec![]))).await,
        Some(DocState::Ack)
    );
    start_answering(&app, vec![foreign_check()]).await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED");

    let calls = start_answering(&app, vec![Ok(ack("SFN-1", vec![]))]).await;

    assert_eq!(calls, 1, "the recheck only; the guard skips a blocked node");
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_KEPT_AT_BOOT")
        .await
        .is_empty());
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT")
        .await
        .is_empty());

    start_answering(
        &app,
        vec![Ok(ack("SFN-2", vec![])), Ok(ack("SFN-2", vec![]))],
    )
    .await;
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

/// The start's recheck is told "no document of this register", in either shape, or something that
/// cannot be opened: nothing is settled, the block stays without a "kept" row; the next start, told
/// the truth, lifts it.
#[tokio::test]
async fn an_empty_or_unopenable_answer_leaves_the_block_for_the_next_start() {
    for answer in [
        Ok(ack("", vec![])),
        Err(DpsError::NotFound),
        Ok(ack(CODE_REQUEST_ID, b"not a CMS".to_vec())),
    ] {
        let what = format!("{answer:?}");
        let (_dir, app) = register_with_one_ack(true).await;
        start_answering(&app, vec![foreign_check()]).await;
        assert_eq!(node_mode(app.db()).await, "BLOCKED");

        let calls = start_answering(&app, vec![answer]).await;

        assert_eq!(calls, 1, "{what}: the recheck only");
        assert_eq!(node_mode(app.db()).await, "BLOCKED", "{what}");
        for event in [
            "TIP_GUARD_BLOCK_KEPT_AT_BOOT",
            "TIP_GUARD_BLOCK_LIFTED_AT_BOOT",
        ] {
            assert!(audits(app.db(), event).await.is_empty(), "{what}: {event}");
        }

        start_answering(
            &app,
            vec![Ok(ack("SFN-1", vec![])), Ok(ack("SFN-1", vec![]))],
        )
        .await;
        assert_eq!(node_mode(app.db()).await, "ONLINE", "{what}");
    }
}

#[tokio::test]
async fn with_the_guard_switched_off_nothing_is_rechecked() {
    let (_dir, app) = register_with_one_ack(false).await;
    // Blocked by the real guard (called with the switch on), then started with it off.
    let stub = TaxServiceStub::new();
    stub.push_last(foreign_check());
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
    .unwrap();
    assert_eq!(node_mode(app.db()).await, "BLOCKED");

    let calls = start_answering(&app, vec![Ok(ack("SFN-1", vec![]))]).await;

    assert_eq!(calls, 0, "zero wire with the switch off");
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT")
        .await
        .is_empty());
}

#[tokio::test]
async fn with_an_open_offline_session_the_lift_goes_through_the_drain() {
    let (_dir, app) = register_with_one_ack(true).await;
    start_answering(&app, vec![foreign_check()]).await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', '2026-12-09T10:00:00Z')",
    )
    .bind(&[0x5Au8; 16][..])
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    start_answering(
        &app,
        vec![Ok(ack("SFN-1", vec![])), Ok(ack("SFN-1", vec![]))],
    )
    .await;

    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE");
    let lifted = audits(app.db(), "TIP_GUARD_BLOCK_LIFTED_AT_BOOT").await;
    assert_eq!(lifted.len(), 1, "{lifted:?}");
    assert_eq!(lifted[0].2["mode_after"], "GOING_ONLINE");
    assert_eq!(lifted[0].2["matched_by"], "SERVER_FISCAL_NO");
}
