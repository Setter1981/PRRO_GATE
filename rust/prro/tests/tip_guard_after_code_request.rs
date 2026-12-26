//! The boot tip guard after a request for offline codes (T=112).
//!
//! Observed live on the tax service's demo server: a register with history, service stopped,
//! `prro admin request-offline-codes` accepted (100 codes, chain seed moved to
//! `sha256(request_xml)`, witness row in `chain_seed_transitions`). On the next start the tip
//! guard asked `lastChk`, got the id of the code request itself — the tax service records it
//! as the register's latest check — saw it differ from our last submitted document's
//! `server_fiscal_no`, and put the register into `BLOCKED`.
//!
//! The request is OUR chain tip: its content hashes to the seed it moved our chain to. The
//! guard now recognises a tip by that content when the id is unknown, and still blocks a tip
//! that is not our chain tip (a stale restore, or someone else fiscalising on our register).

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
const TOTAL_KOP: i64 = 15000;
/// The content of a code request as a test stands it in (the hand-seeded tests).
const REQUEST_XML: &str = "<RQ V=\"1\"><C T=\"112\">TEST CODE REQUEST</C></RQ>";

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

/// `lastChk` answers from its queue; with the queue empty and a code request received, it
/// answers what the tax service answers after a code request: a new id whose content is
/// the request it received.
struct TaxServiceStub {
    send_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    codes_q: Mutex<VecDeque<Result<OfflineCodesResponse, DpsError>>>,
    received_code_request: Mutex<Option<Vec<u8>>>,
    send_calls: AtomicUsize,
    last_calls: AtomicUsize,
}

/// The id the tax service gives the code request — one the register never learns.
const CODE_REQUEST_ID: &str = "E5pXreje7gw";

impl TaxServiceStub {
    fn new() -> Self {
        Self {
            send_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            codes_q: Mutex::new(VecDeque::new()),
            received_code_request: Mutex::new(None),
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
    fn push_codes(&self, r: Result<OfflineCodesResponse, DpsError>) {
        self.codes_q.lock().unwrap().push_back(r);
    }
}

#[async_trait]
impl DpsChannel for TaxServiceStub {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send_calls.fetch_add(1, Ordering::SeqCst);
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
        if let Some(scripted) = self.last_q.lock().unwrap().pop_front() {
            return scripted;
        }
        let received = self.received_code_request.lock().unwrap().clone();
        let data_sign = received.expect("last_q empty and no code request received");
        Ok(ack(CODE_REQUEST_ID, data_sign))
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

// ─── The ledger ───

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

/// One online SELL to ACK through the real write path, under `server_fiscal_no = sfn`.
async fn issue_receipt(app: &App, n: i64, sfn: &str) {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SELL_PAYLOAD.as_bytes()).into();
    let idempotency_key = format!("idem-tip-{n}");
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
        received_at: "2026-12-08T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-08T12:00:00Z".into()),
        total_sum_kop: Some(TOTAL_KOP),
    };
    let stub = TaxServiceStub::new();
    stub.push_send(Ok(ack(sfn, vec![])));
    stub.push_last(Ok(ack(sfn, vec![0xDE; 64])));
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    let outcome = inline::run(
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
    .unwrap_or_else(|e| panic!("receipt {n} must reach ACK: {e:?}"));
    assert_eq!(outcome.document_state, DocState::Ack, "receipt {n} → ACK");
}

/// What an accepted code request leaves behind, written by hand: the chain seed moved to
/// `sha256(REQUEST_XML)` and the witness row at the ordinal the next document will take.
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

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(severity, event_payload_json)` of every audit row of `event_type`, oldest first.
async fn audits(pool: &SqlitePool, event_type: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT severity, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn run_guard(app: &App, stub: &TaxServiceStub) -> boot_phase::TipGuardOutcome {
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: stub,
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

fn matched_by(payload: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(payload).expect("audit payload is JSON");
    v["matched_by"].as_str().unwrap_or("").to_string()
}

async fn assert_blocked(app: &App, outcome: &boot_phase::TipGuardOutcome, observed_id: &str) {
    assert_eq!(
        outcome,
        &boot_phase::TipGuardOutcome::Blocked {
            expected: "SFN-1".into(),
            observed: observed_id.into(),
        }
    );
    assert_eq!(node_mode(app.db()).await, "BLOCKED");
    let stale = audits(app.db(), "TIP_GUARD_STALE_LEDGER").await;
    assert_eq!(stale.len(), 1, "one TIP_GUARD_STALE_LEDGER row: {stale:?}");
    assert_eq!(stale[0].0, "CRITICAL");
    assert!(audits(app.db(), "TIP_GUARD_OK").await.is_empty());
}

// ─── 1–5: the guard itself ───

#[tokio::test]
async fn a_code_request_as_the_tax_services_latest_check_does_not_block_the_register() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;
    seed_code_request_witness(app.db()).await;

    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack(
        CODE_REQUEST_ID,
        attached_cms(REQUEST_XML.as_bytes()),
    )));
    let outcome = run_guard(&app, &stub).await;

    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
    assert_eq!(node_mode(app.db()).await, "ONLINE", "mode unchanged");
    assert_eq!(stub.last_calls.load(Ordering::SeqCst), 1);
    assert_eq!(stub.send_calls.load(Ordering::SeqCst), 0);
    let ok = audits(app.db(), "TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "one TIP_GUARD_OK row: {ok:?}");
    assert_eq!(ok[0].0, "INFO");
    assert_eq!(matched_by(&ok[0].1), "CHAIN_TIP_CONTENT");
    assert!(
        ok[0].1.contains(CODE_REQUEST_ID),
        "the tax service's id is recorded"
    );
    assert!(audits(app.db(), "TIP_GUARD_STALE_LEDGER").await.is_empty());
}

#[tokio::test]
async fn a_foreign_latest_check_still_blocks() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;
    seed_code_request_witness(app.db()).await;

    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack(
        "FOREIGN-ID",
        attached_cms(b"<RQ V=\"1\">SOMEONE ELSE'S CHECK</RQ>"),
    )));
    let outcome = run_guard(&app, &stub).await;

    assert_blocked(&app, &outcome, "FOREIGN-ID").await;
}

/// The guard left the register alone and wrote one deferral row, `event`.
async fn assert_deferred(app: &App, event: &str) {
    assert_eq!(node_mode(app.db()).await, "ONLINE", "mode unchanged");
    let rows = audits(app.db(), event).await;
    assert_eq!(rows.len(), 1, "one {event} row: {rows:?}");
    assert_eq!(rows[0].0, "WARNING");
    assert!(audits(app.db(), "TIP_GUARD_STALE_LEDGER").await.is_empty());
    assert!(audits(app.db(), "TIP_GUARD_OK").await.is_empty());
}

/// (The name is from when it blocked.) The request is ours: the answer is behind the document
/// issued after it, as it would be with an older document.
#[tokio::test]
async fn a_code_request_that_is_no_longer_our_tip_still_blocks() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-0").await;
    seed_code_request_witness(app.db()).await;
    // A document issued after the request: the chain tip is that document now.
    issue_receipt(&app, 2, "SFN-1").await;

    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack(
        CODE_REQUEST_ID,
        attached_cms(REQUEST_XML.as_bytes()),
    )));
    let outcome = run_guard(&app, &stub).await;

    assert_eq!(
        outcome,
        boot_phase::TipGuardOutcome::DeferredAnswerBehind {
            expected: "SFN-1".into(),
            observed: CODE_REQUEST_ID.into(),
        }
    );
    assert_deferred(&app, "TIP_GUARD_DEFERRED_ANSWER_BEHIND").await;
}

/// (The name is from when it blocked.) A check that cannot be opened, under an id we do not know:
/// the tax service was not understood — the question is asked again, nothing is concluded.
#[tokio::test]
async fn an_unreadable_latest_check_still_blocks() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;
    seed_code_request_witness(app.db()).await;

    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack(CODE_REQUEST_ID, b"not a CMS".to_vec())));
    let outcome = run_guard(&app, &stub).await;

    assert!(
        matches!(
            outcome,
            boot_phase::TipGuardOutcome::ProbeDeferred { ref reason }
                if reason.contains("cannot be opened")
        ),
        "{outcome:?}"
    );
    assert_deferred(&app, "TIP_GUARD_PROBE_DEFERRED").await;
}

/// "No document of this register", in both shapes, against a ledger that holds a submitted one:
/// the guard asks again at the next start, the register trades.
#[tokio::test]
async fn an_empty_latest_check_does_not_block_in_either_shape() {
    for empty in [Ok(ack("", vec![])), Err(DpsError::NotFound)] {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        issue_receipt(&app, 1, "SFN-1").await;

        let what = format!("{empty:?}");
        let stub = TaxServiceStub::new();
        stub.push_last(empty);
        let outcome = run_guard(&app, &stub).await;

        assert_eq!(
            outcome,
            boot_phase::TipGuardOutcome::DeferredEmptyAnswer {
                expected: "SFN-1".into()
            },
            "{what}"
        );
        assert_deferred(&app, "TIP_GUARD_DEFERRED_EMPTY_ANSWER").await;
    }
}

/// The content of the document with number `sfn`, as the tax service gives it back, and that
/// document left in the state `UPDATE … SET <set>` puts it in.
async fn check_of_and_put(app: &App, sfn: &str, set: &str) -> Result<CheckAck, DpsError> {
    let xml: String = format!("<RQ V=\"1\">{sfn}</RQ>");
    let hash: [u8; 32] = Sha256::digest(xml.as_bytes()).into();
    sqlx::query(&format!(
        "UPDATE fiscal_documents SET unsigned_xml_sha256 = ?, {set} WHERE server_fiscal_no = ?"
    ))
    .bind(&hash[..])
    .bind(sfn)
    .execute(app.db())
    .await
    .unwrap();
    Ok(ack(sfn, attached_cms(xml.as_bytes())))
}

/// Our own newest document, waiting for a person: the tax service took it. The guard waits for the
/// person's recheck, and the register trades.
#[tokio::test]
async fn an_undecided_document_of_ours_as_the_latest_check_is_deferred() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;
    issue_receipt(&app, 2, "SFN-2").await;
    let shown = check_of_and_put(
        &app,
        "SFN-2",
        "state = 'REQUIRES_MANUAL_RECONCILIATION'",
    )
    .await;

    let stub = TaxServiceStub::new();
    stub.push_last(shown);
    let outcome = run_guard(&app, &stub).await;

    assert_eq!(
        outcome,
        boot_phase::TipGuardOutcome::DeferredUndecidedDocument {
            expected: "SFN-1".into(),
            observed: "SFN-2".into(),
        }
    );
    assert_deferred(&app, "TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT").await;
}

/// The same document ruled "not accepted": the tax service holds what a person said it did not
/// take. The register is blocked, by a cause that names it.
#[tokio::test]
async fn a_ruled_out_document_of_ours_as_the_latest_check_blocks_by_its_own_cause() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;
    issue_receipt(&app, 2, "SFN-2").await;
    let shown = check_of_and_put(
        &app,
        "SFN-2",
        "state = 'REQUIRES_MANUAL_RECONCILIATION', \
         chain_superseded_at = '2026-12-08T13:00:00Z'",
    )
    .await;

    let stub = TaxServiceStub::new();
    stub.push_last(shown);
    let outcome = run_guard(&app, &stub).await;

    assert_blocked(&app, &outcome, "SFN-2").await;
    let stale = audits(app.db(), "TIP_GUARD_STALE_LEDGER").await;
    let payload: serde_json::Value = serde_json::from_str(&stale[0].1).unwrap();
    assert_eq!(payload["divergence"], "RULED_OUT_DOCUMENT_TAKEN");
}

#[tokio::test]
async fn the_latest_check_matching_by_number_is_reported_as_such() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;

    let stub = TaxServiceStub::new();
    stub.push_last(Ok(ack("SFN-1", vec![])));
    let outcome = run_guard(&app, &stub).await;

    assert_eq!(outcome, boot_phase::TipGuardOutcome::TipConsistent);
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    let ok = audits(app.db(), "TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "one TIP_GUARD_OK row: {ok:?}");
    assert_eq!(matched_by(&ok[0].1), "SERVER_FISCAL_NO");
}

// ─── 6: the whole path, no hand-written witness ───

#[tokio::test]
async fn after_a_real_code_request_the_next_start_leaves_the_register_trading() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    issue_receipt(&app, 1, "SFN-1").await;

    // The real code request: signed, sent, accepted; seed + witness written by the service.
    let stub = TaxServiceStub::new();
    stub.push_codes(Ok(OfflineCodesResponse {
        codes: vec!["code-1".into(), "code-2".into(), "code-3".into()],
    }));
    let ctx = signing_ctx();
    let summary = OfflineCodeReplenishService::replenish_signed_by(
        &app,
        &stub,
        &ctx,
        FN,
        TN,
        1,
        3,
        prro::services::offline_sync::offline_code_replenish::RequestedBy::Operator,
    )
    .await
    .expect("the code request is accepted");
    let witnesses: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM chain_seed_transitions WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(witnesses, 1, "the service wrote its witness");

    // The next start, as the supervisor runs it (tip guard on by default). `lastChk` now
    // answers with the code request the stub received, under an id we never learned.
    let fn_sign = fn_sign();
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: &stub,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    }))
    .await
    .expect("boot reconciliation");

    assert_eq!(
        stub.last_calls.load(Ordering::SeqCst),
        1,
        "the tip guard asked lastChk"
    );
    assert_eq!(
        node_mode(app.db()).await,
        "ONLINE",
        "the register still trades"
    );
    let ok = audits(app.db(), "TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "one TIP_GUARD_OK row: {ok:?}");
    assert_eq!(matched_by(&ok[0].1), "CHAIN_TIP_CONTENT");
    assert!(audits(app.db(), "TIP_GUARD_STALE_LEDGER").await.is_empty());
    // The content the tax service returned is the request the service built.
    let received = stub.received_code_request.lock().unwrap().clone().unwrap();
    assert_eq!(
        prro_crypto::cms::signed_data::extract_econtent(&received).unwrap(),
        summary.request_xml.as_bytes()
    );
}
