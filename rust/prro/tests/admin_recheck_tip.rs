//! `prro admin recheck-tip` — lift a tip-guard block when the tax service confirms our tip.
//!
//! The core (`prro::admin::recheck_tip`) is driven with a stub tax service; the blocks are
//! put by the REAL writers (the boot tip guard, the `-11` send path), never by hand.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::admin::{self, AdminError, RecheckTipOutcome};
use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DocumentId, RequestId, ShiftId};
use prro::db::repositories::delivery_reservation::{self, NewReservation};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::tx::with_immediate;
use prro::db::types::DbShiftId;
use prro::services::reconciliation::{boot_phase, ReconcileGuard, RuntimeView};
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
const CASHIER: &str = "test-cashier";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const REQUEST_XML: &str = "<RQ V=\"1\"><C T=\"112\">TEST CODE REQUEST</C></RQ>";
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
    last_calls: AtomicUsize,
    /// Run during the `lastChk` call: what another writer does to `node_state.mode`
    /// while the command waits on the tax service.
    during_last_chk: Mutex<Option<(SqlitePool, &'static str)>>,
}

impl TaxServiceStub {
    fn new() -> Self {
        Self {
            send_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            last_calls: AtomicUsize::new(0),
            during_last_chk: Mutex::new(None),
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
        let during = self.during_last_chk.lock().unwrap().take();
        if let Some((pool, mode)) = during {
            sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
                .bind(mode)
                .bind(FN)
                .execute(&pool)
                .await
                .unwrap();
        }
        self.last_q
            .lock()
            .unwrap()
            .pop_front()
            .expect("last_q empty")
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

// ─── The ledger ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("recheck.db")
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

async fn seed_online_register(pool: &SqlitePool) {
    fn_repo::insert(
        pool,
        &NewFnConfig {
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

/// One online SELL through the real write path, the tax service answering `send` with
/// `send_answer` (an id → ACK under that `server_fiscal_no`; an error → its routing).
async fn sell(app: &App, n: i64, send_answer: Result<CheckAck, DpsError>) {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SELL_PAYLOAD.as_bytes()).into();
    let idempotency_key = format!("idem-recheck-{n}");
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
            business_ts: Some("2026-12-08T12:00:00Z".into()),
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
        received_at: "2026-12-08T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-08T12:00:00Z".into()),
        total_sum_kop: Some(15000),
    };
    let stub = TaxServiceStub::new();
    if let Ok(a) = &send_answer {
        stub.push_last(Ok(ack(&a.id, vec![0xDE; 64])));
    }
    stub.push_send(send_answer);
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    let _ = inline::run(
        app.db(),
        app.db_secure(),
        &stub,
        &signing_ctx(),
        &fn_sign(),
        &guard,
        &row,
        prro::services::time_budget::system_gate(),
    )
    .await;
}

/// The chain seed + witness an accepted code request leaves behind.
async fn seed_code_request_witness(pool: &SqlitePool) {
    let seed: [u8; 32] = Sha256::digest(REQUEST_XML.as_bytes()).into();
    let next_lnd: i64 =
        sqlx::query_scalar("SELECT next_lnd FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         VALUES (?, ?, ?, 'T112')",
    )
    .bind(FN)
    .bind(next_lnd)
    .bind(&seed[..])
    .execute(pool)
    .await
    .unwrap();
    prro::db::repositories::node_state::seed_prevhash(pool, FN, &seed)
        .await
        .unwrap();
}

/// The REAL boot tip guard blocks the register, `lastChk` answering `answer`.
async fn tip_guard_blocks(app: &App, answer: Result<CheckAck, DpsError>) {
    let stub = TaxServiceStub::new();
    stub.push_last(answer);
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: &stub,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    let outcome = boot_phase::run_boot_tip_guard(
        &ReconcileGuard::for_integration_test_only(),
        app.db(),
        FN,
        &view,
        true,
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, boot_phase::TipGuardOutcome::Blocked { .. }),
        "fixture: the tip guard must block, got {outcome:?}"
    );
}

/// A check somebody else issued.
fn foreign_check() -> Result<CheckAck, DpsError> {
    Ok(ack(
        "FOREIGN-ID",
        attached_cms(b"<RQ V=\"1\">SOMEONE ELSE'S CHECK</RQ>"),
    ))
}

/// A register with one ACK (`SFN-1`) that the tip guard blocked on a MISMATCH.
async fn blocked_by_tip_mismatch(with_code_request: bool) -> (tempfile::TempDir, App) {
    let (dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell(&app, 1, Ok(ack("SFN-1", vec![]))).await;
    if with_code_request {
        seed_code_request_witness(app.db()).await;
    }
    tip_guard_blocks(&app, foreign_check()).await;
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    (dir, app)
}

async fn recheck(app: &App, stub: &TaxServiceStub) -> Result<RecheckTipOutcome, AdminError> {
    admin::recheck_tip(app.db(), FN, stub, &fn_sign()).await
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(severity, event_payload_json)` of every audit row of `event_type`, oldest first.
async fn audits(pool: &SqlitePool, event_type: &str) -> Vec<(String, serde_json::Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT severity, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(s, p)| (s, serde_json::from_str(&p).unwrap()))
        .collect()
}

fn lifted(matched_by: &'static str, mode_after: &'static str, id: &str) -> RecheckTipOutcome {
    RecheckTipOutcome::Lifted {
        fiscal_number: FN.into(),
        expected_server_fiscal_no: "SFN-1".into(),
        dps_last_chk_id: id.into(),
        matched_by,
        mode_after,
    }
}

// ─── Lifted ───

#[tokio::test]
async fn lifted_when_the_latest_check_is_our_code_request() {
    let (_dir, app) = blocked_by_tip_mismatch(true).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack(
        CODE_REQUEST_ID,
        attached_cms(REQUEST_XML.as_bytes()),
    )));

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");

    assert_eq!(
        outcome,
        lifted("CHAIN_TIP_CONTENT", "ONLINE", CODE_REQUEST_ID)
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(stub.last_calls(), 1);
    let rows = audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "CRITICAL");
    assert_eq!(rows[0].1["matched_by"], "CHAIN_TIP_CONTENT");
    assert_eq!(rows[0].1["mode_after"], "ONLINE");
    assert_eq!(rows[0].1["expected_server_fiscal_no"], "SFN-1");
    assert_eq!(rows[0].1["dps_last_chk_id"], CODE_REQUEST_ID);
}

#[tokio::test]
async fn lifted_when_the_latest_check_matches_by_number() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");

    assert_eq!(outcome, lifted("SERVER_FISCAL_NO", "ONLINE", "SFN-1"));
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(
        audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await[0].1["matched_by"],
        "SERVER_FISCAL_NO"
    );
}

#[tokio::test]
async fn lifted_to_going_online_when_an_offline_session_is_open() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', '2026-12-08T10:00:00Z')",
    )
    .bind(&[0x5Au8; 16][..])
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");

    assert_eq!(outcome, lifted("SERVER_FISCAL_NO", "GOING_ONLINE", "SFN-1"));
    assert_eq!(
        node_mode(app.db()).await,
        "GOING_ONLINE",
        "the drain finishes the offline session"
    );
    assert_eq!(
        audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await[0].1["mode_after"],
        "GOING_ONLINE"
    );
}

// ─── Kept ───

#[tokio::test]
async fn kept_when_the_latest_check_is_foreign() {
    let (_dir, app) = blocked_by_tip_mismatch(true).await;
    let stub = TaxServiceStub::new();
    stub.push_last(foreign_check());

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");

    assert_eq!(
        outcome,
        RecheckTipOutcome::Kept {
            fiscal_number: FN.into(),
            expected_server_fiscal_no: "SFN-1".into(),
            dps_last_chk_id: "FOREIGN-ID".into(),
        }
    );
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    let kept = audits(app.db(), "ADMIN_TIP_BLOCK_KEPT").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, "WARNING");
    assert_eq!(kept[0].1["dps_last_chk_id"], "FOREIGN-ID");
    assert_eq!(kept[0].1["expected_server_fiscal_no"], "SFN-1");
    assert!(audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await.is_empty());
}

// ─── Refused ───

#[tokio::test]
async fn refused_without_a_wire_call_when_the_register_is_not_blocked() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell(&app, 1, Ok(ack("SFN-1", vec![]))).await;
    let stub = TaxServiceStub::new();

    let err = recheck(&app, &stub).await.unwrap_err();

    assert!(matches!(err, AdminError::NotBlocked { .. }), "{err:?}");
    assert_eq!(stub.last_calls(), 0);
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

/// The newest block is the `-11` send path's (the REAL writer), written after an older
/// tip-guard MISMATCH block of the same register: refused, no wire call. Attributing the
/// `-11` event to the register goes through its document — were it missed, the older tip
/// block would be taken as the cause and the tax service would be asked.
#[tokio::test]
async fn refused_without_a_wire_call_when_the_newest_block_is_another_cause() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    // Unblocked since (by hand here), then the tax service answers `-11`.
    sqlx::query("UPDATE node_state SET mode = 'ONLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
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
    assert_eq!(audits(app.db(), "STAGE_SEND_NODE_BLOCKED").await.len(), 1);

    let stub = TaxServiceStub::new();
    let err = recheck(&app, &stub).await.unwrap_err();

    match &err {
        AdminError::BlockNotFromTipMismatch { cause, .. } => {
            assert_eq!(cause, "STAGE_SEND_NODE_BLOCKED")
        }
        other => panic!("expected BlockNotFromTipMismatch, got {other:?}"),
    }
    assert_eq!(stub.last_calls(), 0, "no tax-service call");
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
}

/// The guard of an earlier version blocked on "no document of this register" (today it defers);
/// that block's row is written by hand, as it wrote it.
#[tokio::test]
async fn refused_without_a_wire_call_when_the_tip_guard_blocked_on_not_found() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell(&app, 1, Ok(ack("SFN-1", vec![]))).await;
    sqlx::query("UPDATE node_state SET mode = 'BLOCKED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    hand_audit(
        app.db(),
        "node_state",
        FN,
        "TIP_GUARD_STALE_LEDGER",
        r#"{"divergence":"NOT_FOUND","expected_server_fiscal_no":"SFN-1"}"#,
    )
    .await;

    let stub = TaxServiceStub::new();
    let err = recheck(&app, &stub).await.unwrap_err();

    match &err {
        AdminError::BlockNotFromTipMismatch { cause, .. } => {
            assert_eq!(cause, "TIP_GUARD_STALE_LEDGER (NOT_FOUND)")
        }
        other => panic!("expected BlockNotFromTipMismatch, got {other:?}"),
    }
    assert_eq!(stub.last_calls(), 0);
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
}

#[tokio::test]
async fn refused_with_a_pending_apply_reservation() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    let pool = app.db();
    let doc = [0x33u8; 16];
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical) \
         VALUES (?, ?, ?, 5, 'SELL', 'SENDING', 'b1', 't1', 'ONLINE', \
            '2026-07-17T12:34:56Z', '{}', ?)",
    )
    .bind(&doc[..])
    .bind(&[0xCCu8; 16][..])
    .bind(FN)
    .bind(&[0u8; 32][..])
    .execute(pool)
    .await
    .unwrap();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::insert(
                tx,
                NewReservation {
                    reservation_id: [0x44; 16],
                    document_id: DocumentId::from_bytes(doc),
                    fiscal_number: FN.to_string(),
                    dps_protocol_id: "FSCO_ZZD".to_string(),
                    protocol_contract_version: 1,
                    capability_profile_version: None,
                    endpoint_config_revision: None,
                    envelope_hash: [0xAB; 32],
                },
            )
            .await
            .map_err(Into::into)
        })
    })
    .await
    .unwrap();
    for sql in [
        "UPDATE delivery_reservation SET state='CALL_STARTED', \
         call_started_at='2026-07-17T00:00:00Z', authorized_generation=1 WHERE reservation_id=?",
        "UPDATE delivery_reservation SET state = 'OUTCOME_OBSERVED', \
         submission_certainty = 'SUBMITTED', response_provenance = 'PARSED_DPS_ENVELOPE', \
         apply_state = 'PENDING_APPLY', node_effect = 'NoNodeEffect', evidence_kind = 'Accepted', \
         evidence_text = 'SFN-X', remote_correlation_id = 'SFN-X' WHERE reservation_id = ?",
    ] {
        sqlx::query(sql)
            .bind(&[0x44u8; 16][..])
            .execute(pool)
            .await
            .unwrap();
    }

    let stub = TaxServiceStub::new();
    let err = recheck(&app, &stub).await.unwrap_err();

    assert!(
        matches!(err, AdminError::PendingResolutionRequired { .. }),
        "{err:?}"
    );
    assert_eq!(stub.last_calls(), 0);
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
}

#[tokio::test]
async fn a_transport_failure_leaves_the_register_blocked() {
    let (_dir, app) = blocked_by_tip_mismatch(true).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Err(DpsError::Transport("connection reset".into())));

    let err = recheck(&app, &stub).await.unwrap_err();

    assert!(
        matches!(err, AdminError::TipRecheckUnavailable { .. }),
        "{err:?}"
    );
    assert_ne!(err.exit_code(), 0);
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await.is_empty());
    assert!(audits(app.db(), "ADMIN_TIP_BLOCK_KEPT").await.is_empty());
}

/// The tax service names our OLDER document: its answer is behind — neither a lift nor a kept
/// block, "ask later"; the true answer then lifts it as ever.
#[tokio::test]
async fn an_answer_that_is_behind_leaves_the_register_blocked_until_the_true_one() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    sell(&app, 1, Ok(ack("SFN-1", vec![]))).await;
    sell(&app, 2, Ok(ack("SFN-2", vec![]))).await;
    tip_guard_blocks(&app, foreign_check()).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));
    stub.push_last(Ok(ack("SFN-2", vec![])));

    let err = recheck(&app, &stub).await.unwrap_err();

    match &err {
        AdminError::TipRecheckUnavailable { reason, .. } => assert_eq!(
            reason,
            prro::services::reconciliation::tip_block::REASON_ANSWER_BEHIND
        ),
        other => panic!("expected TipRecheckUnavailable, got {other:?}"),
    }
    assert_eq!(err.exit_code(), 75);
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    assert!(audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await.is_empty());
    assert!(audits(app.db(), "ADMIN_TIP_BLOCK_KEPT").await.is_empty());

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");
    assert!(
        matches!(outcome, RecheckTipOutcome::Lifted { .. }),
        "{outcome:?}"
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

/// Asserts that `answer` settled nothing: refused as "ask later" for `reason`, no row, still blocked.
async fn assert_settles_nothing(app: &App, answer: Result<CheckAck, DpsError>, reason: &str) {
    let what = format!("{answer:?}");
    let stub = TaxServiceStub::new();
    stub.push_last(answer);

    let err = recheck(app, &stub).await.unwrap_err();

    match &err {
        AdminError::TipRecheckUnavailable { reason: said, .. } => {
            assert!(said.contains(reason), "{what}: {said}")
        }
        other => panic!("{what}: expected TipRecheckUnavailable, got {other:?}"),
    }
    assert_eq!(err.exit_code(), 75, "{what}");
    assert_eq!(node_mode(app.db()).await, "BLOCKED", "{what}");
    for event in ["ADMIN_TIP_BLOCK_LIFTED", "ADMIN_TIP_BLOCK_KEPT"] {
        assert!(audits(app.db(), event).await.is_empty(), "{what}: {event}");
    }
}

/// "No document of this register", in either shape, contradicts a ledger the tax service numbered
/// itself: it neither lifts the block nor confirms it.
#[tokio::test]
async fn an_empty_answer_neither_lifts_the_block_nor_confirms_it() {
    use prro::services::reconciliation::tip_block::REASON_EMPTY_ANSWER;
    for answer in [Ok(ack("", vec![])), Err(DpsError::NotFound)] {
        let (_dir, app) = blocked_by_tip_mismatch(false).await;
        assert_settles_nothing(&app, answer, REASON_EMPTY_ANSWER).await;
    }
}

/// The tax service names a code request of ours it granted, and our chain has moved past it (here: a
/// later seed witness): the answer is behind. Unlike an outstanding request, nothing is left for the
/// drain to settle — the block is neither lifted nor confirmed.
#[tokio::test]
async fn a_granted_code_request_that_is_not_our_tip_neither_lifts_the_block_nor_confirms_it() {
    use prro::services::reconciliation::tip_block::REASON_ANSWER_BEHIND;
    let (_dir, app) = blocked_by_tip_mismatch(true).await;
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         SELECT fiscal_number, next_lnd, ?, 'MAC_RESEED' FROM node_state",
    )
    .bind(&[0x5Eu8; 32][..])
    .execute(app.db())
    .await
    .unwrap();

    let answer = Ok(ack(CODE_REQUEST_ID, attached_cms(REQUEST_XML.as_bytes())));
    assert_settles_nothing(&app, answer, REASON_ANSWER_BEHIND).await;
}

/// The tax service names a document of ours below a later seed witness. One we know it took: the
/// answer is behind, the block is neither lifted nor confirmed. One we hold undelivered — never
/// sent, or its send's answer lost: the tax service holds more than our ledger knows, the block is
/// kept.
#[tokio::test]
async fn an_undelivered_document_of_ours_keeps_the_block_and_a_taken_one_settles_nothing() {
    use prro::services::reconciliation::tip_block::REASON_ANSWER_BEHIND;
    const UNDELIVERED: &[u8] = b"<RQ V=\"1\">UNDELIVERED</RQ>";
    for state in ["OFFLINE_LOCAL_ACK", "SENDING"] {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        sell(&app, 1, Ok(ack("SFN-1", vec![]))).await;
        sell(&app, 2, Ok(ack("SFN-2", vec![]))).await;
        let hash: [u8; 32] = Sha256::digest(UNDELIVERED).into();
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical, unsigned_xml_sha256, offline_fiscal_no) \
             VALUES (?1, ?1, ?2, 3, 'SELL', ?3, 'b', 't', 'OFFLINE', '2026-12-08T12:00:00Z', \
                '{}', ?4, ?4, 1)",
        )
        .bind(&[0x33u8; 16][..])
        .bind(FN)
        .bind(state)
        .bind(&hash[..])
        .execute(app.db())
        .await
        .unwrap();
        sqlx::query("UPDATE node_state SET next_lnd = 4 WHERE fiscal_number = ?")
            .bind(FN)
            .execute(app.db())
            .await
            .unwrap();
        seed_code_request_witness(app.db()).await;
        tip_guard_blocks(&app, foreign_check()).await;

        assert_settles_nothing(&app, Ok(ack("SFN-1", vec![])), REASON_ANSWER_BEHIND).await;

        let stub = TaxServiceStub::new();
        stub.push_last(Ok(ack("SFN-3", attached_cms(UNDELIVERED))));
        let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");
        assert_eq!(
            outcome,
            RecheckTipOutcome::Kept {
                fiscal_number: FN.into(),
                expected_server_fiscal_no: "SFN-2".into(),
                dps_last_chk_id: "SFN-3".into(),
            },
            "{state}"
        );
        assert_eq!(node_mode(app.db()).await, "BLOCKED", "{state}");
        let kept = audits(app.db(), "ADMIN_TIP_BLOCK_KEPT").await;
        assert_eq!(kept.len(), 1, "{state}: {kept:?}");
        assert_eq!(kept[0].1["answer"], "own_later", "{state}: {kept:?}");
    }
}

/// A check that cannot be opened, under an id we do not know: the tax service was not understood.
#[tokio::test]
async fn an_unopenable_check_under_an_unknown_id_neither_lifts_the_block_nor_confirms_it() {
    let (_dir, app) = blocked_by_tip_mismatch(true).await;
    let answer = Ok(ack(CODE_REQUEST_ID, b"not a CMS".to_vec()));
    assert_settles_nothing(&app, answer, "cannot be opened").await;
}

/// `SFN-1` accepted, then `SFN-2` accepted and put by hand into manual reconciliation; `ruled_out`:
/// with a "not accepted" ruling.
async fn put_the_second_document_aside(app: &App, ruled_out: bool) {
    seed_online_register(app.db()).await;
    sell(app, 1, Ok(ack("SFN-1", vec![]))).await;
    sell(app, 2, Ok(ack("SFN-2", vec![]))).await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION', \
            chain_superseded_at = ? WHERE server_fiscal_no = 'SFN-2'",
    )
    .bind(ruled_out.then_some("2026-12-08T13:00:00Z"))
    .execute(app.db())
    .await
    .unwrap();
}

/// The tax service names a document of ours that waits for a person: that person's recheck of the
/// document settles it, not this one.
#[tokio::test]
async fn an_answer_naming_an_undecided_document_neither_lifts_the_block_nor_confirms_it() {
    use prro::services::reconciliation::tip_block::REASON_UNDECIDED_DOCUMENT;
    let (_dir, app) = boot_app().await;
    put_the_second_document_aside(&app, false).await;
    tip_guard_blocks(&app, foreign_check()).await;

    assert_settles_nothing(&app, Ok(ack("SFN-2", vec![])), REASON_UNDECIDED_DOCUMENT).await;
}

/// A register blocked because the tax service holds a document a person ruled "not accepted"
/// (`RULED_OUT_DOCUMENT_TAKEN`): asked again it stays blocked while the answer names that document,
/// and is lifted once the answer is our tip.
#[tokio::test]
async fn a_block_on_a_ruled_out_document_is_rechecked_like_a_mismatch() {
    let (_dir, app) = boot_app().await;
    put_the_second_document_aside(&app, true).await;
    tip_guard_blocks(&app, Ok(ack("SFN-2", vec![]))).await;
    let blocked = audits(app.db(), "TIP_GUARD_STALE_LEDGER").await;
    assert_eq!(blocked[0].1["divergence"], "RULED_OUT_DOCUMENT_TAKEN");
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-2", vec![])));
    stub.push_last(Ok(ack("SFN-1", vec![])));

    let still = recheck(&app, &stub).await.expect("recheck-tip runs");
    assert_eq!(
        still,
        RecheckTipOutcome::Kept {
            fiscal_number: FN.into(),
            expected_server_fiscal_no: "SFN-1".into(),
            dps_last_chk_id: "SFN-2".into(),
        }
    );
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    let kept = audits(app.db(), "ADMIN_TIP_BLOCK_KEPT").await;
    assert_eq!(kept[0].1["answer"], "own_ruled_out");

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");
    assert_eq!(outcome, lifted("SERVER_FISCAL_NO", "ONLINE", "SFN-1"));
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

/// No document waits for the answer when the tip is asked about: a ruled-out document it names is in
/// the rows of the guard and of the recheck, not in the row of a document that waits.
#[tokio::test]
async fn a_ruled_out_document_named_to_the_tip_has_no_row_of_a_waiting_document() {
    let (_dir, app) = boot_app().await;
    put_the_second_document_aside(&app, true).await;
    tip_guard_blocks(&app, Ok(ack("SFN-2", vec![]))).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-2", vec![])));
    recheck(&app, &stub).await.expect("recheck-tip runs");

    let kept = audits(app.db(), "ADMIN_TIP_BLOCK_KEPT").await;
    assert_eq!(kept[0].1["answer"], "own_ruled_out", "{kept:?}");
    let waiting = audits(app.db(), "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT").await;
    assert!(waiting.is_empty(), "{waiting:?}");
}

/// The same for a document of ours that waits for a person.
#[tokio::test]
async fn an_undecided_document_named_to_the_tip_has_no_row_of_a_waiting_document() {
    use prro::services::reconciliation::tip_block::REASON_UNDECIDED_DOCUMENT;
    let (_dir, app) = boot_app().await;
    put_the_second_document_aside(&app, false).await;
    tip_guard_blocks(&app, foreign_check()).await;
    assert_settles_nothing(&app, Ok(ack("SFN-2", vec![])), REASON_UNDECIDED_DOCUMENT).await;

    let waiting = audits(app.db(), "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT").await;
    assert!(waiting.is_empty(), "{waiting:?}");
}

#[tokio::test]
async fn a_second_run_after_a_lift_is_refused() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));
    recheck(&app, &stub).await.expect("first run lifts");

    let err = recheck(&app, &stub).await.unwrap_err();

    assert!(matches!(err, AdminError::NotBlocked { .. }), "{err:?}");
    assert_eq!(stub.last_calls(), 1, "the second run asks nobody");
    assert_eq!(audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await.len(), 1);
}

/// Another writer moves the register out of `BLOCKED` while the command waits on the tax
/// service: the lift must not overwrite it.
#[tokio::test]
async fn a_register_that_leaves_blocked_during_the_recheck_is_not_touched() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));
    *stub.during_last_chk.lock().unwrap() = Some((app.db().clone(), "STOP_MODE"));

    let err = recheck(&app, &stub).await.unwrap_err();

    assert!(matches!(err, AdminError::Infrastructure(_)), "{err:?}");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    assert!(audits(app.db(), "ADMIN_TIP_BLOCK_LIFTED").await.is_empty());
}

// ─── The list of block causes stays complete ───

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every writer of `node_state.mode = 'BLOCKED'` in the gateway's source, counted per file:
/// calls of `set_mode_blocked_tx(` and SQL that sets the mode to `'BLOCKED'`. A new writer
/// fails this test until its audit event is added to `admin::BLOCK_CAUSE_EVENTS` (and the
/// counts below are updated) — `recheck-tip` decides a block's cause from that list.
#[test]
fn every_writer_of_blocked_has_its_cause_listed() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    let mut calls: Vec<(String, usize)> = Vec::new();
    let mut sql: Vec<(String, usize)> = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let name = file
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let code_lines = text.lines().filter(|l| !l.trim_start().starts_with("//"));
        let (mut c, mut s) = (0, 0);
        for line in code_lines {
            if line.contains("set_mode_blocked_tx(") && !line.contains("fn set_mode_blocked_tx(") {
                c += 1;
            }
            let squashed: String = line
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect::<String>()
                .to_uppercase();
            if squashed.contains("SETMODE='BLOCKED'") {
                s += 1;
            }
        }
        if c > 0 {
            calls.push((name.clone(), c));
        }
        if s > 0 {
            sql.push((name, s));
        }
    }
    calls.sort();
    sql.sort();
    assert_eq!(
        calls,
        vec![
            // block_on_stale_tip (TIP_GUARD_STALE_LEDGER) + NC-03
            // (BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED).
            ("services/reconciliation/boot_phase.rs".to_string(), 2),
            // `-11`: record_outcome + apply_outcome (STAGE_SEND_NODE_BLOCKED).
            ("db/repositories/delivery_reservation.rs".to_string(), 2),
            // The tax service said "not registered" (REGISTRATION_NOT_CONFIRMED).
            ("services/registration_check.rs".to_string(), 1),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>(),
        "a writer of BLOCKED appeared or moved: add its audit event to \
         admin::BLOCK_CAUSE_EVENTS, then update this list"
    );
    assert_eq!(
        sql,
        vec![("db/repositories/node_state.rs".to_string(), 1)],
        "SQL setting mode = 'BLOCKED' outside set_mode_blocked_tx: add its audit event to \
         admin::BLOCK_CAUSE_EVENTS, then update this list"
    );
    assert_eq!(
        admin::BLOCK_CAUSE_EVENTS,
        [
            "TIP_GUARD_STALE_LEDGER",
            "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED",
            "STAGE_SEND_NODE_BLOCKED",
            "REGISTRATION_NOT_CONFIRMED",
        ]
    );
}

// ─── Whose block is it: the cause is THIS register's newest block event ───

const OTHER_FN: &str = "4000000002";

/// An audit row written by hand — used ONLY for rows of ANOTHER register, for the block an earlier
/// version of the guard wrote, and, in one test below, for a row of a type no writer pairs with
/// that payload.
async fn hand_audit(
    pool: &SqlitePool,
    entity_type: &str,
    entity_id: &str,
    event: &str,
    payload: &str,
) {
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         VALUES (?, ?, ?, 'CRITICAL', ?)",
    )
    .bind(entity_type)
    .bind(entity_id)
    .bind(event)
    .bind(payload)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn another_registers_newer_block_does_not_count_for_this_one() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    // Another register's blocks, newer than ours (hand-written: other register only).
    hand_audit(
        app.db(),
        "node_state",
        OTHER_FN,
        "TIP_GUARD_STALE_LEDGER",
        r#"{"divergence":"NOT_FOUND"}"#,
    )
    .await;
    hand_audit(
        app.db(),
        "node_state",
        OTHER_FN,
        "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED",
        "{}",
    )
    .await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");

    assert_eq!(outcome, lifted("SERVER_FISCAL_NO", "ONLINE", "SFN-1"));
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

#[tokio::test]
async fn another_registers_newer_send_block_does_not_count_for_this_one() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    // The other register and one of ITS documents; its `-11` block row is written by hand
    // the way `stage_send` writes it (entity = the document, formatted `{:?}`).
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '87654321', 'test')",
    )
    .bind(OTHER_FN)
    .execute(app.db())
    .await
    .unwrap();
    let other_doc = [0x77u8; 16];
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical) \
         VALUES (?, ?, ?, 1, 'SELL', 'SENDING', 'b1', 't1', 'ONLINE', \
            '2026-07-17T12:34:56Z', '{}', ?)",
    )
    .bind(&other_doc[..])
    .bind(&[0x78u8; 16][..])
    .bind(OTHER_FN)
    .bind(&[0u8; 32][..])
    .execute(app.db())
    .await
    .unwrap();
    hand_audit(
        app.db(),
        "fiscal_document",
        &format!("{:?}", DocumentId::from_bytes(other_doc)),
        "STAGE_SEND_NODE_BLOCKED",
        "{}",
    )
    .await;
    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));

    let outcome = recheck(&app, &stub).await.expect("recheck-tip runs");

    assert_eq!(outcome, lifted("SERVER_FISCAL_NO", "ONLINE", "SFN-1"));
}

/// The event TYPE decides, not only its payload. The row below is written by hand: no
/// writer pairs `BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED` with a `divergence` — it stands in
/// for any newer block of another kind whose payload happens to say MISMATCH.
#[tokio::test]
async fn a_newer_block_of_another_type_saying_mismatch_is_refused() {
    let (_dir, app) = blocked_by_tip_mismatch(false).await;
    hand_audit(
        app.db(),
        "node_state",
        FN,
        "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED",
        r#"{"divergence":"MISMATCH"}"#,
    )
    .await;
    let stub = TaxServiceStub::new();

    let err = recheck(&app, &stub).await.unwrap_err();

    match &err {
        AdminError::BlockNotFromTipMismatch { cause, .. } => {
            assert_eq!(cause, "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED")
        }
        other => panic!("expected BlockNotFromTipMismatch, got {other:?}"),
    }
    assert_eq!(stub.last_calls(), 0, "no tax-service call");
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
}

// ─── Which address the service uses for a register (no I/O) ───

const MAIN_PROD: &str = "https://fs.example.test:8443";
const LOCAL_TEST: &str = "http://127.0.0.1:7777";

fn supervisor(
    enabled: bool,
    endpoint: Option<&str>,
    test_endpoint: Option<&str>,
) -> prro::config::SupervisorCfg {
    let mut dps = String::new();
    if let Some(e) = endpoint {
        dps.push_str(&format!("endpoint = \"{e}\"\n"));
    }
    if let Some(t) = test_endpoint {
        dps.push_str(&format!("test_endpoint = \"{t}\"\n"));
    }
    AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"x.db\"\n\
         secure_db_path = \"x.db_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n\n\
         [supervisor]\nenabled = {enabled}\n\n[supervisor.dps]\n{dps}"
    ))
    .unwrap()
    .supervisor
}

fn registers() -> Vec<(String, FiscalMode)> {
    vec![
        ("PROD-1".to_string(), FiscalMode::Prod),
        ("TEST-1".to_string(), FiscalMode::Test),
    ]
}

#[test]
fn a_production_register_talks_to_the_main_address() {
    let cfg = supervisor(true, Some(MAIN_PROD), Some(LOCAL_TEST));
    assert_eq!(
        admin::service_endpoint_for(&cfg, &registers(), "PROD-1").unwrap(),
        MAIN_PROD
    );
}

#[test]
fn a_test_register_talks_to_the_test_address() {
    let cfg = supervisor(true, Some(MAIN_PROD), Some(LOCAL_TEST));
    assert_eq!(
        admin::service_endpoint_for(&cfg, &registers(), "TEST-1").unwrap(),
        LOCAL_TEST
    );
    // No test address configured on a production gateway: the demo server.
    let cfg = supervisor(true, Some(MAIN_PROD), None);
    assert_eq!(
        admin::service_endpoint_for(&cfg, &registers(), "TEST-1").unwrap(),
        prro::runtime::environment_guard::demo_endpoint()
    );
}

#[test]
fn a_test_register_on_a_test_gateway_talks_to_the_main_address() {
    let cfg = supervisor(true, Some(LOCAL_TEST), None);
    let only_test = vec![("TEST-1".to_string(), FiscalMode::Test)];
    assert_eq!(
        admin::service_endpoint_for(&cfg, &only_test, "TEST-1").unwrap(),
        LOCAL_TEST
    );
}

#[test]
fn no_address_without_an_enabled_supervisor_endpoint_or_a_known_register() {
    for cfg in [
        supervisor(false, Some(MAIN_PROD), Some(LOCAL_TEST)),
        supervisor(true, None, Some(LOCAL_TEST)),
    ] {
        let err = admin::service_endpoint_for(&cfg, &registers(), "PROD-1").unwrap_err();
        assert!(matches!(err, AdminError::Infrastructure(_)), "{err:?}");
    }
    let cfg = supervisor(true, Some(MAIN_PROD), Some(LOCAL_TEST));
    let err = admin::service_endpoint_for(&cfg, &registers(), "UNKNOWN").unwrap_err();
    assert!(
        matches!(err, AdminError::FiscalNumberNotInConfig(_)),
        "{err:?}"
    );
    // A production register on a test address: refused, as the service refuses to start.
    let cfg = supervisor(true, Some(LOCAL_TEST), None);
    let err = admin::service_endpoint_for(&cfg, &registers(), "TEST-1").unwrap_err();
    assert!(matches!(err, AdminError::Infrastructure(_)), "{err:?}");
}
