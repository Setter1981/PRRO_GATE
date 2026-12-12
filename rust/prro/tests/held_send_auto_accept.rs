//! bd `PRRO_GATE-6bj` step 2, slice 1 — a held send is resolved `Accepted` automatically when the
//! tax service provably holds OUR document.
//!
//! The evidence is `lastChk`: its signed content (`data_sign`, an attached CMS) carries the XML the
//! tax service received. While a hold rests nothing of ours can reach the tax service after the held
//! document, so its latest check is the held document itself (content hash = the document's
//! `unsigned_xml_sha256`), its predecessor, or something foreign. Only the first resolves; every other
//! answer keeps the hold exactly as it was.
//!
//! The tax service here is a small stub that behaves like the real one: it remembers the last check
//! it took (id + the signed bytes it received) and answers `lastChk` with it. Documents are signed
//! as real attached CMS, so the content match runs on the gateway's own signed bytes.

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
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{RequestId, ShiftId};
use prro::db::repositories::delivery_reservation::OperatorResolution;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::types::DbShiftId;
use prro::runtime::ingress::seam::FiscalOutcome;
use prro::services::reconciliation::held_resolution::{
    self, Decision, HeldOutcome, HeldResolution, KeepReason, HELD_AUTO_RESOLVED_EVENT,
    HELD_RESOLVER_ACTOR,
};
use prro::services::reconciliation::last_chk_probe::ProbeOutcome;
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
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

// ─── Signing: a real ATTACHED CMS around the XML (signature value stubbed, no key) ───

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

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.to_string(),
        id_sign: vec![],
        data_sign,
    }
}

// ─── The tax service ───

/// What the tax service does with one `send_chk`.
enum Send {
    /// Takes it and answers with `id`.
    Accept(&'static str),
    /// Takes it under `id`, but the answer is lost on the way back.
    LostButTaken(&'static str),
    /// Answers `-3 ERROR_SAVE` without taking it.
    SaveError,
    /// Takes it under `id` and never answers: the gateway goes down inside the call.
    TakenThenCrash(&'static str),
}

/// A tax service that remembers its latest check and answers `lastChk` with it — unless a test
/// scripted a different answer first (a lagging, foreign or failing `lastChk`).
struct TaxService {
    sends: Mutex<VecDeque<Send>>,
    last_script: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    latest: Mutex<Option<(String, Vec<u8>)>>,
    send_calls: AtomicUsize,
    last_calls: AtomicUsize,
}

impl TaxService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sends: Mutex::new(VecDeque::new()),
            last_script: Mutex::new(VecDeque::new()),
            latest: Mutex::new(None),
            send_calls: AtomicUsize::new(0),
            last_calls: AtomicUsize::new(0),
        })
    }
    fn will(&self, s: Send) {
        self.sends.lock().unwrap().push_back(s);
    }
    fn script_last(&self, r: Result<CheckAck, DpsError>) {
        self.last_script.lock().unwrap().push_back(r);
    }
    fn sends(&self) -> usize {
        self.send_calls.load(Ordering::SeqCst)
    }
    fn latest(&self) -> Option<(String, Vec<u8>)> {
        self.latest.lock().unwrap().clone()
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send_calls.fetch_add(1, Ordering::SeqCst);
        let what = self
            .sends
            .lock()
            .unwrap()
            .pop_front()
            .expect("send_chk not expected here (no scripted send)");
        match what {
            Send::Accept(id) => {
                *self.latest.lock().unwrap() = Some((id.to_string(), envelope.check_sign));
                Ok(ack(id, vec![]))
            }
            Send::LostButTaken(id) => {
                *self.latest.lock().unwrap() = Some((id.to_string(), envelope.check_sign));
                Err(DpsError::Transport(
                    "connection reset after the request left".into(),
                ))
            }
            Send::SaveError => Err(DpsError::Server {
                code: -3,
                message: "ERROR_SAVE".into(),
            }),
            Send::TakenThenCrash(id) => {
                *self.latest.lock().unwrap() = Some((id.to_string(), envelope.check_sign));
                std::future::pending::<()>().await;
                unreachable!("the call never returns")
            }
        }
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
        if let Some(scripted) = self.last_script.lock().unwrap().pop_front() {
            return scripted;
        }
        match self.latest() {
            Some((id, data_sign)) => Ok(ack(&id, data_sign)),
            None => Err(DpsError::NotFound),
        }
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("ping is not exercised here")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        // The return-online probe (T6): the link is back.
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("info_rro is not exercised here")
    }
    /// T11: the tax service PROCESSES the code request (T=112) — it becomes its latest check, under
    /// an id the register never learns, as the 2026-12-09 live finding recorded — and its answer is
    /// lost on the way back: an AMBIGUOUS code request (bd `PRRO_GATE-2ds`, live-captured
    /// 2026-07-31). The register persists nothing.
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        *self.latest.lock().unwrap() = Some(("T112-NEVER-LEARNT".into(), envelope.check_sign));
        Err(DpsError::Transport(
            "the code request's answer was lost after the tax service processed it".into(),
        ))
    }
}

// ─── The ledger ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("held.db")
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

/// The inbox row of the `n`-th sale (inserted once; a retry reuses the same row).
async fn sale_row(app: &App, n: i64) -> InboxRow {
    let idempotency_key = format!("idem-held-{n}");
    let existing: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT request_id FROM ingress_inbox WHERE idempotency_key = ?")
            .bind(&idempotency_key)
            .fetch_optional(app.db())
            .await
            .unwrap();
    let request_id: [u8; 16] = match existing {
        Some(b) => b.as_slice().try_into().unwrap(),
        None => {
            let request_id: [u8; 16] = *RequestId::new().as_bytes();
            inbox::insert(
                app.db(),
                &NewInboxEntry {
                    request_id,
                    fiscal_number: FN.into(),
                    protocol: Protocol::Rest,
                    operation_type: "SELL".into(),
                    idempotency_key: idempotency_key.clone(),
                    payload_json: SELL_PAYLOAD.into(),
                    payload_sha256_canonical: Sha256::digest(SELL_PAYLOAD.as_bytes()).into(),
                    correlation_id: None,
                    signed_by_cashier_id: Some(CASHIER.into()),
                    driver_id: Some("drv-test".into()),
                    business_ts: Some("2026-12-09T12:00:00Z".into()),
                    total_sum_kop: Some(TOTAL_KOP),
                },
            )
            .await
            .unwrap();
            request_id
        }
    };
    InboxRow {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SELL".into(),
        idempotency_key,
        status: "NEW".into(),
        payload_json: SELL_PAYLOAD.into(),
        payload_sha256_canonical: Sha256::digest(SELL_PAYLOAD.as_bytes()).into(),
        correlation_id: None,
        received_at: "2026-12-09T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-09T12:00:00Z".into()),
        total_sum_kop: Some(TOTAL_KOP),
    }
}

/// The `n`-th sale through the real write path, under the register's own write lease.
async fn sell(
    app: &App,
    tax: &TaxService,
    n: i64,
) -> Result<FiscalOutcome, prro::runtime::ingress::seam::FiscalError> {
    let row = sale_row(app, n).await;
    let guard = app.acquire_fn_gate(FN).await;
    inline::run(
        app.db(),
        app.db_secure(),
        tax,
        &signing_ctx(),
        &fn_sign(),
        &guard,
        &row,
        prro::services::time_budget::system_gate(),
    )
    .await
}

fn view(tax: &TaxService) -> (SigningContext, CheckSignBlob) {
    let _ = tax;
    (signing_ctx(), fn_sign())
}

/// One automatic resolution attempt, as the supervisor's held-probe loop runs it.
async fn resolve(app: &App, tax: &TaxService) -> Option<HeldResolution> {
    let (ctx, sign) = view(tax);
    let v = RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    app.resolve_held_for_fn(FN, &v)
        .await
        .expect("resolution attempt")
}

async fn doc_by_lnd(pool: &SqlitePool, lnd: i64) -> (String, Option<String>, Vec<u8>) {
    sqlx::query_as(
        "SELECT state, server_fiscal_no, unsigned_xml_sha256 FROM fiscal_documents \
         WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn seed(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(actor, payload)` of every audit row of `event_type`, oldest first.
async fn audits(pool: &SqlitePool, event_type: &str) -> Vec<(Option<String>, String)> {
    sqlx::query_as(
        "SELECT actor, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Everything a kept hold must leave exactly as it was.
async fn assert_hold_untouched(app: &App, lnd: i64, res: [u8; 16]) {
    assert_eq!(doc_state_by_lnd(app.db(), lnd).await, "SENDING");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    assert_eq!(pending_reservation(app.db()).await, Some(res));
    assert!(
        audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await.is_empty(),
        "no automatic resolution recorded"
    );
    assert!(
        audits(app.db(), "OPERATOR_COMPLETION").await.is_empty(),
        "no completion ran"
    );
}

/// The first sale is accepted as `SFN-1`; the second is held. Returns the held reservation and the
/// first sale's signed bytes (what `lastChk` answers while the tax service still shows it).
async fn accept_first_hold_second(
    app: &App,
    tax: &TaxService,
    second: Send,
) -> ([u8; 16], Vec<u8>) {
    tax.will(Send::Accept("SFN-1"));
    sell(app, tax, 1).await.expect("the first sale is accepted");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "ACK");
    let first_signed = tax.latest().expect("the first sale is the latest check").1;
    tax.will(second);
    let _ = sell(app, tax, 2).await;
    assert_eq!(
        doc_state_by_lnd(app.db(), 2).await,
        "SENDING",
        "the second sale is held"
    );
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    let res = pending_reservation(app.db())
        .await
        .expect("a PENDING_APPLY reservation holds the register");
    (res, first_signed)
}

async fn doc_state_by_lnd(pool: &SqlitePool, lnd: i64) -> String {
    sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?")
        .bind(FN)
        .bind(lnd)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pending_reservation(pool: &SqlitePool) -> Option<[u8; 16]> {
    let r: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_optional(pool)
    .await
    .unwrap();
    r.map(|b| b.as_slice().try_into().unwrap())
}

/// The first sale is held: the answer was lost after the tax service took it as `SFN-1`.
async fn hold_first_sale(app: &App, tax: &TaxService) -> [u8; 16] {
    tax.will(Send::LostButTaken("SFN-1"));
    let _ = sell(app, tax, 1).await;
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "SENDING",
        "the sale is held"
    );
    assert_eq!(
        node_mode(app.db()).await,
        "STOP_MODE",
        "the register is stopped"
    );
    pending_reservation(app.db())
        .await
        .expect("a PENDING_APPLY reservation holds the register")
}

// ─── T0: the operator's Accepted, then a sale, then convergence ───

/// T0 — after an operator resolves a held sale `Accepted`, the document rests `SENT`. If the next sale
/// lands before online convergence picks it up, the tax service's latest check is that newer sale, the
/// `SENT` probe takes the "superseded" branch, and the resolved document never reaches `ACK` (it blocks
/// the shift's Z quiescence for good). The CLI path must drive the document to `ACK` before the
/// register trades again.
#[tokio::test]
async fn t0_cli_accepted_then_a_sale_still_reaches_ack() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;

    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    // The CLI's `resolve-operator-pending` (`run_resolve_operator_pending`) runs exactly this pair:
    // the ruling, then the shared convergence with the register's channel.
    let outcome = prro::admin::resolve_operator_pending_and_converge(
        app.db(),
        FN,
        res,
        OperatorResolution::Accepted {
            fiscal_number: "SFN-1".into(),
        },
        &v,
    )
    .await
    .expect("the operator resolves the hold Accepted");
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(outcome.document_state_after.as_deref(), Some("ACK"));
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "ACK",
        "the accepted document is confirmed before the register trades again"
    );

    // The next sale lands.
    tax.will(Send::Accept("SFN-2"));
    let second = sell(&app, &tax, 2)
        .await
        .expect("the next sale is accepted");
    assert_eq!(second.fiscal_id.as_deref(), Some("SFN-2"));

    // Online convergence runs afterwards.
    app.converge_online_for_fn(FN, &v)
        .await
        .expect("convergence tick");
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "ACK",
        "the operator-accepted sale must reach ACK even though a later sale landed first"
    );
    assert_eq!(tax.sends(), 2, "no re-send of the held document, ever");
}

// ─── T1: a lost answer, the tax service holds our document → Accepted → ACK ───

#[tokio::test]
async fn t1_lost_answer_with_our_document_as_latest_check_resolves_accepted_and_reaches_ack() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let _res = hold_first_sale(&app, &tax).await;
    let sends_before = tax.sends();

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-1".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(
        tax.sends(),
        sends_before,
        "the resolution never sends — it only reads lastChk"
    );

    let (state, sfn, h) = doc_by_lnd(app.db(), 1).await;
    assert_eq!(state, "ACK");
    assert_eq!(
        sfn.as_deref(),
        Some("SFN-1"),
        "the tax service's own id is stamped"
    );
    assert_eq!(
        seed(app.db()).await,
        Some(h.clone()),
        "the chain seed is the document's hash"
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(pending_reservation(app.db()).await, None);

    let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(auto.len(), 1, "one HELD_AUTO_RESOLVED row: {auto:?}");
    assert_eq!(auto[0].0.as_deref(), Some(HELD_RESOLVER_ACTOR));
    let p: serde_json::Value = serde_json::from_str(&auto[0].1).unwrap();
    assert_eq!(p["tax_service_id"], "SFN-1");
    assert_eq!(p["verdict"], "OurDocument");
    assert_eq!(p["unsigned_xml_sha256"], hex(&h));
    let completion = audits(app.db(), "OPERATOR_COMPLETION").await;
    assert_eq!(completion.len(), 1);
    assert_eq!(
        completion[0].0.as_deref(),
        Some(HELD_RESOLVER_ACTOR),
        "the completion is attributed to the gateway, not to a person"
    );

    // The client's retry of the held sale now answers with the fiscal id — and sends nothing.
    let retry = sell(&app, &tax, 1).await.expect("the retry answers");
    assert_eq!(retry.fiscal_id.as_deref(), Some("SFN-1"));
    assert_eq!(retry.document_state, prro::db::models::enums::DocState::Ack);
    assert_eq!(tax.sends(), sends_before);

    // And the register trades again.
    tax.will(Send::Accept("SFN-2"));
    let next = sell(&app, &tax, 2)
        .await
        .expect("the next sale is accepted");
    assert_eq!(next.fiscal_id.as_deref(), Some("SFN-2"));
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "ACK");
}

// ─── T2: `-3`, the latest check is the predecessor → the hold stays ───

#[tokio::test]
async fn t2_save_error_with_the_predecessor_as_latest_check_keeps_the_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::SaveError).await;
    let sends_before = tax.sends();

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::Predecessor {
            actual_id: "SFN-1".into()
        })
    );
    assert_hold_untouched(&app, 2, res).await;
    assert_eq!(tax.sends(), sends_before);
    let probe = audits(app.db(), "HELD_TRANSIENT_PROBE").await;
    assert_eq!(
        probe.len(),
        1,
        "the step-1 probe audit is written as before"
    );
    assert!(probe[0].1.contains("PeerHoldsOther") && probe[0].1.contains("SFN-1"));
}

// ─── T3: anything but our document keeps the hold ───

#[tokio::test]
async fn t3_a_foreign_unreadable_empty_or_failed_latest_check_keeps_the_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;
    let ours = tax.latest().expect("taken").1;
    let sends_before = tax.sends();

    let cases: Vec<(Result<CheckAck, DpsError>, KeepReason)> = vec![
        (
            Ok(ack(
                "FOREIGN-1",
                attached_cms(b"<RQ>someone else's check</RQ>"),
            )),
            KeepReason::Foreign {
                actual_id: "FOREIGN-1".into(),
            },
        ),
        (
            Ok(ack("SFN-1", vec![0xDE; 64])),
            KeepReason::Unreadable {
                actual_id: "SFN-1".into(),
            },
        ),
        (Ok(ack("", ours)), KeepReason::NoFiscalId),
        (Err(DpsError::NotFound), KeepReason::NoChecks),
    ];
    for (answer, expected) in cases {
        tax.script_last(answer);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(r.outcome, HeldOutcome::Kept(expected));
        assert_hold_untouched(&app, 1, res).await;
    }
    for failure in [
        DpsError::Transport("outage".into()),
        DpsError::Server {
            code: -4,
            message: "ERROR_UNKNOWN".into(),
        },
    ] {
        tax.script_last(Err(failure));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::Indeterminate { .. })
            ),
            "a failed probe learns nothing: {:?}",
            r.outcome
        );
        assert_hold_untouched(&app, 1, res).await;
    }
    assert_eq!(tax.sends(), sends_before, "no send, whatever the answer");
}

// ─── T4: a lagging tax service: the predecessor for a while, then ours ───

#[tokio::test]
async fn t4_a_lagging_tax_service_ends_accepted_once_it_shows_our_document() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, first_signed) =
        accept_first_hold_second(&app, &tax, Send::LostButTaken("SFN-2")).await;
    let sends_before = tax.sends();

    for _ in 0..2 {
        tax.script_last(Ok(ack("SFN-1", first_signed.clone())));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::Predecessor {
                actual_id: "SFN-1".into()
            })
        );
        assert_hold_untouched(&app, 2, res).await;
    }
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(tax.sends(), sends_before);
}

// ─── T5: the operator resolves first → the automatic attempt changes nothing ───

#[tokio::test]
async fn t5_after_the_operator_resolved_the_automatic_attempt_changes_nothing() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;
    let (_, _, h) = doc_by_lnd(app.db(), 1).await;
    let h: [u8; 32] = h.as_slice().try_into().unwrap();

    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    prro::admin::resolve_operator_pending_and_converge(
        app.db(),
        FN,
        res,
        OperatorResolution::Accepted {
            fiscal_number: "SFN-1".into(),
        },
        &v,
    )
    .await
    .expect("the operator resolves first");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "ACK");
    let lasts = tax.last_calls.load(Ordering::SeqCst);
    let seed_after = seed(app.db()).await;

    // The next automatic tick finds nothing held and asks nothing.
    assert!(resolve(&app, &tax).await.is_none());
    assert_eq!(tax.last_calls.load(Ordering::SeqCst), lasts);

    // A resolution that raced the operator (it read the hold before the operator's commit) fails
    // on the completion's own check and changes nothing.
    let raced = held_resolution::accept_held(app.db(), FN, res, "SFN-1", &h, 1).await;
    assert!(raced.is_err(), "the second resolution must fail: {raced:?}");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "ACK");
    assert_eq!(seed(app.db()).await, seed_after);
    assert!(audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await.is_empty());
    assert_eq!(audits(app.db(), "OPERATOR_COMPLETION").await.len(), 1);
    assert_eq!(node_mode(app.db()).await, "ONLINE");
}

// ─── T6: an offline sale held during the drain → Accepted, no seed write, the drain completes ───

#[tokio::test]
async fn t6_an_offline_sale_held_in_the_drain_resolves_accepted_and_the_drain_completes() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    let tax = TaxService::new();

    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    for n in 1..=2 {
        let out = sell(&app, &tax, n).await.expect("offline sale");
        assert_eq!(
            out.document_state,
            prro::db::models::enums::DocState::OfflineLocalAck
        );
    }
    assert_eq!(tax.sends(), 0, "offline sales send nothing");

    // The link is back; the drain sends the session start, then the first offline sale, whose
    // answer is lost after the tax service took it.
    prro::services::offline_sync::return_online_probe::run_tick_for_fn(
        app.db(),
        tax.as_ref(),
        FN,
        &fn_sign(),
    )
    .await
    .expect("return-online probe");
    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE");
    tax.will(Send::Accept("SFN-BEGIN"));
    tax.will(Send::LostButTaken("SFN-S1"));
    {
        let (ctx, sign) = view(&tax);
        let v = RuntimeView {
            dps: tax.as_ref(),
            signing_ctx: &ctx,
            fn_sign: &sign,
        };
        let _ = app.drain_offline_backlog_scheduled(FN, &v).await;
    }
    assert_eq!(node_mode(app.db()).await, "STOP_MODE", "the drain is held");
    let held: (i64, Option<i64>) = sqlx::query_as(
        "SELECT lnd, offline_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'SENDING'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .expect("one document rests SENDING");
    assert!(held.1.is_some(), "the held document is offline-origin");
    let seed_before = seed(app.db()).await;
    let sends_before = tax.sends();

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-S1".into(),
            document_state: "SENT".into(),
        },
        "an offline-origin document is accepted and left to the drain"
    );
    assert_eq!(tax.sends(), sends_before);
    assert_eq!(
        seed(app.db()).await,
        seed_before,
        "an offline Accepted writes no seed"
    );
    assert_eq!(node_mode(app.db()).await, "GOING_ONLINE");

    // The drain carries on to the end.
    tax.will(Send::Accept("SFN-S2"));
    tax.will(Send::Accept("SFN-END"));
    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    for tick in 0..3 {
        let ran = app.drain_offline_backlog_scheduled(FN, &v).await;
        assert!(ran.is_ok(), "drain tick {tick}: {ran:?}");
        if node_mode(app.db()).await == "ONLINE" {
            break;
        }
    }
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    let not_ack: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT lnd, doc_type, state FROM fiscal_documents \
         WHERE fiscal_number = ? AND state <> 'ACK' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(app.db())
    .await
    .unwrap();
    assert!(
        not_ack.is_empty(),
        "every document reached ACK: {not_ack:?}"
    );
    let (_, sfn, _) = doc_by_lnd(app.db(), held.0).await;
    assert_eq!(sfn.as_deref(), Some("SFN-S1"));
}

// ─── T7: a crash inside the call; at the next start the first tick resolves it ───

#[tokio::test]
async fn t7_a_crash_during_the_send_is_resolved_by_the_first_tick_after_the_restart() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    tax.will(Send::TakenThenCrash("SFN-1"));
    let crashed =
        tokio::time::timeout(std::time::Duration::from_millis(500), sell(&app, &tax, 1)).await;
    assert!(
        crashed.is_err(),
        "the call never returned — the process went down"
    );

    // The start: boot reconciliation (its reservation pass turns the crashed call into a hold).
    {
        let (ctx, sign) = view(&tax);
        app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
            dps: tax.as_ref(),
            signing_ctx: &ctx,
            fn_sign: &sign,
        }))
        .await
        .expect("boot reconciliation");
    }
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "SENDING");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    let sends_before = tax.sends();

    let r = resolve(&app, &tax).await.expect("the crashed call is held");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-1".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(tax.sends(), sends_before);
}

// ─── T8: shift documents and NC-03 registers are operator-only ───

#[tokio::test]
async fn t8_a_held_shift_document_stays_held() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;
    // The same hold, on a shift document (the online-convergence tests' precedent for retyping).
    sqlx::query(
        "UPDATE fiscal_documents SET doc_type = 'Z_REPORT' WHERE fiscal_number = ? AND lnd = 1",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(r.outcome, HeldOutcome::NotEligible { .. }),
        "a shift document is the operator's: {:?}",
        r.outcome
    );
    assert_hold_untouched(&app, 1, res).await;
    assert_eq!(
        audits(app.db(), "HELD_TRANSIENT_PROBE").await.len(),
        1,
        "the probe audit still records what the tax service said"
    );
}

#[tokio::test]
async fn t8b_a_hold_restored_by_the_nc03_boot_rebuild_stays_held() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         VALUES ('node_state', ?, 'BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED', 'CRITICAL', ?)",
    )
    .bind(FN)
    .bind(serde_json::json!({ "restored_reservation_id": hex(&res) }).to_string())
    .execute(app.db())
    .await
    .unwrap();

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(r.outcome, HeldOutcome::NotEligible { .. }),
        "an NC-03 register is the operator's: {:?}",
        r.outcome
    );
    assert_hold_untouched(&app, 1, res).await;
}

// ─── T9: a SENT sale whose latest check moved on to a NEWER check of ours completes ───
//
// A sale the tax service accepted rests `SENT` when its `lastChk` confirmation did not come back
// (here: the confirm's `lastChk` fails). If the next sale lands first, the tax service's latest check
// is that newer sale — the SENT probe used to call this "superseded" and leave the first sale `SENT`
// for good (its own `lastChk` answer can never come back), blocking the shift's Z. The latest check
// is our delivered chain tip, strictly newer than the first sale, and the tax service chain-checks
// every check: the first sale is proven held and must complete — at the convergence tick and at a
// start alike (one shared arm), with no re-send.

/// First sale accepted as `SFN-1` but its confirmation fails (rests `SENT`); the second sale is
/// accepted as `SFN-2` and reaches `ACK`.
async fn first_sent_second_acked(app: &App, tax: &TaxService) {
    tax.will(Send::Accept("SFN-1"));
    tax.script_last(Err(DpsError::Transport(
        "the confirmation's lastChk did not come back".into(),
    )));
    let _ = sell(app, tax, 1).await;
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "SENT",
        "the first sale was accepted, its confirmation is missing"
    );
    tax.will(Send::Accept("SFN-2"));
    sell(app, tax, 2).await.expect("the next sale is accepted");
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "ACK");
}

#[tokio::test]
async fn t9a_a_sent_sale_superseded_by_the_next_sale_completes_at_the_convergence_tick() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    first_sent_second_acked(&app, &tax).await;

    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let summary = app
        .converge_online_for_fn(FN, &v)
        .await
        .expect("convergence tick");
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "ACK",
        "the tax service's latest check is our next sale, which chains from the first: the first \
         sale is held and must complete, not rest SENT for good"
    );
    assert_eq!(summary.acked_held_by_newer_chain_check, 1);
    assert_eq!(tax.sends(), 2, "no re-send, ever");
    let proof = audits(app.db(), "SENT_HELD_BY_NEWER_CHAIN_CHECK").await;
    assert_eq!(proof.len(), 1, "the completion is recorded once");
    assert!(
        proof[0].1.contains("\"dps_tip_id\":\"SFN-2\""),
        "the record names the check that proved it: {}",
        proof[0].1
    );
}

#[tokio::test]
async fn t9b_a_sent_sale_superseded_by_the_next_sale_completes_at_the_start() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    first_sent_second_acked(&app, &tax).await;

    let (ctx, sign) = view(&tax);
    let runtime = ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    });
    let last_calls_before = tax.last_calls.load(Ordering::SeqCst);
    app.reconcile_pending_with(runtime)
        .await
        .expect("the start reconciles");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "ACK");
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "ACK");
    assert_eq!(tax.sends(), 2, "no re-send, ever");
    assert_eq!(
        tax.last_calls.load(Ordering::SeqCst) - last_calls_before,
        1,
        "the start asked lastChk once (the SENT probe): an answered probe is wire contact, so the \
         start's tip guard does not ask again (DispatchHistogram::answered_wire_contact)"
    );
}

/// The latest check is NOT readable as ours (an id of ours, but content that is no attached CMS of
/// our chain): no proof — the first sale keeps its existing "superseded" hold at `SENT`.
#[tokio::test]
async fn t9c_an_unreadable_newer_check_proves_nothing_and_the_sale_stays_sent() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    first_sent_second_acked(&app, &tax).await;

    tax.script_last(Ok(ack("SFN-2", vec![0xDE; 64])));
    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    app.converge_online_for_fn(FN, &v)
        .await
        .expect("convergence tick");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "SENT");
    assert!(audits(app.db(), "SENT_HELD_BY_NEWER_CHAIN_CHECK")
        .await
        .is_empty());
    assert_eq!(audits(app.db(), "TIP_SUPERSEDED").await.len(), 1);
}

// ─── T10: the KVT1 twin — a sale resting at KVT1 superseded by the next sale completes ───
//
// The start moves a resting `SENT` sale to `KVT1` (its own `lastChk` answer is its KVT1 evidence)
// and stops there; the convergence tick takes it to `ACK` with a second `lastChk`. If the next sale
// lands before that tick, the tick's `lastChk` returns the newer sale: "superseded", held at `KVT1`
// for good — blocking the shift's Z. The newer check is our delivered chain tip, strictly newer than
// the first sale: the first sale is proven held and must complete with the KVT1 evidence it has.

#[tokio::test]
async fn t10_a_kvt1_sale_superseded_by_the_next_sale_completes_at_the_tick_and_the_z_may_close() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    tax.will(Send::Accept("SFN-1"));
    tax.script_last(Err(DpsError::Transport(
        "the confirmation's lastChk did not come back".into(),
    )));
    let _ = sell(&app, &tax, 1).await;
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "SENT");

    // The start: its probe finds the sale itself as the latest check → KVT1 (and stops there).
    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    }))
    .await
    .expect("the start reconciles");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "KVT1");
    let own_kvt1: Vec<u8> = sqlx::query_scalar(
        "SELECT df.content FROM document_files df JOIN fiscal_documents fd \
           ON fd.document_id = df.document_id \
         WHERE fd.fiscal_number = ? AND fd.lnd = 1 AND df.kind = 'KVT1_RAW'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();

    // The next sale lands before the first convergence tick.
    tax.will(Send::Accept("SFN-2"));
    sell(&app, &tax, 2)
        .await
        .expect("the next sale is accepted");
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "ACK");

    let summary = app
        .converge_online_for_fn(FN, &v)
        .await
        .expect("convergence tick");
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "ACK",
        "the tax service's latest check is our next sale, which chains from the first: the first \
         sale is held and must complete, not rest KVT1 for good"
    );
    assert_eq!(summary.acked_held_by_newer_chain_check, 1);
    assert_eq!(summary.superseded_held_kvt1, 0, "completed, not held");
    assert_eq!(tax.sends(), 2, "no re-send, ever");
    let kvt1_after: Vec<u8> = sqlx::query_scalar(
        "SELECT df.content FROM document_files df JOIN fiscal_documents fd \
           ON fd.document_id = df.document_id \
         WHERE fd.fiscal_number = ? AND fd.lnd = 1 AND df.kind = 'KVT1_RAW'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(
        kvt1_after, own_kvt1,
        "the KVT1 evidence is the sale's own (from the start's probe), kept as it was"
    );
    assert_eq!(
        audits(app.db(), "KVT1_HELD_BY_NEWER_CHAIN_CHECK")
            .await
            .len(),
        1,
        "the completion is recorded once"
    );

    // The Z's quiescence gate — the one that refused `Z_QUIESCENCE_PENDING` — is clear.
    let shift_id: ShiftId = {
        let s: DbShiftId =
            sqlx::query_scalar("SELECT current_shift_id FROM node_state WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(app.db())
                .await
                .unwrap();
        s.0
    };
    assert_eq!(
        prro::runtime::ingress::z_builder::quiesce_shift_before_z(app.db(), FN, shift_id)
            .await
            .unwrap(),
        prro::runtime::ingress::z_builder::QuiescenceOutcome::Clear,
        "no receipt of the shift is left in flight: the Z may aggregate"
    );
}

/// The newer check is NOT readable as ours: no proof — the KVT1 sale keeps its existing
/// "superseded" hold.
#[tokio::test]
async fn t10b_an_unreadable_newer_check_keeps_the_kvt1_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    tax.will(Send::Accept("SFN-1"));
    tax.script_last(Err(DpsError::Transport("lost".into())));
    let _ = sell(&app, &tax, 1).await;
    let (ctx, sign) = view(&tax);
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    }))
    .await
    .expect("the start reconciles");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "KVT1");
    tax.will(Send::Accept("SFN-2"));
    sell(&app, &tax, 2)
        .await
        .expect("the next sale is accepted");

    // The tick's confirm sees SFN-2 (superseded); the follow-up answer is unreadable.
    tax.script_last(Ok(ack("SFN-2", vec![0xDE; 64])));
    tax.script_last(Ok(ack("SFN-2", vec![0xDE; 64])));
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let summary = app
        .converge_online_for_fn(FN, &v)
        .await
        .expect("convergence tick");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "KVT1");
    assert_eq!(summary.superseded_held_kvt1, 1);
    assert!(audits(app.db(), "KVT1_HELD_BY_NEWER_CHAIN_CHECK")
        .await
        .is_empty());
}

// ─── T11: a SENT sale whose latest check is an AMBIGUOUS code request chained from it ───
//
// Fuzzer catch (seed `cc 97c93c05…`, `[Crash(Kvt1), Replenish(Ambiguous), Reboot,
// OnlineZReport([Ack, Ack])]`): a sale the tax service accepted rests `SENT` (its confirmation did
// not come back); then a request for offline codes (T=112) is processed by the tax service but its
// answer is lost, so the register records nothing — no codes, no seed, no witness. The tax
// service's latest check is now that code request: its id is none of ours and its content hash is
// not our delivered tip (we never adopted it), so the start's SENT probe called it "foreign" and
// sent the sale to `REQUIRES_MANUAL_RECONCILIATION` — which, online with a fiscal number, blocks
// the shift's Z quiescence for good (no transition leaves that state, no operator command
// resolves it): the register can never close its shift.
//
// The code request's own content says where it chains from: its `<MAC>` is our delivered chain
// tip — this very sale. The tax service chain-checks every check it takes (the T=112 request
// included, settled live), so it took a request chained from the sale: it holds the sale.

/// The sale accepted as `SFN-1` rests `SENT` (its confirmation's `lastChk` failed); then an
/// ambiguous code request the tax service processed. Returns nothing; asserts the setup.
async fn sent_sale_then_ambiguous_code_request(app: &App, tax: &Arc<TaxService>) {
    tax.will(Send::Accept("SFN-1"));
    tax.script_last(Err(DpsError::Transport(
        "the confirmation's lastChk did not come back".into(),
    )));
    let _ = sell(app, tax, 1).await;
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "SENT");
    let seed_before: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();

    let svc =
        prro::services::offline_sync::offline_code_replenish::OfflineCodeReplenishService::new(
            app.clone(),
            Arc::clone(tax) as Arc<dyn DpsChannel>,
            Arc::new(signing_ctx()),
        );
    let r = svc.replenish(FN, TN, 1, 1).await;
    assert!(r.is_err(), "the answer was lost: {r:?}");
    let (latest_id, _) = tax.latest().expect("the tax service took the code request");
    assert_eq!(
        latest_id, "T112-NEVER-LEARNT",
        "the code request reached the tax service and is its latest check"
    );
    let seed_after: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(
        seed_after, seed_before,
        "an ambiguous code request moves nothing of ours"
    );
}

#[tokio::test]
async fn t11_a_sent_sale_whose_latest_check_is_an_ambiguous_code_request_chained_from_it_completes_at_the_start(
) {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    sent_sale_then_ambiguous_code_request(&app, &tax).await;

    let (ctx, sign) = view(&tax);
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    }))
    .await
    .expect("the start reconciles");
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "ACK",
        "the tax service's latest check is our code request, chained from the sale (its <MAC>): \
         the sale is held and must complete, not go to manual reconciliation"
    );
    assert_eq!(tax.sends(), 1, "no re-send, ever");
    let proof = audits(app.db(), "SENT_HELD_BY_NEWER_CHAIN_CHECK").await;
    assert_eq!(proof.len(), 1, "the completion is recorded once");
    assert!(
        proof[0].1.contains("\"dps_tip_id\":\"T112-NEVER-LEARNT\""),
        "the record names the check that proved it: {}",
        proof[0].1
    );
    let sale_hash: Vec<u8> = sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE fiscal_number = ? AND lnd = 1",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert!(
        proof[0].1.contains(&format!(
            "\"dps_tip_code_request_chained_from\":\"{}\"",
            hex(&sale_hash)
        )),
        "the record names the element the code request chains from — the sale: {}",
        proof[0].1
    );

    // The Z's quiescence gate — the one that refused `Z_QUIESCENCE_PENDING` — is clear.
    let shift_id: ShiftId = {
        let s: DbShiftId =
            sqlx::query_scalar("SELECT current_shift_id FROM node_state WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(app.db())
                .await
                .unwrap();
        s.0
    };
    assert_eq!(
        prro::runtime::ingress::z_builder::quiesce_shift_before_z(app.db(), FN, shift_id)
            .await
            .unwrap(),
        prro::runtime::ingress::z_builder::QuiescenceOutcome::Clear,
        "no receipt of the shift is left in flight: the Z may aggregate"
    );
}

/// The same at the online-convergence tick (the SENT probe is one shared arm).
#[tokio::test]
async fn t11b_the_same_sale_completes_at_the_convergence_tick() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    sent_sale_then_ambiguous_code_request(&app, &tax).await;

    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let summary = app
        .converge_online_for_fn(FN, &v)
        .await
        .expect("convergence tick");
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "ACK");
    assert_eq!(summary.acked_held_by_newer_chain_check, 1);
    assert_eq!(tax.sends(), 1, "no re-send, ever");
}

/// A code request chained from something that is NOT our delivered tip proves nothing: the sale
/// keeps its existing "foreign" verdict (manual reconciliation), exactly as before.
#[tokio::test]
async fn t11c_a_code_request_chained_from_elsewhere_proves_nothing() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    tax.will(Send::Accept("SFN-1"));
    tax.script_last(Err(DpsError::Transport(
        "the confirmation's lastChk did not come back".into(),
    )));
    let _ = sell(&app, &tax, 1).await;
    assert_eq!(doc_state_by_lnd(app.db(), 1).await, "SENT");
    // A code request of this register whose <MAC> is not our tip (another chain's element).
    let foreign_mac = "ab".repeat(32);
    let xml = format!(
        "<RQ V = '1'><DAT FN='{FN}' TN='{TN}' ZN='' DI='1' V='1'><C T='112'><H SIZE='1'></H></C>\
         <TS>20261212120000</TS></DAT><MAC>{foreign_mac}</MAC></RQ>"
    );
    *tax.latest.lock().unwrap() = Some(("T112-ELSEWHERE".into(), attached_cms(xml.as_bytes())));

    let (ctx, sign) = view(&tax);
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    }))
    .await
    .expect("the start reconciles");
    assert_eq!(
        doc_state_by_lnd(app.db(), 1).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    assert!(audits(app.db(), "SENT_HELD_BY_NEWER_CHAIN_CHECK")
        .await
        .is_empty());
}

// ─── The pure verdict ───

#[test]
fn decide_table() {
    let ours = b"<CHECK>our held document</CHECK>";
    let prev = b"<CHECK>its predecessor</CHECK>";
    let h: [u8; 32] = Sha256::digest(ours).into();
    let p: [u8; 32] = Sha256::digest(prev).into();
    let mismatch = |id: &str, data_sign: Vec<u8>| ProbeOutcome::Mismatch {
        actual_id: id.into(),
        data_sign,
    };
    let rows: Vec<(ProbeOutcome, Decision)> = vec![
        (
            mismatch("ID-OURS", attached_cms(ours)),
            Decision::Accept {
                server_fiscal_no: "ID-OURS".into(),
            },
        ),
        (
            mismatch("ID-PREV", attached_cms(prev)),
            Decision::Keep(KeepReason::Predecessor {
                actual_id: "ID-PREV".into(),
            }),
        ),
        (
            mismatch("ID-X", attached_cms(b"<CHECK>foreign</CHECK>")),
            Decision::Keep(KeepReason::Foreign {
                actual_id: "ID-X".into(),
            }),
        ),
        (
            mismatch("ID-OURS", vec![0xDE; 64]),
            Decision::Keep(KeepReason::Unreadable {
                actual_id: "ID-OURS".into(),
            }),
        ),
        (
            mismatch(" ", attached_cms(ours)),
            Decision::Keep(KeepReason::NoFiscalId),
        ),
        (
            ProbeOutcome::Match {
                ack: ack("", attached_cms(ours)),
            },
            Decision::Keep(KeepReason::NoFiscalId),
        ),
        (ProbeOutcome::NotFound, Decision::Keep(KeepReason::NoChecks)),
        (
            ProbeOutcome::TransportRetry { reason: "t".into() },
            Decision::Keep(KeepReason::Indeterminate { reason: "t".into() }),
        ),
        (
            ProbeOutcome::DecodeEscalate { reason: "d".into() },
            Decision::Keep(KeepReason::Indeterminate { reason: "d".into() }),
        ),
        (
            ProbeOutcome::Unexpected {
                dps_error: "-4".into(),
            },
            Decision::Keep(KeepReason::Indeterminate {
                reason: "-4".into(),
            }),
        ),
    ];
    for (probe, expected) in rows {
        assert_eq!(
            held_resolution::decide(&h, Some(&p), &probe),
            expected,
            "probe {probe:?}"
        );
    }
    // Genesis (no predecessor): the predecessor's content is foreign.
    assert_eq!(
        held_resolution::decide(&h, None, &mismatch("ID-PREV", attached_cms(prev))),
        Decision::Keep(KeepReason::Foreign {
            actual_id: "ID-PREV".into()
        })
    );
}

/// T11 — the code request's chain link, read from its content. Only a T=112 request with a full
/// 32-byte hex `<MAC>` names one.
#[test]
fn code_request_chained_from_table() {
    use prro::services::reconciliation::boot_phase::code_request_chained_from;
    let mac = "e9e790ff8e0aa226ca4a85143aa0912fe499a0fa3dd468232419e3b77abab9c2";
    let mut h = [0u8; 32];
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(&mac[i * 2..i * 2 + 2], 16).unwrap();
    }
    // The live capture's request (`transports/dps/t112.rs` LIVE_XML), byte for byte.
    let live = format!(
        "<RQ V = '1'><DAT FN='4000162280' TN='13667753' ZN='' DI='1' V='1'><C T='112'><H SIZE='1'>\
         </H></C><TS>20260707224141</TS></DAT><MAC>{mac}</MAC></RQ>"
    );
    assert_eq!(code_request_chained_from(live.as_bytes()), Some(h));
    // A request built by the gateway itself (the very builder the replenish signs).
    let built =
        prro::transports::dps::t112::build_t112_request(FN, TN, 1, 1, 20261212120000, mac).unwrap();
    assert_eq!(code_request_chained_from(built.xml.as_bytes()), Some(h));
    // Genesis: an empty <MAC> names nothing.
    let genesis =
        prro::transports::dps::t112::build_t112_request(FN, TN, 1, 1, 20261212120000, "").unwrap();
    assert_eq!(code_request_chained_from(genesis.xml.as_bytes()), None);
    // Not a code request (a sale's check carries a <MAC> too): no.
    let sale =
        format!("<CHECK><CHECKHEAD><DOCTYPE>0</DOCTYPE></CHECKHEAD><MAC>{mac}</MAC></CHECK>");
    assert_eq!(code_request_chained_from(sale.as_bytes()), None);
    // Malformed links: short, non-hex, a sign character `from_str_radix` would take.
    for bad in [
        &mac[..62],
        "zz".repeat(32).as_str(),
        &format!("+f{}", &mac[2..]),
    ] {
        let xml = format!("<RQ V = '1'><DAT><C T='112'></C></DAT><MAC>{bad}</MAC></RQ>");
        assert_eq!(code_request_chained_from(xml.as_bytes()), None, "{bad}");
    }
    // Not UTF-8 / no <MAC> at all.
    assert_eq!(code_request_chained_from(&[0xFF, 0xFE, 0x00]), None);
    assert_eq!(
        code_request_chained_from(b"<RQ V = '1'><DAT><C T='112'></C></DAT></RQ>"),
        None
    );
}

#[test]
fn the_resolver_cadence_is_one_minute() {
    assert_eq!(
        held_resolution::HELD_RESOLVE_TICK_INTERVAL,
        std::time::Duration::from_secs(60),
        "one minute while a hold rests (bd 6bj step 2) — change it knowingly"
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
