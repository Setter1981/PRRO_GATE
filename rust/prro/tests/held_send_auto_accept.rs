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
use prro::db::repositories::delivery_reservation::{
    authorize_resend_for_testing, OperatorResolution, ResendPermit, ResendRefused,
};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::types::DbShiftId;
use prro::runtime::ingress::seam::FiscalOutcome;
use prro::services::reconciliation::held_resolution::{
    self, Decision, HeldOutcome, HeldResolution, KeepReason, HELD_AUTO_RESOLVED_EVENT,
    HELD_RESEND_BYTES_DIFFER_EVENT, HELD_RESEND_INTENT_EVENT, HELD_RESEND_MAX_WIRE_ATTEMPTS,
    HELD_RESEND_MIN_GAP_SECS, HELD_RESEND_RESULT_EVENT, HELD_RESOLVER_ACTOR,
};
use prro::services::reconciliation::last_chk_probe::ProbeOutcome;
use prro::services::reconciliation::tax_answer::{
    self, Asked, Before, ChainElement, Ours, Raw, Reading, RequestState, Subject, Why,
};
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::error_routing::RetryClass;
use prro::services::write_path::inline;
use prro::services::write_path::stage_send::{resend_verdict, ResendVerdict};
use prro::services::write_path::stage_sign::SigningContext;
use prro::services::write_path::submit::{resubmit_held_for_testing, SubmitRefused};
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
    /// E1a: the answer is lost and the tax service did NOT take it.
    LostNotTaken,
    /// E1a: refuses it as a copy of a check it holds — `-12` in the live shape, `store` = the given
    /// 64-hex hash (`tests/common/scripted_dps.rs` derived reject, byte for byte).
    RefuseDuplicate(String),
    /// E1a: refuses it with the given code and text, without taking it.
    Refuse(i32, &'static str),
    /// E1a: answers OK without an id, without taking it.
    AcceptWithoutId,
    /// E1a: never answers and does NOT take it: the gateway goes down inside the call.
    HangNotTaken,
}

/// The `-12` text as the tax service sends it: two spaces after the code, `store`, `chk`.
fn bad_hash_prev(store_hex: &str) -> String {
    format!(
        "ERROR_BAD_HASH_PREV  store {store_hex} chk {}",
        "00".repeat(32)
    )
}

/// "The process went down inside the call": drive `call` until the tax service has taken its
/// send (scripted [`Send::TakenThenCrash`], which never answers), then drop it. Waiting a fixed
/// time instead is not enough on a loaded machine — the call may not have reached the wire yet,
/// and the test then reads a state the crash never left (seen on CI, 2026-12-16).
async fn crash_inside_the_call<T>(tax: &TaxService, call: impl std::future::Future<Output = T>) {
    let sends_before = tax.sends();
    tokio::pin!(call);
    let taken = async {
        while tax.sends() == sends_before {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = &mut call => panic!("the call returned — the tax service was to take it and never answer"),
        reached = tokio::time::timeout(std::time::Duration::from_secs(60), taken) => {
            reached.expect("the send reaches the tax service");
        }
    }
}

/// A tax service that remembers its latest check and answers `lastChk` with it — unless a test
/// scripted a different answer first (a lagging, foreign or failing `lastChk`).
struct TaxService {
    sends: Mutex<VecDeque<Send>>,
    last_script: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    latest: Mutex<Option<(String, Vec<u8>)>>,
    send_calls: AtomicUsize,
    last_calls: AtomicUsize,
    /// Every envelope `send_chk` received, in order.
    envelopes: Mutex<Vec<CheckEnvelope>>,
}

impl TaxService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sends: Mutex::new(VecDeque::new()),
            last_script: Mutex::new(VecDeque::new()),
            latest: Mutex::new(None),
            send_calls: AtomicUsize::new(0),
            last_calls: AtomicUsize::new(0),
            envelopes: Mutex::new(Vec::new()),
        })
    }
    fn envelopes(&self) -> Vec<CheckEnvelope> {
        self.envelopes.lock().unwrap().clone()
    }
    fn last_calls(&self) -> usize {
        self.last_calls.load(Ordering::SeqCst)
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
        self.envelopes.lock().unwrap().push(envelope.clone());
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
            Send::LostNotTaken => Err(DpsError::Transport(
                "connection reset before the request arrived".into(),
            )),
            Send::RefuseDuplicate(store_hex) => Err(DpsError::Server {
                code: -12,
                message: bad_hash_prev(&store_hex),
            }),
            Send::Refuse(code, text) => Err(DpsError::Server {
                code,
                message: text.into(),
            }),
            Send::AcceptWithoutId => Ok(ack("", vec![])),
            Send::HangNotTaken => {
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

/// A reservation's state and frozen evidence, `updated_at` included (a resend must not touch it).
type Evidence = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Vec<u8>,
    String,
);

async fn reservation_evidence(pool: &SqlitePool, res: [u8; 16]) -> Evidence {
    sqlx::query_as(
        "SELECT state, apply_state, submission_certainty, response_provenance, routing_class, \
                node_effect, evidence_kind, evidence_text, authorized_generation, envelope_hash, \
                updated_at FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&res[..])
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The evidence of each hold as it was created (the hold helpers record it).
fn evidence_at_hold() -> &'static Mutex<std::collections::HashMap<[u8; 16], Evidence>> {
    static AT_HOLD: std::sync::OnceLock<Mutex<std::collections::HashMap<[u8; 16], Evidence>>> =
        std::sync::OnceLock::new();
    AT_HOLD.get_or_init(Default::default)
}

async fn record_evidence_at_hold(pool: &SqlitePool, res: [u8; 16]) {
    let ev = reservation_evidence(pool, res).await;
    evidence_at_hold().lock().unwrap().insert(res, ev);
}

/// Everything a kept hold must leave exactly as it was.
async fn assert_hold_untouched(app: &App, lnd: i64, res: [u8; 16]) {
    assert_eq!(doc_state_by_lnd(app.db(), lnd).await, "SENDING");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    assert_eq!(pending_reservation(app.db()).await, Some(res));
    let at_hold = evidence_at_hold().lock().unwrap().get(&res).cloned();
    if let Some(at_hold) = at_hold {
        assert_eq!(
            reservation_evidence(app.db(), res).await,
            at_hold,
            "the reservation's state and evidence are exactly as the first send left them"
        );
    }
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
    record_evidence_at_hold(app.db(), res).await;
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
    let res = pending_reservation(app.db())
        .await
        .expect("a PENDING_APPLY reservation holds the register");
    record_evidence_at_hold(app.db(), res).await;
    res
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
    for event in [HELD_AUTO_RESOLVED_EVENT, "OPERATOR_COMPLETION"] {
        assert_eq!(
            severities(app.db(), event).await,
            vec!["WARNING".to_string()],
            "{event}: routine recovery, nobody has to act"
        );
    }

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

// ─── T2: `-3`, the latest check is the predecessor → sent again (E1a) and accepted ───
//
// Supersedes `t2_save_error_with_the_predecessor_as_latest_check_keeps_the_hold`, which pinned the
// pre-E1a rule "never send again". A `-3 ERROR_SAVE` hold has the same routing class as a lost
// answer (Q3: in scope, no extra code): the latest check is the predecessor, so the same bytes go
// again, and the answer's id resolves it.

#[tokio::test]
async fn t2_save_error_with_the_predecessor_as_latest_check_is_sent_again_and_accepted() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (_res, _) = accept_first_hold_second(&app, &tax, Send::SaveError).await;
    let sends_before = tax.sends();

    let_the_window_pass(app.db()).await;
    tax.will(Send::Accept("SFN-2"));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(tax.sends(), sends_before + 1, "exactly one resend");
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(auto.len(), 1);
    let p: serde_json::Value = serde_json::from_str(&auto[0].1).unwrap();
    assert_eq!(p["proof"], "resend_answer");
    assert_eq!(p["tax_service_id"], "SFN-2");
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
    ];
    for (answer, expected) in cases {
        tax.script_last(answer);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(r.outcome, HeldOutcome::Kept(expected));
        assert_hold_untouched(&app, 1, res).await;
    }
    // "No document at all" (both shapes): this sale is the register's FIRST document, so the
    // answer earns the resend arm (g1), which sends nothing this soon after the first send. For a
    // document with a predecessor it keeps the hold as `NoChecks` (g3).
    for (shape, nothing) in no_document_answers() {
        tax.script_last(nothing);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::ResendTooSoon { .. })
            ),
            "{shape}: {:?}",
            r.outcome
        );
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

/// What counts as "`lastChk` was not asked" (`last_chk_not_asked`), over every error the channel can
/// return and the answers with a content: an answer that says nothing about what the tax service
/// holds — no answer, an error status of the call, a body that does not decode, the service's own
/// "could not" (`-3`, `-4`), a check that cannot be opened. Every other answer is an answer.
#[tokio::test]
async fn t3b_an_answer_that_says_nothing_counts_as_not_asked() {
    use prro::transports::dps::error::AuthorizationKind;
    use prro_domain::delivery::{DecodedResponseDigest, GrpcStatusDigest};

    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;
    let sends_before = tax.sends();
    let server = |code: i32| DpsError::Server {
        code,
        message: "text".into(),
    };
    let authorization = |code: i32, kind: AuthorizationKind| DpsError::Authorization {
        code,
        kind,
        message: "text".into(),
    };

    let rows: Vec<(Result<CheckAck, DpsError>, bool)> = vec![
        // Nothing learnt.
        (Err(DpsError::Transport("reset".into())), true),
        (
            Err(DpsError::RemoteStatus {
                code: "Unauthenticated".into(),
                message: "text".into(),
                digest: GrpcStatusDigest::from_transport_digest([0xAB; 32]),
            }),
            true,
        ),
        (
            Err(DpsError::Indeterminate {
                code: -4,
                message: "text".into(),
                digest: DecodedResponseDigest::from_transport_digest([0xAB; 32]),
            }),
            true,
        ),
        (Err(server(-3)), true),
        (Err(DpsError::Decode("status 0".into())), true),
        (Ok(ack("SFN-1", vec![0x5A; 96])), true),
        (Ok(ack("SFN-1", vec![])), true),
        (Ok(ack("", vec![0x5A; 96])), true),
        // "Not registered" says nothing about the document.
        (
            Err(authorization(
                -13,
                AuthorizationKind::FiscalNumberNotRegistered,
            )),
            true,
        ),
        // Answers about the register or the request.
        (
            Err(authorization(-1, AuthorizationKind::DocumentReject)),
            false,
        ),
        (
            Err(authorization(
                -14,
                AuthorizationKind::FiscalNumberNotRegistered,
            )),
            false,
        ),
        (Err(server(-2)), false),
        (Err(server(-5)), false),
        (Err(server(-6)), false),
        (Err(server(-7)), false),
        (Err(server(-11)), false),
        (Err(server(-12)), false),
        (Err(server(-15)), false),
        (Err(server(-16)), false),
        // Our own defects, never made by the real `lastChk`: nothing was asked, or the check's
        // content was thrown away (the one definition, `tax_answer`).
        (Err(DpsError::Internal("wrapper".into())), true),
        (Err(DpsError::QueryNotSupported("query")), true),
        (
            Err(DpsError::ServerFiscalIdMismatch {
                expected_id: "A".into(),
                actual_id: "B".into(),
            }),
            true,
        ),
        // Readable answers.
        (Err(DpsError::NotFound), false),
        (Ok(ack("", vec![])), false),
        (
            Ok(ack("FOREIGN-1", attached_cms(b"<RQ>someone else's</RQ>"))),
            false,
        ),
    ];
    for (answer, says_nothing) in rows {
        let row = format!("{answer:?}");
        tax.script_last(answer);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(r.last_chk_not_asked, says_nothing, "{row}");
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
    let own = hex(&held_hash(app.db(), 2).await);
    let sends_before = tax.sends();

    // E1a: each lagging pass sends the same bytes again; the tax service refuses the copy of the
    // document it holds (`-12`, `store` = its own hash), and the `lastChk` asked right after still
    // lags — no id, so no acceptance.
    for _ in 0..2 {
        let_the_window_pass(app.db()).await;
        tax.script_last(Ok(ack("SFN-1", first_signed.clone())));
        tax.will(Send::RefuseDuplicate(own.clone()));
        tax.script_last(Ok(ack("SFN-1", first_signed.clone())));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::DuplicateNotShown {
                after: Box::new(KeepReason::Predecessor {
                    actual_id: "SFN-1".into()
                })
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
    assert_eq!(tax.sends(), sends_before + 2, "two refused copies");
    assert_eq!(
        tax.latest().expect("taken").0,
        "SFN-2",
        "the copies issued no second number"
    );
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
    assert_eq!(
        severities(app.db(), "OPERATOR_COMPLETION").await,
        vec!["CRITICAL".to_string()],
        "a person's ruling keeps its severity"
    );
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
    // The call never returns — the process went down.
    crash_inside_the_call(&tax, sell(&app, &tax, 1)).await;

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

// ─── T7b: the service itself runs the resolver ───
//
// Every other test here calls the resolver directly. This one runs the service as `prro serve`
// does over a registry, and nothing else: its held-probe loop must find the hold and resolve it.

mod the_services_own_loop {
    use super::*;
    use std::path::Path;

    use prro::db::repositories::operators as ops_repo;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::coding::Coding;

    /// The loop signs `fn_sign` afresh per tick from the session: a real certificate and scalar.
    struct FixtureKeys;
    #[async_trait]
    impl OperatorKeyLoader for FixtureKeys {
        async fn load(
            &self,
            operator_id: &str,
            _key_path: &Path,
            _password: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            let mut ctx = signing_ctx();
            ctx.session = SigningSession::new_for_test(
                operator_id.to_string(),
                [7u8; 32],
                TEST_CERT_DER.to_vec(),
            );
            Ok(ctx)
        }
    }

    /// The same tax service, as the running service talks to it: at start the service also asks
    /// `infoRro` (the cashiers' roles), which is not this test's subject — it is not answered.
    struct AsTheServiceSeesIt(Arc<TaxService>);

    #[async_trait]
    impl DpsChannel for AsTheServiceSeesIt {
        async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
            self.0.send_chk(envelope).await
        }
        async fn send_chk_observed(
            &self,
            envelope: CheckEnvelope,
        ) -> (
            Result<CheckAck, DpsError>,
            prro::transports::dps::raw_reply::RawSendObservation,
        ) {
            self.0.send_chk_observed(envelope).await
        }
        async fn last_chk(&self, sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
            self.0.last_chk(sign).await
        }
        async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
            self.0.ping(envelope).await
        }
        async fn status_rro(&self, sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
            self.0.status_rro(sign).await
        }
        async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
            Err(DpsError::Transport(
                "infoRro is not answered in this test".into(),
            ))
        }
        async fn ask_offline_codes(
            &self,
            envelope: CheckEnvelope,
        ) -> Result<OfflineCodesResponse, DpsError> {
            self.0.ask_offline_codes(envelope).await
        }
    }

    #[tokio::test]
    async fn t7b_the_services_held_probe_loop_resolves_a_resting_hold() {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        let _ = hold_first_sale(&app, &tax).await;
        let sends_before = tax.sends();

        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: "3000000001".into(),
                fiscal_number: FN.into(),
                name: "cashier".into(),
                key_path: "/nowhere/key.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").expect("encode"),
            },
        )
        .await
        .expect("operator");
        let registry = BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            Arc::new(AsTheServiceSeesIt(tax.clone())) as Arc<dyn DpsChannel>,
            &FixtureKeys,
        )
        .await
        .expect("registry");

        // Run until the hold is resolved — or for twenty seconds at most.
        let pool = app.db().clone();
        let resolved = async move {
            for _ in 0..400 {
                if !audits(&pool, HELD_AUTO_RESOLVED_EVENT).await.is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        prro::runtime::supervisor::run_with_registry(app.clone(), Arc::new(registry), resolved)
            .await
            .expect("the service runs and stops");

        let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
        assert_eq!(
            auto.len(),
            1,
            "the service's held-probe loop resolved the hold: {auto:?}"
        );
        assert_eq!(auto[0].0.as_deref(), Some(HELD_RESOLVER_ACTOR));
        assert_eq!(payload(&auto[0])["tax_service_id"], "SFN-1");
        let (state, sfn, _) = doc_by_lnd(app.db(), 1).await;
        assert_eq!(state, "ACK");
        assert_eq!(sfn.as_deref(), Some("SFN-1"));
        assert_eq!(node_mode(app.db()).await, "ONLINE");
        assert_eq!(pending_reservation(app.db()).await, None);
        assert_eq!(
            tax.sends(),
            sends_before,
            "resolved from lastChk: nothing sent"
        );
    }
}

// ─── T8: shift documents and NC-03 registers are operator-only ───

#[tokio::test]
async fn t8_a_held_shift_document_stays_held() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_first_sale(&app, &tax).await;
    // The same hold, on a `SHIFT_CLOSE` (the online-convergence tests' precedent for retyping):
    // the online shift document that is still the operator's.
    sqlx::query(
        "UPDATE fiscal_documents SET doc_type = 'SHIFT_CLOSE' WHERE fiscal_number = ? AND lnd = 1",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(r.outcome, HeldOutcome::NotEligible { .. }),
        "a SHIFT_CLOSE is the operator's: {:?}",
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

// ─── E1a: the resend arm ───
//
// When the tax service's latest check is the held document's PREDECESSOR, the resolver sends the
// SAME stored bytes again (at most three wire attempts per document in total) and reads the
// verdict. Live facts (test server, 2026-12-12): an exact copy of an accepted document is refused
// `-12` with `store` = its own hash and no second number is issued; `lastChk` does not lag.

/// Time passes beyond the resend window of every attempt so far: every trace row's wire start and
/// creation move back by `HELD_RESEND_MIN_GAP_SECS + 1` (the window is judged by SQLite's clock).
async fn let_the_window_pass(pool: &SqlitePool) {
    let back = format!("-{} seconds", HELD_RESEND_MIN_GAP_SECS + 1);
    sqlx::query(
        "UPDATE transport_trace SET started_at = datetime(started_at, ?), \
                wire_call_started_at = datetime(wire_call_started_at, ?)",
    )
    .bind(&back)
    .bind(&back)
    .execute(pool)
    .await
    .unwrap();
}

/// The content hash (`unsigned_xml_sha256`) of the `lnd`-th document.
async fn held_hash(pool: &SqlitePool, lnd: i64) -> [u8; 32] {
    let (_, _, h) = doc_by_lnd(pool, lnd).await;
    h.as_slice().try_into().unwrap()
}

/// `(request_envelope_sha256, outcome_kind)` of every real send (`is_probe = 0`) of the `lnd`-th
/// document, oldest first.
async fn real_sends(pool: &SqlitePool, lnd: i64) -> Vec<(Vec<u8>, Option<String>)> {
    sqlx::query_as(
        "SELECT tt.request_envelope_sha256, tt.outcome_kind FROM transport_trace tt \
         JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         WHERE fd.fiscal_number = ? AND fd.lnd = ? AND tt.is_probe = 0 ORDER BY tt.attempt_no",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The envelope hash the first send recorded on the reservation.
async fn stored_envelope_hash(pool: &SqlitePool, res: [u8; 16]) -> [u8; 32] {
    let h: Vec<u8> = sqlx::query_scalar(
        "SELECT envelope_hash FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&res[..])
    .fetch_one(pool)
    .await
    .unwrap();
    h.as_slice().try_into().unwrap()
}

/// `authorize_resend` in its own `BEGIN IMMEDIATE`, as `resend_held` calls it — with no minimum
/// gap (the tests that are not about the gap).
async fn authorize(
    pool: &SqlitePool,
    res: [u8; 16],
    hash: [u8; 32],
    max: i64,
) -> Result<ResendPermit, ResendRefused> {
    authorize_with_gap(pool, res, hash, max, 0).await
}

async fn authorize_with_gap(
    pool: &SqlitePool,
    res: [u8; 16],
    hash: [u8; 32],
    max: i64,
    gap: i64,
) -> Result<ResendPermit, ResendRefused> {
    prro::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            Ok::<_, anyhow::Error>(authorize_resend_for_testing(tx, res, &hash, max, gap).await)
        })
    })
    .await
    .expect("the transaction runs")
}

fn payload(row: &(Option<String>, String)) -> serde_json::Value {
    serde_json::from_str(&row.1).unwrap()
}

/// R1 — the second sale's answer was lost and the tax service did not take it: one resend of the
/// same bytes, answered with an id, accepted through the existing completion.
#[tokio::test]
async fn r1_lost_and_not_taken_is_sent_again_with_the_same_bytes_and_accepted() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let _ = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    let_the_window_pass(app.db()).await;
    tax.will(Send::Accept("SFN-2"));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(tax.sends(), sends_before + 1, "exactly one resend");
    let env = tax.envelopes();
    let (first, again) = (&env[env.len() - 2], &env[env.len() - 1]);
    assert_eq!(first.check_sign, again.check_sign, "the same signed bytes");
    assert_eq!(
        first.wire_hash(),
        again.wire_hash(),
        "the same envelope, every wire field"
    );

    let (state, sfn, h) = doc_by_lnd(app.db(), 2).await;
    assert_eq!(state, "ACK");
    assert_eq!(sfn.as_deref(), Some("SFN-2"));
    assert_eq!(
        seed(app.db()).await,
        Some(h),
        "the chain seed is the document's hash"
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert_eq!(pending_reservation(app.db()).await, None);

    let sends = real_sends(app.db(), 2).await;
    assert_eq!(sends.len(), 2, "two real sends of the document: {sends:?}");
    assert_eq!(sends[0].0, sends[1].0, "both carry the same envelope hash");
    assert_eq!(sends[1].0, again.wire_hash().to_vec());
    assert_eq!(sends[1].1.as_deref(), Some("OK"));

    let intent = audits(app.db(), HELD_RESEND_INTENT_EVENT).await;
    assert_eq!(intent.len(), 1, "{intent:?}");
    assert_eq!(intent[0].0.as_deref(), Some(HELD_RESOLVER_ACTOR));
    assert_eq!(payload(&intent[0])["wire_attempt"], 2);
    assert_eq!(
        payload(&intent[0])["envelope_hash"],
        hex(&again.wire_hash())
    );
    let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
    assert_eq!(result.len(), 1, "{result:?}");
    assert_eq!(payload(&result[0])["verdict"], "Accepted");
    assert_eq!(payload(&result[0])["server_fiscal_no"], "SFN-2");
    let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(auto.len(), 1);
    assert_eq!(payload(&auto[0])["proof"], "resend_answer");
    assert_eq!(audits(app.db(), "OPERATOR_COMPLETION").await.len(), 1);
}

/// R2 — taken, but `lastChk` shows the predecessor once (a lag): the copy is refused `-12` with
/// the document's own hash, `lastChk` asked again shows it, and it is accepted with its FIRST id.
#[tokio::test]
async fn r2_taken_and_lagging_the_copy_is_refused_and_lastchk_gives_the_first_id() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (_, first_signed) = accept_first_hold_second(&app, &tax, Send::LostButTaken("SFN-2")).await;
    let own = hex(&held_hash(app.db(), 2).await);
    let sends_before = tax.sends();

    let_the_window_pass(app.db()).await;
    tax.script_last(Ok(ack("SFN-1", first_signed)));
    tax.will(Send::RefuseDuplicate(own.clone()));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(tax.sends(), sends_before + 1);
    assert_eq!(tax.latest().unwrap().0, "SFN-2", "no second number");
    let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
    assert_eq!(payload(&result[0])["verdict"], "AlreadyHeld");
    assert_eq!(payload(&result[0])["store"], own);
    assert_eq!(payload(&result[0])["code"], -12);
    let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(payload(&auto[0])["proof"], "resend_duplicate_refusal");
    assert_eq!(payload(&auto[0])["tax_service_id"], "SFN-2");
}

/// R1b — the result record of a resend the tax service answered with an id, or refused as a copy of
/// our own document, is INFO: nothing is wrong. (A refusal or no answer is a WARNING — r6b, r7b; a
/// refusal naming a tip we do not know is CRITICAL — r3.)
#[tokio::test]
async fn r1b_a_resend_answered_with_an_id_or_refused_as_ours_is_recorded_as_info() {
    // Answered with an id.
    {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        let _ = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
        let_the_window_pass(app.db()).await;
        tax.will(Send::Accept("SFN-2"));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(r.outcome, HeldOutcome::Accepted { .. }),
            "{:?}",
            r.outcome
        );
        let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
        assert_eq!(result.len(), 1, "{result:?}");
        assert_eq!(payload(&result[0])["verdict"], "Accepted");
        assert_eq!(
            severities(app.db(), HELD_RESEND_RESULT_EVENT).await,
            vec!["INFO".to_string()],
            "an id came back: nothing is wrong"
        );
    }
    // Refused as a copy of our own document.
    {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        let (_, first_signed) =
            accept_first_hold_second(&app, &tax, Send::LostButTaken("SFN-2")).await;
        let own = hex(&held_hash(app.db(), 2).await);
        let_the_window_pass(app.db()).await;
        tax.script_last(Ok(ack("SFN-1", first_signed)));
        tax.will(Send::RefuseDuplicate(own));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(r.outcome, HeldOutcome::Accepted { .. }),
            "{:?}",
            r.outcome
        );
        let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
        assert_eq!(result.len(), 1, "{result:?}");
        assert_eq!(payload(&result[0])["verdict"], "AlreadyHeld");
        assert_eq!(
            severities(app.db(), HELD_RESEND_RESULT_EVENT).await,
            vec!["INFO".to_string()],
            "the tax service names our own document as its tip: nothing is wrong"
        );
    }
}

/// R3 — a `-12` naming ANOTHER hash proves nothing: the hold stays, nothing else asked.
#[tokio::test]
async fn r3_a_minus_12_naming_another_hash_keeps_the_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let lasts_before = tax.last_calls();

    let_the_window_pass(app.db()).await;
    tax.will(Send::RefuseDuplicate("ab".repeat(32)));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendRefused {
                code: Some(-12),
                ..
            })
        ),
        "{:?}",
        r.outcome
    );
    assert_hold_untouched(&app, 2, res).await;
    assert_eq!(
        tax.last_calls() - lasts_before,
        1,
        "one lastChk (the probe); a refusal naming another hash asks nothing more"
    );
    assert_eq!(
        severities(app.db(), HELD_RESEND_RESULT_EVENT).await,
        vec!["CRITICAL".to_string()],
        "the tax service's tip is a hash we do not know"
    );
}

async fn severities(pool: &SqlitePool, event_type: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ? ORDER BY audit_id")
        .bind(event_type)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// R4 — the duplicate rule is exact: `-12` AND a readable `store` equal to the document's own 32
/// bytes. Nothing else is `AlreadyHeld`, and nothing at all is accepted without an id.
#[test]
fn r4_the_duplicate_rule_is_exact() {
    let own: [u8; 32] = Sha256::digest(b"<CHECK>held</CHECK>").into();
    let own_hex = hex(&own);
    let server = |code: i32, message: String| Err(DpsError::Server { code, message });
    let rows: Vec<(Result<CheckAck, DpsError>, ResendVerdict)> = vec![
        (
            server(-12, bad_hash_prev(&own_hex)),
            ResendVerdict::AlreadyHeld,
        ),
        (
            server(-12, bad_hash_prev(&own_hex.to_uppercase())),
            ResendVerdict::AlreadyHeld,
        ),
        (
            server(-12, "ERROR_BAD_HASH_PREV".into()),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: "ERROR_BAD_HASH_PREV".into(),
            },
        ),
        (
            server(
                -12,
                format!("ERROR_BAD_HASH_PREV  store {}", &own_hex[..63]),
            ),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: format!("ERROR_BAD_HASH_PREV  store {}", &own_hex[..63]),
            },
        ),
        (
            server(-12, bad_hash_prev(&"zz".repeat(32))),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: bad_hash_prev(&"zz".repeat(32)),
            },
        ),
        (
            server(-12, format!("ERROR_BAD_HASH_PREV  STORE {own_hex}")),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: format!("ERROR_BAD_HASH_PREV  STORE {own_hex}"),
            },
        ),
        (
            server(-12, String::new()),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: String::new(),
            },
        ),
        (
            server(-12, bad_hash_prev(&"ab".repeat(32))),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: bad_hash_prev(&"ab".repeat(32)),
            },
        ),
        // Our own hash as the presented link (`chk`), another as the tip (`store`): not ours.
        (
            server(
                -12,
                format!(
                    "ERROR_BAD_HASH_PREV  store {} chk {own_hex}",
                    "ab".repeat(32)
                ),
            ),
            ResendVerdict::Refused {
                code: Some(-12),
                detail: format!(
                    "ERROR_BAD_HASH_PREV  store {} chk {own_hex}",
                    "ab".repeat(32)
                ),
            },
        ),
        // Our own hash under ANOTHER code is not the duplicate refusal.
        (
            server(-3, bad_hash_prev(&own_hex)),
            ResendVerdict::Refused {
                code: Some(-3),
                detail: bad_hash_prev(&own_hex),
            },
        ),
        (
            Ok(ack("SFN-9", vec![])),
            ResendVerdict::Accepted {
                server_fiscal_no: "SFN-9".into(),
            },
        ),
        (
            Ok(ack("", vec![])),
            ResendVerdict::Refused {
                code: None,
                detail: "answered OK without a fiscal number".into(),
            },
        ),
        (
            Ok(ack("  ", vec![])),
            ResendVerdict::Refused {
                code: None,
                detail: "answered OK without a fiscal number".into(),
            },
        ),
        (
            Err(DpsError::Transport("reset".into())),
            ResendVerdict::Unanswered {
                detail: "reset".into(),
            },
        ),
    ];
    for (answer, expected) in rows {
        assert_eq!(resend_verdict(&answer, &own), expected, "answer {answer:?}");
    }
}

/// R4 in the resolver: a `-12` without a `store` keeps the hold.
#[tokio::test]
async fn r4b_a_minus_12_without_a_store_keeps_the_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let_the_window_pass(app.db()).await;
    tax.will(Send::Refuse(-12, "ERROR_BAD_HASH_PREV"));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::ResendRefused {
            code: Some(-12),
            detail: "ERROR_BAD_HASH_PREV".into(),
        })
    );
    assert_hold_untouched(&app, 2, res).await;
    assert_eq!(
        severities(app.db(), HELD_RESEND_RESULT_EVENT).await,
        vec!["WARNING".to_string()],
        "no tip named: not the foreign-tip case"
    );
}

/// R5 — the copy is refused as ours, but `lastChk` asked right after shows something else: no id,
/// no acceptance. A later pass whose `lastChk` shows our document accepts it.
#[tokio::test]
async fn r5_a_duplicate_refusal_without_our_document_in_lastchk_keeps_the_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, first_signed) =
        accept_first_hold_second(&app, &tax, Send::LostButTaken("SFN-2")).await;
    let own = hex(&held_hash(app.db(), 2).await);

    let_the_window_pass(app.db()).await;
    tax.script_last(Ok(ack("SFN-1", first_signed)));
    tax.will(Send::RefuseDuplicate(own));
    tax.script_last(Ok(ack(
        "FOREIGN-1",
        attached_cms(b"<RQ>someone else's check</RQ>"),
    )));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::DuplicateNotShown {
            after: Box::new(KeepReason::Foreign {
                actual_id: "FOREIGN-1".into()
            })
        })
    );
    assert_hold_untouched(&app, 2, res).await;

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
}

/// R6 — the resend is never answered: the sends stop at three in total (the first included); the
/// passes after that ask `lastChk` only.
#[tokio::test]
async fn r6_unanswered_resends_stop_at_three_wire_attempts_in_total() {
    assert_eq!(HELD_RESEND_MAX_WIRE_ATTEMPTS, 3, "change it knowingly");
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    for _ in 0..2 {
        let_the_window_pass(app.db()).await;
        tax.will(Send::LostNotTaken);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
            ),
            "{:?}",
            r.outcome
        );
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before + 2);
    for _ in 0..2 {
        let lasts = tax.last_calls();
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 })
        );
        assert_eq!(tax.last_calls() - lasts, 1, "lastChk only");
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before + 2, "no fourth wire attempt");
    let sends = real_sends(app.db(), 2).await;
    assert_eq!(sends.len(), 3, "{sends:?}");
    assert!(
        sends.iter().all(|(h, k)| *h == sends[0].0 && k.is_some()),
        "every attempt carries the same bytes and is closed: {sends:?}"
    );
}

/// R6b — the result record of a resend that got no answer says what failed (the transport's own
/// words), carries no code, and is a WARNING.
#[tokio::test]
async fn r6b_an_unanswered_resend_is_recorded_with_what_failed() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;

    let_the_window_pass(app.db()).await;
    tax.will(Send::LostNotTaken);
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::ResendUnanswered {
            detail: "connection reset before the request arrived".into(),
        })
    );
    assert_hold_untouched(&app, 2, res).await;
    let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
    assert_eq!(result.len(), 1, "{result:?}");
    let p = payload(&result[0]);
    assert_eq!(p["verdict"], "Unanswered");
    assert_eq!(
        p["text"], "connection reset before the request arrived",
        "what failed is on the record: {p}"
    );
    assert_eq!(p["code"], serde_json::Value::Null, "{p}");
    assert_eq!(
        severities(app.db(), HELD_RESEND_RESULT_EVENT).await,
        vec!["WARNING".to_string()]
    );
}

/// R7 — another refusal on the resend, or an OK without an id: the hold stays.
#[tokio::test]
async fn r7_another_refusal_or_an_ok_without_an_id_keeps_the_hold() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;

    let_the_window_pass(app.db()).await;
    tax.will(Send::Refuse(-3, "ERROR_SAVE"));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::ResendRefused {
            code: Some(-3),
            detail: "ERROR_SAVE".into(),
        })
    );
    assert_hold_untouched(&app, 2, res).await;

    let_the_window_pass(app.db()).await;
    tax.will(Send::AcceptWithoutId);
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::ResendRefused {
            code: None,
            detail: "answered OK without a fiscal number".into(),
        })
    );
    assert_hold_untouched(&app, 2, res).await;
    let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
    assert_eq!(result.len(), 2);
    assert_eq!(payload(&result[0])["verdict"], "Refused");
    assert_eq!(payload(&result[1])["verdict"], "Refused");
}

/// R7b — the result record of a refused resend carries the tax service's code and its words; an OK
/// without an id carries no code and the reason it is not an acceptance.
#[tokio::test]
async fn r7b_a_refused_resend_is_recorded_with_its_code_and_text() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let _ = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;

    let_the_window_pass(app.db()).await;
    tax.will(Send::Refuse(-3, "ERROR_SAVE"));
    let _ = resolve(&app, &tax).await.expect("a hold rests");
    let_the_window_pass(app.db()).await;
    tax.will(Send::AcceptWithoutId);
    let _ = resolve(&app, &tax).await.expect("a hold rests");

    let result = audits(app.db(), HELD_RESEND_RESULT_EVENT).await;
    assert_eq!(result.len(), 2, "{result:?}");
    let (refused, without_id) = (payload(&result[0]), payload(&result[1]));
    assert_eq!(refused["verdict"], "Refused");
    assert_eq!(refused["code"], -3, "{refused}");
    assert_eq!(
        refused["text"], "ERROR_SAVE",
        "the tax service's words are on the record: {refused}"
    );
    assert_eq!(without_id["verdict"], "Refused");
    assert_eq!(without_id["code"], serde_json::Value::Null, "{without_id}");
    assert_eq!(
        without_id["text"], "answered OK without a fiscal number",
        "{without_id}"
    );
}

/// R8 — the gates run before the arm: a `SHIFT_CLOSE` and a restored (NC-03) hold are not sent
/// again even when the latest check is their predecessor. (The other keep reasons: t3.)
#[tokio::test]
async fn r8a_a_held_shift_document_is_not_sent_again() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    sqlx::query(
        "UPDATE fiscal_documents SET doc_type = 'SHIFT_CLOSE' WHERE fiscal_number = ? AND lnd = 2",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let sends_before = tax.sends();
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(r.outcome, HeldOutcome::NotEligible { .. }),
        "{:?}",
        r.outcome
    );
    assert_eq!(tax.sends(), sends_before, "zero sends");
    assert_hold_untouched(&app, 2, res).await;
}

#[tokio::test]
async fn r8b_a_hold_restored_by_the_nc03_boot_rebuild_is_not_sent_again() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         VALUES ('node_state', ?, 'BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED', 'CRITICAL', ?)",
    )
    .bind(FN)
    .bind(serde_json::json!({ "restored_reservation_id": hex(&res) }).to_string())
    .execute(app.db())
    .await
    .unwrap();
    let sends_before = tax.sends();
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(r.outcome, HeldOutcome::NotEligible { .. }),
        "{:?}",
        r.outcome
    );
    assert_eq!(tax.sends(), sends_before, "zero sends");
    assert_hold_untouched(&app, 2, res).await;
}

/// R8 — an OFFLINE-origin hold whose latest check is its predecessor is not sent again unless it
/// is a drain hold: since slice E2 a transient hold of the drain is the resolver's
/// (`tests/drain_hold_auto_resend.rs`), so the hold here is made one OUTSIDE the session being
/// delivered (its session made `CLOSED`: not the register's live session — since bd
/// `PRRO_GATE-e69` step 3 an `OPEN` session is the drain hold's too, after an interrupted drain).
/// The permit itself does not apply the online seed rule to it.
#[tokio::test]
async fn r8c_an_offline_origin_hold_is_not_sent_again() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    let tax = TaxService::new();
    tax.will(Send::Accept("SFN-0"));
    sell(&app, &tax, 1).await.expect("an online sale first");
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    let out = sell(&app, &tax, 2).await.expect("offline sale");
    assert_eq!(
        out.document_state,
        prro::db::models::enums::DocState::OfflineLocalAck
    );
    prro::services::offline_sync::return_online_probe::run_tick_for_fn(
        app.db(),
        tax.as_ref(),
        FN,
        &fn_sign(),
    )
    .await
    .expect("return-online probe");
    tax.will(Send::Accept("SFN-BEGIN"));
    tax.will(Send::LostNotTaken);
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
    sqlx::query(
        "UPDATE offline_sessions SET state = 'CLOSED' WHERE fiscal_number = ? AND state = 'DRAINING'",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let (offline_no, prev): (Option<i64>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT offline_fiscal_no, previous_hash FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'SENDING'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .expect("one document rests SENDING");
    assert!(offline_no.is_some(), "the held document is offline-origin");
    let prev = prev.expect("the held document chains from a predecessor");
    // What `lastChk` shows when the copy was not taken: the predecessor's own signed bytes.
    let pred_signed: Vec<u8> = sqlx::query_scalar(
        "SELECT df.content FROM document_files df JOIN fiscal_documents fd \
           ON fd.document_id = df.document_id \
         WHERE fd.fiscal_number = ? AND fd.unsigned_xml_sha256 = ? AND df.kind = 'SIGNED_XML'",
    )
    .bind(FN)
    .bind(&prev)
    .fetch_one(app.db())
    .await
    .expect("the predecessor is a document of ours");
    let res = pending_reservation(app.db()).await.expect("held");
    let sends_before = tax.sends();

    tax.script_last(Ok(ack("SFN-PRED", pred_signed)));
    let_the_window_pass(app.db()).await;
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::ResendNotPermitted {
            why: ResendRefused::OfflineOrigin.to_string()
        }),
        "the permit refuses an offline-origin document"
    );
    assert_eq!(tax.sends(), sends_before, "zero sends");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    assert_eq!(pending_reservation(app.db()).await, Some(res));
    assert!(audits(app.db(), HELD_RESEND_INTENT_EVENT).await.is_empty());
    assert_eq!(r.wire_attempts, 1, "no attempt recorded for the refusal");

    // The permit itself, asked directly (no gap, the same bytes): refused for the origin.
    let stored = stored_envelope_hash(app.db(), res).await;
    assert!(matches!(
        authorize(app.db(), res, stored, HELD_RESEND_MAX_WIRE_ATTEMPTS).await,
        Err(ResendRefused::OfflineOrigin)
    ));
}

/// R9 — `authorize_resend` refuses outside a resting transient hold, on other bytes, on a moved
/// seed and on a spent budget; one fresh hold per irreversible case.
#[tokio::test]
async fn r9_authorize_resend_refuses_outside_a_resting_hold() {
    // Every permitted call below spends an attempt (it records the trace row), so the cases that
    // are not about the budget run with a large one.
    let max = 100;

    // One hold, the reversible cases.
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let stored = stored_envelope_hash(app.db(), res).await;
    // The budget counts the first send: one attempt used.
    assert!(matches!(
        authorize(app.db(), res, stored, 1).await,
        Err(ResendRefused::AttemptsSpent { used: 1, max: 1 })
    ));
    let permit = authorize(app.db(), res, stored, 2)
        .await
        .expect("a resting hold, the same bytes, one attempt left: permitted");
    assert_eq!(permit.reservation_id(), res);
    assert_eq!(permit.envelope_hash(), &stored);
    assert_eq!(permit.wire_attempt(), 2);
    // Minting the permit spent the attempt: its trace row exists, and the budget of two is gone.
    let sends = real_sends(app.db(), 2).await;
    assert_eq!(sends.len(), 2, "{sends:?}");
    assert_eq!(
        sends[1],
        (stored.to_vec(), None),
        "the permit's own, open row"
    );
    assert_eq!(permit.attempt_no(), 2);
    assert!(matches!(
        authorize(app.db(), res, stored, 2).await,
        Err(ResendRefused::AttemptsSpent { used: 2, max: 2 })
    ));
    // The minimum gap: the newest attempt (the permit's, just recorded) is too young…
    match authorize_with_gap(app.db(), res, stored, max, 1000).await {
        Err(ResendRefused::TooSoon { wait_secs }) => {
            assert!((1..=1000).contains(&wait_secs), "{wait_secs}")
        }
        other => panic!("expected TooSoon: {other:?}"),
    }
    assert_eq!(
        real_sends(app.db(), 2).await.len(),
        2,
        "a refusal records nothing"
    );
    // …and old enough once the window has passed.
    let_the_window_pass(app.db()).await;
    assert!(
        authorize_with_gap(app.db(), res, stored, max, HELD_RESEND_MIN_GAP_SECS)
            .await
            .is_ok()
    );
    let mut other = stored;
    other[0] ^= 1;
    assert!(matches!(
        authorize(app.db(), res, other, max).await,
        Err(ResendRefused::BytesDiffer)
    ));
    // Scope: a document type the resolver does not resolve.
    for doc_type in ["SHIFT_CLOSE", "SELL"] {
        sqlx::query("UPDATE fiscal_documents SET doc_type = ? WHERE fiscal_number = ? AND lnd = 2")
            .bind(doc_type)
            .bind(FN)
            .execute(app.db())
            .await
            .unwrap();
        let permitted = authorize(app.db(), res, stored, max).await;
        if doc_type == "SELL" {
            assert!(permitted.is_ok(), "{permitted:?}");
        } else {
            assert!(
                matches!(permitted, Err(ResendRefused::NotResendableType { .. })),
                "{permitted:?}"
            );
        }
    }
    // The node seed moved away from the document's predecessor.
    let seed_before = seed(app.db()).await;
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(vec![0x5Au8; 32])
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::SeedMoved)
    ));
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(seed_before)
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    assert!(authorize(app.db(), res, stored, max).await.is_ok());
    // The active pointer no longer names the reservation.
    sqlx::query(
        "UPDATE node_state SET active_delivery_reservation_id = NULL WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::NotHeld)
    ));
    sqlx::query("UPDATE node_state SET active_delivery_reservation_id = ? WHERE fiscal_number = ?")
        .bind(&res[..])
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    assert!(authorize(app.db(), res, stored, max).await.is_ok());
    // The document no longer rests SENDING (the reservation still pending and active).
    for state in ["ERROR_RETRYABLE", "SENDING"] {
        sqlx::query("UPDATE fiscal_documents SET state = ? WHERE fiscal_number = ? AND lnd = 2")
            .bind(state)
            .bind(FN)
            .execute(app.db())
            .await
            .unwrap();
        let permitted = authorize(app.db(), res, stored, max).await;
        if state == "SENDING" {
            assert!(permitted.is_ok(), "{permitted:?}");
        } else {
            assert!(
                matches!(permitted, Err(ResendRefused::NotHeld)),
                "{permitted:?}"
            );
        }
    }
    // Scope: a hold the NC-03 boot rebuild restored is the operator's.
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         VALUES ('node_state', ?, 'BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED', 'CRITICAL', ?)",
    )
    .bind(FN)
    .bind(serde_json::json!({ "restored_reservation_id": hex(&res) }).to_string())
    .execute(app.db())
    .await
    .unwrap();
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::RestoredHold)
    ));
    // A newer generation (the reservation is no longer the current authority).
    sqlx::query(
        "UPDATE node_state SET delivery_generation = delivery_generation + 1 \
         WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::NotHeld)
    ));
    assert_eq!(tax.sends(), 2, "two sales; authorize_resend never sends");

    // APPLIED (the document still SENDING): refused on the apply state alone.
    let (_dir2, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let stored = stored_envelope_hash(app.db(), res).await;
    sqlx::query("UPDATE delivery_reservation SET apply_state = 'APPLIED' WHERE reservation_id = ?")
        .bind(&res[..])
        .execute(app.db())
        .await
        .unwrap();
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "SENDING");
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::NotHeld)
    ));

    // An operator ruling first: refused, and the resolver finds nothing to send.
    let (_dir3, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let stored = stored_envelope_hash(app.db(), res).await;
    {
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
            OperatorResolution::NotAccepted,
            &v,
        )
        .await
        .expect("the operator rules first");
    }
    let sends_before = tax.sends();
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::NotHeld)
    ));
    assert!(resolve(&app, &tax).await.is_none());
    assert_eq!(tax.sends(), sends_before, "no send after a ruling");

    // Another routing class (a `-12` hold).
    let (_dir4, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) =
        accept_first_hold_second(&app, &tax, Send::RefuseDuplicate("ab".repeat(32))).await;
    let stored = stored_envelope_hash(app.db(), res).await;
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::NotHeld)
    ));

    // Not yet an observed outcome (the call is still CALL_STARTED: crashed, before the start).
    let (_dir5, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    tax.will(Send::TakenThenCrash("SFN-1"));
    crash_inside_the_call(&tax, sell(&app, &tax, 1)).await;
    let res: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation WHERE state = 'CALL_STARTED'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    let res: [u8; 16] = res.as_slice().try_into().unwrap();
    let stored = stored_envelope_hash(app.db(), res).await;
    assert!(matches!(
        authorize(app.db(), res, stored, max).await,
        Err(ResendRefused::NotHeld)
    ));
}

/// R9 — the stored signed file no longer hashes to the first send's envelope: nothing is sent, the
/// hold stays, and ONE critical audit row says why (not one per pass).
#[tokio::test]
async fn r9b_other_stored_bytes_are_never_sent_and_are_reported_once() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    sqlx::query(
        "UPDATE document_files SET content = ? WHERE kind = 'SIGNED_XML' AND document_id = \
         (SELECT document_id FROM fiscal_documents WHERE fiscal_number = ? AND lnd = 2)",
    )
    .bind(attached_cms(b"<CHECK>other bytes</CHECK>"))
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let sends_before = tax.sends();
    for _ in 0..2 {
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendNotPermitted {
                why: ResendRefused::BytesDiffer.to_string()
            })
        );
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before, "zero sends");
    assert_eq!(
        real_sends(app.db(), 2).await.len(),
        1,
        "no attempt recorded"
    );
    let critical: Vec<String> =
        sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ? AND entity_id = ?")
            .bind(HELD_RESEND_BYTES_DIFFER_EVENT)
            .bind(hex(&res))
            .fetch_all(app.db())
            .await
            .unwrap();
    assert_eq!(critical, vec!["CRITICAL".to_string()]);
}

/// R10 — the gateway goes down inside the resend: the hold is intact after the start (which sends
/// nothing), and the next pass accepts it by `lastChk`, with no further send.
#[tokio::test]
async fn r10_a_crash_inside_the_resend_is_resolved_by_lastchk_after_the_start() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    let_the_window_pass(app.db()).await;
    tax.will(Send::TakenThenCrash("SFN-2"));
    // The resend never returns.
    crash_inside_the_call(&tax, resolve(&app, &tax)).await;
    assert_eq!(tax.sends(), sends_before + 1);
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "SENDING");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    assert_eq!(pending_reservation(app.db()).await, Some(res));

    // The start: boot reconciliation, no wire.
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
    assert_eq!(tax.sends(), sends_before + 1, "the start never sends");
    assert_eq!(doc_state_by_lnd(app.db(), 2).await, "SENDING");
    assert_eq!(node_mode(app.db()).await, "STOP_MODE");
    assert_eq!(pending_reservation(app.db()).await, Some(res));

    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(
        tax.sends(),
        sends_before + 1,
        "accepted by lastChk, no send"
    );
    assert_eq!(
        real_sends(app.db(), 2).await.len(),
        2,
        "the crashed resend counts as an attempt; nothing beyond it"
    );
}

/// The resend door: other bytes, or any other binding component, are refused before the wire; the
/// same bytes under the same binding reach it once.
#[tokio::test]
async fn the_resend_door_refuses_other_bytes_and_another_binding_before_the_wire() {
    use prro_domain::delivery::{
        CapabilityProfileVersion, DpsProtocolBinding, DpsProtocolId, EndpointConfigRevision,
        ProtocolContractVersion,
    };
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let stored = stored_envelope_hash(app.db(), res).await;
    let first = tax.envelopes().last().cloned().expect("the first send");
    assert_eq!(first.wire_hash(), stored);
    let binding = DpsProtocolBinding {
        protocol_id: DpsProtocolId::FscoZzd,
        contract_version: ProtocolContractVersion(1),
        capability_profile_version: None,
        endpoint_config_revision: None,
    };
    // Each permit spends an attempt (its trace row); this test mints six.
    let max = 100;
    let sends_before = tax.sends();

    let mut other = first.clone();
    other.local_number += 1;
    let permit = authorize(app.db(), res, stored, max).await.unwrap();
    assert!(matches!(
        resubmit_held_for_testing(tax.as_ref(), &binding, permit, other).await,
        Err(SubmitRefused::EnvelopeRebind)
    ));
    let wrong_bindings = [
        DpsProtocolBinding {
            protocol_id: DpsProtocolId::EvpzDps,
            ..binding.clone()
        },
        DpsProtocolBinding {
            contract_version: ProtocolContractVersion(2),
            ..binding.clone()
        },
        DpsProtocolBinding {
            capability_profile_version: Some(CapabilityProfileVersion(1)),
            ..binding.clone()
        },
        DpsProtocolBinding {
            endpoint_config_revision: Some(EndpointConfigRevision(1)),
            ..binding.clone()
        },
    ];
    for wrong in wrong_bindings {
        let permit = authorize(app.db(), res, stored, max).await.unwrap();
        assert!(
            matches!(
                resubmit_held_for_testing(tax.as_ref(), &wrong, permit, first.clone()).await,
                Err(SubmitRefused::BindingMismatch)
            ),
            "{wrong:?}"
        );
    }
    assert_eq!(
        tax.sends(),
        sends_before,
        "a refused door makes no wire call"
    );

    tax.will(Send::Accept("SFN-2"));
    let permit = authorize(app.db(), res, stored, max).await.unwrap();
    let answer = resubmit_held_for_testing(tax.as_ref(), &binding, permit, first)
        .await
        .expect("the door opens")
        .expect("answered");
    assert_eq!(answer.id, "SFN-2");
    assert_eq!(tax.sends(), sends_before + 1);
}

/// R10 (not taken) — the resend dies inside the call and the tax service never took it. After the
/// start (whose orphan scanner closes the open attempt) the next pass sends again, within the budget.
#[tokio::test]
async fn r10b_a_resend_that_died_untaken_is_closed_at_the_start_and_sent_again_within_the_budget() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    let_the_window_pass(app.db()).await;
    tax.will(Send::HangNotTaken);
    let crashed =
        tokio::time::timeout(std::time::Duration::from_millis(500), resolve(&app, &tax)).await;
    assert!(crashed.is_err(), "the resend never returned");
    let sends = real_sends(app.db(), 2).await;
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].1, None, "the resend's attempt is open");

    // Time passes, then the start.
    let_the_window_pass(app.db()).await;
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
    assert_eq!(tax.sends(), sends_before + 1, "the start never sends");
    assert_eq!(
        real_sends(app.db(), 2).await[1].1.as_deref(),
        Some("SYSTEM_CRASH"),
        "the boot orphan scanner closed the dead attempt"
    );
    assert_hold_untouched(&app, 2, res).await;

    tax.will(Send::Accept("SFN-2"));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(tax.sends(), sends_before + 2);
    assert_eq!(real_sends(app.db(), 2).await.len(), 3, "the third and last");
}

/// R11 — no resend while the previous attempt may still be in flight at the tax service (its wire
/// start younger than `HELD_RESEND_MIN_GAP_SECS`); nothing is recorded for such a pass. And the
/// probe's own record is refreshed by the first `lastChk` after each resend. (`check-held` runs this
/// same core, `App::resolve_held_for_fn`, as the service's tick does.)
#[tokio::test]
async fn r11_no_resend_inside_the_window_of_the_previous_attempt() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    for _ in 0..2 {
        let r = resolve(&app, &tax).await.expect("a hold rests");
        match r.outcome {
            HeldOutcome::Kept(KeepReason::ResendTooSoon { wait_secs }) => {
                assert!(
                    (1..=HELD_RESEND_MIN_GAP_SECS).contains(&wait_secs),
                    "{wait_secs}"
                )
            }
            other => panic!("expected ResendTooSoon: {other:?}"),
        }
        assert_eq!(r.wire_attempts, 1);
        assert_eq!(r.last_resend_verdict, None);
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before, "zero sends inside the window");
    assert_eq!(real_sends(app.db(), 2).await.len(), 1, "nothing recorded");
    assert!(audits(app.db(), HELD_RESEND_INTENT_EVENT).await.is_empty());
    assert_eq!(audits(app.db(), "HELD_TRANSIENT_PROBE").await.len(), 1);

    // After the window: one resend, unanswered…
    let_the_window_pass(app.db()).await;
    tax.will(Send::LostNotTaken);
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
        ),
        "{:?}",
        r.outcome
    );
    assert_eq!(r.wire_attempts, 2);
    assert_eq!(r.last_resend_verdict.as_deref(), Some("Unanswered"));
    // …and right after it, inside ITS window again — but the probe's record is new knowledge.
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendTooSoon { .. })
        ),
        "{:?}",
        r.outcome
    );
    assert_eq!(tax.sends(), sends_before + 1);
    let probes = audits(app.db(), "HELD_TRANSIENT_PROBE").await;
    assert_eq!(
        probes.len(),
        2,
        "the first lastChk after the resend is recorded: {probes:?}"
    );
    assert_eq!(payload(&probes[1])["wire_attempts"], 2);

    let_the_window_pass(app.db()).await;
    tax.will(Send::Accept("SFN-2"));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-2".into(),
            document_state: "ACK".into(),
        }
    );
}

/// R12 — an operator's "not accepted" is refused while a RESEND is inside its window (the tax
/// service may still take it, and no `lastChk` has been asked since); allowed once it has passed.
/// With only the first attempt a ruling is as before (r9: the ruling on a fresh hold).
#[tokio::test]
async fn r12_not_accepted_waits_out_the_window_of_a_resend() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };

    let_the_window_pass(app.db()).await;
    tax.will(Send::LostNotTaken);
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
        ),
        "{:?}",
        r.outcome
    );

    // Sixty seconds into the resend's window (to the millisecond — see `age_newest_send`).
    age_newest_send(app.db(), 2, "60.5").await;
    let refused = prro::admin::resolve_operator_pending_and_converge(
        app.db(),
        FN,
        res,
        OperatorResolution::NotAccepted,
        &v,
    )
    .await
    .expect_err("refused inside the resend's window");
    assert!(
        format!("{refused:?}").contains("still inside its window"),
        "{refused:?}"
    );
    assert!(
        format!("{refused:?}").contains("open=false"),
        "the refusal says the resend was answered (its row is closed): {refused:?}"
    );
    let wait = wait_named_in(&format!("{refused:?}"));
    assert!(
        (110..=120).contains(&wait),
        "the refusal names what is left of the window — 180 - 60 = 120 s (a slow runner may read \
         a few seconds less, never more): {wait}"
    );
    assert_hold_untouched(&app, 2, res).await;
    assert!(audits(app.db(), "OPERATOR_COMPLETION").await.is_empty());

    // The resend's row as a crash inside the call leaves it: OPEN. Time alone decides — once the
    // window has passed, an open row does not lock the operator out (the boot scanner closes such
    // a row only at a start, and only once it is a minute old).
    let reopened = sqlx::query(
        "UPDATE transport_trace SET completed_at = NULL, wire_call_started_at = NULL, \
                wire_call_finished_at = NULL, outcome_kind = NULL, server_status_code = NULL, \
                error_kind = NULL, error_message = NULL, retry_class = NULL \
         WHERE is_probe = 0 AND attempt_no = (SELECT MAX(attempt_no) FROM transport_trace \
                                              WHERE is_probe = 0)",
    )
    .execute(app.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(reopened, 1, "the resend's row is open again");
    let still = prro::admin::resolve_operator_pending_and_converge(
        app.db(),
        FN,
        res,
        OperatorResolution::NotAccepted,
        &v,
    )
    .await
    .expect_err("an open resend inside its window is refused too");
    assert!(
        format!("{still:?}").contains("still inside its window"),
        "{still:?}"
    );
    assert!(
        format!("{still:?}").contains("open=true"),
        "the refusal says the resend is still open: {still:?}"
    );

    let_the_window_pass(app.db()).await;
    prro::admin::resolve_operator_pending_and_converge(
        app.db(),
        FN,
        res,
        OperatorResolution::NotAccepted,
        &v,
    )
    .await
    .expect("allowed once the window has passed, the row still open");
    assert_eq!(
        doc_state_by_lnd(app.db(), 2).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
}

/// The `N` of "run check-held after N s" in a refused ruling.
fn wait_named_in(refusal: &str) -> i64 {
    refusal
        .split("run check-held after ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the refusal names the wait: {refusal}"))
}

/// R11 (the number) — a pass inside the window says how much of it is left: the newest attempt
/// sixty seconds old (to the millisecond) leaves 180 - 60 = 120 s. A slow runner may read a few
/// seconds less between the aging and the permit, never more.
#[tokio::test]
async fn r11b_too_soon_names_what_is_left_of_the_window() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    age_newest_send(app.db(), 2, "60.5").await;
    let r = resolve(&app, &tax).await.expect("a hold rests");
    match r.outcome {
        HeldOutcome::Kept(KeepReason::ResendTooSoon { wait_secs }) => assert!(
            (110..=120).contains(&wait_secs),
            "180 - 60 = 120 s left: {wait_secs}"
        ),
        other => panic!("expected ResendTooSoon: {other:?}"),
    }
    assert_eq!(tax.sends(), sends_before, "zero sends");
    assert_hold_untouched(&app, 2, res).await;
}

/// The signer payload of a canonical command, through the real ingress conversion.
async fn converted(app: &App, command: serde_json::Value) -> String {
    let command: prro::runtime::ingress::dto::CanonicalCommand =
        serde_json::from_value(command).expect("the command parses");
    prro::runtime::ingress::convert::convert_to_signer_payload(
        &command,
        FN,
        app.db(),
        app.db_secure(),
    )
    .await
    .expect("the command converts")
    .payload_json
}

/// A document of type `op` with the given signer payload through the write path.
async fn run_command(
    app: &App,
    tax: &TaxService,
    op: &str,
    payload: String,
    total_kop: i64,
) -> Result<FiscalOutcome, prro::runtime::ingress::seam::FiscalError> {
    let idempotency_key = format!("idem-{op}");
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let sha: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
    inbox::insert(
        app.db(),
        &NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: idempotency_key.clone(),
            payload_json: payload.clone(),
            payload_sha256_canonical: sha,
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some("2026-12-09T12:00:00Z".into()),
            total_sum_kop: Some(total_kop),
        },
    )
    .await
    .unwrap();
    let row = InboxRow {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key,
        status: "NEW".into(),
        payload_json: payload,
        payload_sha256_canonical: sha,
        correlation_id: None,
        received_at: "2026-12-09T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-09T12:00:00Z".into()),
        total_sum_kop: Some(total_kop),
    };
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

/// R13 — a RETURN (with its reference to the receipt it returns) and a service cash-in are sent
/// again byte for byte, every wire field, the cancel id included.
#[tokio::test]
async fn r13_a_return_and_a_service_in_are_sent_again_byte_for_byte() {
    // The return: the sale's signer payload (the form this file's sales use), returning the first
    // sale by its fiscal number.
    let mut return_payload: serde_json::Value = serde_json::from_str(SELL_PAYLOAD).unwrap();
    return_payload["return_check_number"] = serde_json::json!("SFN-1");
    let service_in_cmd = serde_json::json!({
        "schema_version": "1.0", "fiscal_number": FN, "command_type": "SERVICE_IN",
        "idempotency_key": "k-service-in", "cashier_id": null, "department": null,
        "return_check_number": null,
        "payload": {"direction": "SALE", "goods": [], "payments": [],
                    "totals": {"sale_kopecks": 10000, "return_kopecks": 0}}
    });
    for op in ["RETURN", "SERVICE_IN"] {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let (payload, total) = if op == "RETURN" {
            (return_payload.to_string(), TOTAL_KOP)
        } else {
            (converted(&app, service_in_cmd.clone()).await, 10000)
        };
        let tax = TaxService::new();
        tax.will(Send::Accept("SFN-1"));
        sell(&app, &tax, 1)
            .await
            .expect("the first sale is accepted");
        tax.will(Send::LostNotTaken);
        let out = run_command(&app, &tax, op, payload, total).await;
        let why: Vec<(String, String)> = sqlx::query_as(
            "SELECT event_type, COALESCE(event_payload_json, '') FROM audit_log \
             WHERE severity IN ('ERROR', 'CRITICAL', 'WARNING') ORDER BY audit_id",
        )
        .fetch_all(app.db())
        .await
        .unwrap();
        assert_eq!(
            doc_state_by_lnd(app.db(), 2).await,
            "SENDING",
            "{op} held: {out:?} {why:?}"
        );

        let_the_window_pass(app.db()).await;
        tax.will(Send::Accept("SFN-2"));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: "SFN-2".into(),
                document_state: "ACK".into(),
            },
            "{op}"
        );
        let env = tax.envelopes();
        let (first, again) = (&env[env.len() - 2], &env[env.len() - 1]);
        assert_eq!(
            first.wire_hash(),
            again.wire_hash(),
            "{op}: every wire field"
        );
        assert_eq!(first.check_sign, again.check_sign, "{op}: the signed bytes");
        if op == "RETURN" {
            assert_eq!(first.id_cancel, "SFN-1");
            assert_eq!(again.id_cancel, "SFN-1", "the resend keeps the reference");
        }
    }
}

/// The door compares the PERMIT's binding (the reservation's, as recorded at the first send) with the
/// port's. Production always binds contract version 1, so a permit whose reservation says 2 can only
/// be made by rebinding the row: the immutability trigger is lifted for that one UPDATE and restored
/// verbatim. The column itself accepts 2 (`CHECK (protocol_contract_version >= 1)`).
#[tokio::test]
async fn the_resend_door_refuses_a_permit_bound_to_another_contract_version() {
    use prro_domain::delivery::{DpsProtocolBinding, DpsProtocolId, ProtocolContractVersion};
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let first = tax.envelopes().last().cloned().expect("the first send");
    rebind_reservation(app.db(), res, "protocol_contract_version", 2).await;

    let stored = stored_envelope_hash(app.db(), res).await;
    let permit = authorize(app.db(), res, stored, 100)
        .await
        .expect("the hold is unchanged otherwise: permitted");
    let bound = permit.protocol_contract_version();
    let production_port = DpsProtocolBinding {
        protocol_id: DpsProtocolId::FscoZzd,
        contract_version: ProtocolContractVersion(1),
        capability_profile_version: None,
        endpoint_config_revision: None,
    };
    let sends_before = tax.sends();
    let answer = resubmit_held_for_testing(tax.as_ref(), &production_port, permit, first).await;
    assert!(
        matches!(answer, Err(SubmitRefused::BindingMismatch)),
        "{answer:?}"
    );
    assert_eq!(tax.sends(), sends_before, "refused before the wire");
    assert_eq!(bound, 2, "the permit carries the reservation's own binding");
}

/// Rewrite one binding column of the held reservation. Production binds the four components at the
/// first send (from the fixed production binding) and never changes them — the immutability
/// trigger forbids it — so a permit that differs from the port can only be made here: the trigger
/// is lifted for this one UPDATE and restored verbatim from `sqlite_master`. Every column accepts
/// the values used (`>= 1`).
async fn rebind_reservation(pool: &SqlitePool, res: [u8; 16], column: &str, value: i64) {
    let trigger: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master \
         WHERE type = 'trigger' AND name = 'delivery_reservation_immutable'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    // One connection, one transaction: the trigger is never missing for any other reader, and the
    // three statements cannot land on different pooled connections.
    let update = format!("UPDATE delivery_reservation SET {column} = ? WHERE reservation_id = ?");
    prro::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            sqlx::query("DROP TRIGGER delivery_reservation_immutable")
                .execute(&mut **tx)
                .await?;
            sqlx::query(&update)
                .bind(value)
                .bind(&res[..])
                .execute(&mut **tx)
                .await?;
            sqlx::query(&trigger).execute(&mut **tx).await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await
    .unwrap_or_else(|e| panic!("assertion: rebinding {column} failed: {e}"));
}

/// The two optional binding components. Today both sides are `None` everywhere: the production
/// port binding has `capability_profile_version: None, endpoint_config_revision: None`, and the
/// first send records exactly that on the reservation (asserted below). A reservation pinned to a
/// version / revision (`Some(1)`) must not be resent through a port that pins none.
#[tokio::test]
async fn the_resend_door_refuses_a_permit_pinned_to_a_capability_profile_or_endpoint_revision() {
    use prro_domain::delivery::{DpsProtocolBinding, DpsProtocolId, ProtocolContractVersion};
    let production_port = DpsProtocolBinding {
        protocol_id: DpsProtocolId::FscoZzd,
        contract_version: ProtocolContractVersion(1),
        capability_profile_version: None,
        endpoint_config_revision: None,
    };
    for column in ["capability_profile_version", "endpoint_config_revision"] {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
        let first = tax.envelopes().last().cloned().expect("the first send");
        let recorded: (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT capability_profile_version, endpoint_config_revision \
             FROM delivery_reservation WHERE reservation_id = ?",
        )
        .bind(&res[..])
        .fetch_one(app.db())
        .await
        .unwrap();
        assert_eq!(recorded, (None, None), "the first send pins neither");
        rebind_reservation(app.db(), res, column, 1).await;

        let stored = stored_envelope_hash(app.db(), res).await;
        let permit = authorize(app.db(), res, stored, 100)
            .await
            .expect("the hold is unchanged otherwise: permitted");
        let pinned = (
            permit.capability_profile_version(),
            permit.endpoint_config_revision(),
        );
        let sends_before = tax.sends();
        let answer = resubmit_held_for_testing(tax.as_ref(), &production_port, permit, first).await;
        assert!(
            matches!(answer, Err(SubmitRefused::BindingMismatch)),
            "{column}: {answer:?}"
        );
        assert_eq!(
            tax.sends(),
            sends_before,
            "{column}: refused before the wire"
        );
        let expected = if column == "capability_profile_version" {
            (Some(1), None)
        } else {
            (None, Some(1))
        };
        assert_eq!(
            pinned, expected,
            "{column}: the permit carries the reservation's own binding"
        );
    }
}

/// Set the newest real send of the `lnd`-th document to have started on the wire `secs` seconds
/// ago, to the millisecond (`%f`; `datetime(...)` would drop the fraction). The window is judged on
/// whole seconds (`CAST(... AS INTEGER)` of the age), so `gap + 0.5` reads as exactly `gap` for the
/// next half second — and floating-point noise in `julianday` cannot pull it below `gap`.
async fn age_newest_send(pool: &SqlitePool, lnd: i64, secs: &str) {
    let modifier = format!("-{secs} seconds");
    sqlx::query(
        "UPDATE transport_trace \
            SET started_at = strftime('%Y-%m-%d %H:%M:%f', 'now', ?), \
                wire_call_started_at = CASE WHEN wire_call_started_at IS NULL THEN NULL \
                    ELSE strftime('%Y-%m-%d %H:%M:%f', 'now', ?) END \
          WHERE is_probe = 0 \
            AND document_id = (SELECT document_id FROM fiscal_documents \
                                WHERE fiscal_number = ? AND lnd = ?) \
            AND attempt_no = (SELECT MAX(tt.attempt_no) FROM transport_trace tt \
                               WHERE tt.document_id = transport_trace.document_id \
                                 AND tt.is_probe = 0)",
    )
    .bind(&modifier)
    .bind(&modifier)
    .bind(FN)
    .bind(lnd)
    .execute(pool)
    .await
    .unwrap();
}

/// The resend window ends AT the gap: an attempt exactly `HELD_RESEND_MIN_GAP_SECS` old permits the
/// next one. The permit follows the UPDATE at once: if more than half a second passed in between,
/// the age would read `gap + 1` and a `>` mutant would merely survive that run — this test can only
/// ever fail in the mutant's direction.
#[tokio::test]
async fn r9c_a_resend_is_permitted_exactly_at_the_end_of_the_window() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let stored = stored_envelope_hash(app.db(), res).await;

    age_newest_send(app.db(), 2, &format!("{HELD_RESEND_MIN_GAP_SECS}.5")).await;
    let permitted = authorize_with_gap(app.db(), res, stored, 100, HELD_RESEND_MIN_GAP_SECS).await;
    assert!(
        permitted.is_ok(),
        "an attempt exactly the gap old no longer blocks the next: {permitted:?}"
    );
}

/// The operator's "not accepted" after a resend is allowed AT the end of the window: the newest
/// resend exactly `HELD_RESEND_MIN_GAP_SECS` old. The ruling follows the UPDATE at once: if more
/// than half a second passed in between, the age would read `gap + 1` and a `<=` mutant would merely
/// survive that run — this test can only ever fail in the mutant's direction.
#[tokio::test]
async fn r12b_not_accepted_is_allowed_exactly_at_the_end_of_a_resends_window() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let (ctx, sign) = view(&tax);
    let v = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let_the_window_pass(app.db()).await;
    tax.will(Send::LostNotTaken);
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert!(
        matches!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
        ),
        "{:?}",
        r.outcome
    );
    assert_eq!(real_sends(app.db(), 2).await.len(), 2, "a resend was made");

    age_newest_send(app.db(), 2, &format!("{HELD_RESEND_MIN_GAP_SECS}.5")).await;
    let ruled = prro::admin::resolve_operator_pending_and_converge(
        app.db(),
        FN,
        res,
        OperatorResolution::NotAccepted,
        &v,
    )
    .await;
    assert!(
        ruled.is_ok(),
        "a resend exactly the gap old no longer blocks the ruling: {ruled:?}"
    );
    assert_eq!(
        doc_state_by_lnd(app.db(), 2).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
}

/// The `document_id` of the `lnd`-th document.
async fn doc_id_by_lnd(pool: &SqlitePool, lnd: i64) -> prro::db::models::ids::DocumentId {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT document_id FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_one(pool)
    .await
    .unwrap();
    prro::db::models::ids::DocumentId::from_bytes(id.as_slice().try_into().unwrap())
}

/// `transport_trace::newest_send_tx` in its own transaction, as its callers read it.
async fn newest_send(
    pool: &SqlitePool,
    doc: prro::db::models::ids::DocumentId,
) -> Option<prro::db::repositories::transport_trace::NewestSend> {
    prro::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            Ok::<_, anyhow::Error>(
                prro::db::repositories::transport_trace::newest_send_tx(tx, doc).await?,
            )
        })
    })
    .await
    .unwrap()
}

/// `newest_send_tx` — the one read of a document's newest real send, shared by the resend permit
/// and the operator's not-accepted guard: how many real sends, whether the newest is still OPEN (no
/// completion), and nothing at all for a document with no real send (a probe is not a send).
#[tokio::test]
async fn newest_send_reads_the_newest_real_send_open_or_closed_and_ignores_probes() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let doc = doc_id_by_lnd(app.db(), 2).await;

    // The first send, answered (closed by its record transaction).
    let n = newest_send(app.db(), doc).await.expect("one real send");
    assert_eq!((n.sends, n.open), (1, false), "{n:?}");

    // A permit records the next attempt: an OPEN row (no completion yet).
    let stored = stored_envelope_hash(app.db(), res).await;
    let _permit = authorize(app.db(), res, stored, 100)
        .await
        .expect("permitted");
    let n = newest_send(app.db(), doc).await.expect("two real sends");
    assert_eq!((n.sends, n.open), (2, true), "{n:?}");

    // The same attempt once completed: closed.
    let closed = sqlx::query(
        "UPDATE transport_trace SET completed_at = CURRENT_TIMESTAMP, \
                wire_call_started_at = CURRENT_TIMESTAMP, \
                wire_call_finished_at = CURRENT_TIMESTAMP, outcome_kind = 'RETRYABLE_TRANSPORT' \
         WHERE document_id = ? AND is_probe = 0 AND completed_at IS NULL",
    )
    .bind(&doc.as_bytes()[..])
    .execute(app.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(closed, 1);
    let n = newest_send(app.db(), doc).await.expect("two real sends");
    assert_eq!((n.sends, n.open), (2, false), "{n:?}");

    // A document with no real send: nothing — and a probe row does not make one.
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    let (_dir2, app) = boot_app().await;
    seed_online_register(app.db()).await;
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    let tax = TaxService::new();
    sell(&app, &tax, 1).await.expect("an offline sale");
    let offline_doc = doc_id_by_lnd(app.db(), 1).await;
    assert_eq!(
        newest_send(app.db(), offline_doc).await,
        None,
        "no send yet"
    );
    prro::db::tx::with_immediate(app.db(), move |tx| {
        Box::pin(async move {
            prro::db::repositories::transport_trace::allocate_and_insert_tx(
                tx,
                offline_doc,
                prro::db::repositories::transport_trace::NewAttempt {
                    backend_profile_id: "b".into(),
                    transport_profile_id: "t".into(),
                    request_envelope_sha256: [0u8; 32],
                    is_probe: true,
                },
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await
    .unwrap();
    assert_eq!(
        newest_send(app.db(), offline_doc).await,
        None,
        "a probe row is not a send"
    );
}

// ─── The register's FIRST document held: nothing before it, and the tax service holds nothing ───
//
// "The tax service holds no document of this register" arrives in two shapes: `Err(NotFound)` (the
// test doubles' and the fuzzer's), and — what the real service answers — an OK with an empty id and
// an empty content. For a document that has no predecessor that answer IS its predecessor shown:
// the same stored bytes go again, under every rule of the resend arm. For any other held document
// it is a contradiction, and the hold is kept.

/// Both shapes of "no document of this register", each with its name.
fn no_document_answers() -> [(&'static str, Result<CheckAck, DpsError>); 2] {
    [
        ("NotFound", Err(DpsError::NotFound)),
        ("an empty OK", Ok(ack("", vec![]))),
    ]
}

/// A register whose very first document — a sale — is held after `first`.
async fn hold_the_first_document(app: &App, tax: &TaxService, first: Send) -> [u8; 16] {
    tax.will(first);
    let _ = sell(app, tax, 1).await;
    let res = pending_reservation(app.db())
        .await
        .expect("a PENDING_APPLY reservation holds the register");
    record_evidence_at_hold(app.db(), res).await;
    assert_hold_untouched(app, 1, res).await;
    assert_eq!(previous_hash(app.db(), 1).await, None, "no predecessor");
    assert_eq!(seed(app.db()).await, None, "the chain is at its start");
    res
}

async fn previous_hash(pool: &SqlitePool, lnd: i64) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT previous_hash FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// G1 — the first document lost on its way, the tax service holds nothing: one resend of the same
/// bytes, accepted with its id, and the register sells on.
#[tokio::test]
async fn g1_the_first_document_is_sent_again_when_the_tax_service_holds_nothing() {
    for (shape, nothing) in no_document_answers() {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        hold_the_first_document(&app, &tax, Send::LostNotTaken).await;

        let_the_window_pass(app.db()).await;
        tax.script_last(nothing);
        tax.will(Send::Accept("SFN-1"));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: "SFN-1".into(),
                document_state: "ACK".into(),
            },
            "{shape}"
        );
        assert_eq!(
            r.evidence.verdict,
            prro::services::reconciliation::held_evidence_probe::HeldVerdict::PeerHasNoChecks,
            "{shape}: the probe's record says what the tax service holds"
        );
        assert_eq!(
            tax.sends(),
            2,
            "{shape}: the first send and exactly one resend"
        );
        let env = tax.envelopes();
        assert_eq!(
            env[0].check_sign, env[1].check_sign,
            "{shape}: the same signed bytes"
        );
        let xml = prro_crypto::cms::signed_data::extract_econtent(&env[1].check_sign).unwrap();
        assert!(
            xml.windows(11).any(|w| w == b"<MAC></MAC>"),
            "{shape}: the first document's XML names no predecessor"
        );
        let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
        assert_eq!(payload(&auto[0])["proof"], "resend_answer", "{shape}");
        assert_eq!(node_mode(app.db()).await, "ONLINE", "{shape}");
        assert_eq!(
            seed(app.db()).await,
            Some(held_hash(app.db(), 1).await.to_vec()),
            "{shape}: the chain goes on from the document"
        );

        tax.will(Send::Accept("SFN-2"));
        sell(&app, &tax, 2).await.expect("the register sells on");
        assert_eq!(doc_state_by_lnd(app.db(), 2).await, "ACK", "{shape}");
    }
}

/// G2 — the first document was TAKEN and only its answer lost: `lastChk` shows it, the evidence
/// path accepts it, nothing is sent (the window has passed: only the verdict holds the resend
/// back).
#[tokio::test]
async fn g2_the_first_document_the_tax_service_holds_is_accepted_without_a_resend() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    hold_the_first_document(&app, &tax, Send::LostButTaken("SFN-1")).await;

    let_the_window_pass(app.db()).await;
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: "SFN-1".into(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(tax.sends(), 1, "nothing sent again");
    let auto = audits(app.db(), HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(payload(&auto[0])["proof"], "last_chk");
}

/// G3 — a held document WITH a predecessor, and the tax service says it holds nothing: its answer
/// is behind. Kept, nothing sent, in either shape.
#[tokio::test]
async fn g3_a_document_with_a_predecessor_is_kept_when_the_tax_service_holds_nothing() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();

    let_the_window_pass(app.db()).await;
    for (shape, nothing) in no_document_answers() {
        tax.script_last(nothing);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::NoChecks),
            "{shape}"
        );
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before, "nothing sent");
}

/// G4 — the first document's resend is bounded exactly as any other: nothing inside the window of
/// the newest attempt, one send per pass after it, three wire attempts in all.
#[tokio::test]
async fn g4_the_first_documents_resend_keeps_the_gap_and_the_three_attempts() {
    for shape in 0..2 {
        let nothing = || {
            let [not_found, empty] = no_document_answers();
            [not_found, empty].into_iter().nth(shape).unwrap().1
        };
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        let res = hold_the_first_document(&app, &tax, Send::LostNotTaken).await;

        for sent_so_far in 1..=2 {
            // Inside the window of the newest attempt.
            tax.script_last(nothing());
            let r = resolve(&app, &tax).await.expect("a hold rests");
            assert!(
                matches!(
                    r.outcome,
                    HeldOutcome::Kept(KeepReason::ResendTooSoon { .. })
                ),
                "shape {shape}: {:?}",
                r.outcome
            );
            assert_eq!(tax.sends(), sent_so_far, "shape {shape}: nothing sent");
            // After it: one send, lost again.
            let_the_window_pass(app.db()).await;
            tax.script_last(nothing());
            tax.will(Send::LostNotTaken);
            let r = resolve(&app, &tax).await.expect("a hold rests");
            assert!(
                matches!(
                    r.outcome,
                    HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
                ),
                "shape {shape}: {:?}",
                r.outcome
            );
            assert_hold_untouched(&app, 1, res).await;
        }
        let_the_window_pass(app.db()).await;
        tax.script_last(nothing());
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 }),
            "shape {shape}"
        );
        assert_eq!(tax.sends(), 3, "shape {shape}: no fourth wire attempt");
        assert_hold_untouched(&app, 1, res).await;
    }
}

/// G5 — the held document names no predecessor, but the register's ledger HOLDS an earlier issued
/// document (a ledger production does not write by itself; set by hand): a register with history
/// whose service says "nothing" — kept, nothing sent.
#[tokio::test]
async fn g5_no_predecessor_recorded_but_an_earlier_issued_document_is_kept() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();
    sqlx::query(
        "UPDATE fiscal_documents SET previous_hash = NULL WHERE fiscal_number = ? AND lnd = 2",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    // The seed follows it, so the resend's own seed check would let the document through.
    sqlx::query(
        "UPDATE node_state SET last_known_unsigned_xml_sha256 = NULL WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    let_the_window_pass(app.db()).await;
    for (shape, nothing) in no_document_answers() {
        tax.script_last(nothing);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::NoChecks),
            "{shape}"
        );
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before, "nothing sent");
}

/// G6 — "first" is the first ISSUED one: an earlier document the tax service refused (`REJECTED`,
/// never issued) is not history.
#[tokio::test]
async fn g6_an_earlier_refused_document_is_not_history() {
    for (shape, nothing) in no_document_answers() {
        let (_dir, app) = boot_app().await;
        seed_online_register(app.db()).await;
        let tax = TaxService::new();
        tax.will(Send::Refuse(-7, "ERROR_XML"));
        let _ = sell(&app, &tax, 1).await;
        assert_eq!(doc_state_by_lnd(app.db(), 1).await, "REJECTED", "fixture");
        tax.will(Send::LostNotTaken);
        let _ = sell(&app, &tax, 2).await;
        assert_eq!(doc_state_by_lnd(app.db(), 2).await, "SENDING", "fixture");
        assert_eq!(previous_hash(app.db(), 2).await, None, "fixture");

        let_the_window_pass(app.db()).await;
        tax.script_last(nothing);
        tax.will(Send::Accept("SFN-1"));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: "SFN-1".into(),
                document_state: "ACK".into(),
            },
            "{shape}"
        );
    }
}

/// A register whose first documents ever were issued offline (the session's BEGIN, two sales),
/// the link back, and the drain's tick meeting `sends`: the last of them leaves the held document.
async fn hold_in_the_first_drain(app: &App, tax: &TaxService, sends: Vec<Send>) {
    seed_online_register(app.db()).await;
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    for n in 1..=2 {
        sell(app, tax, n).await.expect("offline sale");
    }
    prro::services::offline_sync::return_online_probe::run_tick_for_fn(
        app.db(),
        tax,
        FN,
        &fn_sign(),
    )
    .await
    .expect("return-online probe");
    let held_lnd = sends.len() as i64;
    for s in sends {
        tax.will(s);
    }
    drain(app, tax).await;
    assert_eq!(node_mode(app.db()).await, "STOP_MODE", "the drain is held");
    assert_eq!(doc_state_by_lnd(app.db(), held_lnd).await, "SENDING");
    assert_eq!(previous_hash(app.db(), 1).await, None, "the first document");
}

async fn drain(app: &App, tax: &TaxService) {
    let (ctx, sign) = view(tax);
    let v = RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let _ = app.drain_offline_backlog_scheduled(FN, &v).await;
}

/// G7 — the same for a drain hold: the register's first document ever is the session's BEGIN, lost
/// on its way. It is sent again and accepted, and the drain delivers the rest. Later documents of
/// the backlog, issued after the held one, are not "earlier history".
#[tokio::test]
async fn g7_the_first_document_held_in_the_drain_is_sent_again_and_the_drain_goes_on() {
    for (shape, nothing) in no_document_answers() {
        let (_dir, app) = boot_app().await;
        let tax = TaxService::new();
        hold_in_the_first_drain(&app, &tax, vec![Send::LostNotTaken]).await;

        let_the_window_pass(app.db()).await;
        tax.script_last(nothing);
        tax.will(Send::Accept("SFN-BEGIN"));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: "SFN-BEGIN".into(),
                document_state: "SENT".into(),
            },
            "{shape}"
        );
        for id in ["SFN-S1", "SFN-S2", "SFN-END"] {
            tax.will(Send::Accept(id));
        }
        for _ in 0..3 {
            drain(&app, &tax).await;
        }
        assert_eq!(node_mode(app.db()).await, "ONLINE", "{shape}");
        let not_ack: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND state <> 'ACK'",
        )
        .bind(FN)
        .fetch_one(app.db())
        .await
        .unwrap();
        assert_eq!(not_ack, 0, "{shape}: every document delivered");
    }
}

/// G8 — a drain hold WITH a predecessor, and the tax service says it holds nothing: kept, and NOT
/// marked for a person — the answer is behind (`HELD_NEEDS_A_PERSON` is not written; reported as no
/// answer). The name is from before that rule.
#[tokio::test]
async fn g8_a_drain_hold_with_a_predecessor_is_marked_for_a_person() {
    for (shape, nothing) in no_document_answers() {
        let (_dir, app) = boot_app().await;
        let tax = TaxService::new();
        hold_in_the_first_drain(
            &app,
            &tax,
            vec![Send::Accept("SFN-BEGIN"), Send::LostNotTaken],
        )
        .await;
        let sends_before = tax.sends();

        let_the_window_pass(app.db()).await;
        tax.script_last(nothing);
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::NoChecks),
            "{shape}"
        );
        assert!(r.last_chk_not_asked, "{shape}: nothing was learnt");
        assert_eq!(tax.sends(), sends_before, "{shape}: nothing sent");
        assert_eq!(
            audits(app.db(), held_resolution::HELD_NEEDS_A_PERSON_EVENT)
                .await
                .len(),
            0,
            "{shape}: nobody is called"
        );
    }
}

/// G11 — a drain hold, and the tax service names an OLDER document of ours than the one before it:
/// its answer is behind, as in G8. A check that cannot be opened under that same number is no
/// answer at all. Either way the next answer, the predecessor, sends the document again.
#[tokio::test]
async fn g11_a_drain_hold_under_an_answer_behind_waits_and_is_then_sent_again() {
    for opens in [true, false] {
        let (_dir, app) = boot_app().await;
        let tax = TaxService::new();
        hold_in_the_first_drain(
            &app,
            &tax,
            vec![
                Send::Accept("SFN-BEGIN"),
                Send::Accept("SFN-S1"),
                Send::LostNotTaken,
            ],
        )
        .await;
        let sends_before = tax.sends();
        let begin = match opens {
            true => tax.envelopes()[0].check_sign.clone(),
            false => vec![0xDE; 64],
        };

        let_the_window_pass(app.db()).await;
        tax.script_last(Ok(ack("SFN-BEGIN", begin)));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(match opens {
                true => KeepReason::AnswerBehind {
                    actual_id: "SFN-BEGIN".into(),
                    reading: Reading::OwnBehind { lnd: 1 },
                },
                false => KeepReason::Unreadable {
                    actual_id: "SFN-BEGIN".into(),
                },
            }),
            "opens: {opens}"
        );
        assert!(r.last_chk_not_asked, "opens: {opens}");
        assert_eq!(tax.sends(), sends_before, "nothing sent");
        assert!(
            audits(app.db(), held_resolution::HELD_NEEDS_A_PERSON_EVENT)
                .await
                .is_empty(),
            "nobody is called"
        );

        // The real tax service's own answer: the predecessor.
        tax.will(Send::Accept("SFN-S2"));
        let r = resolve(&app, &tax).await.expect("the hold still rests");
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: "SFN-S2".into(),
                document_state: "SENT".into(),
            },
            "opens: {opens}"
        );
    }
}

/// G12 — a drain hold, and the tax service names a document of ours it cannot be explained by (one
/// ruled "not accepted", one that waits for a person, one never sent): a person's, as a foreign
/// check is — the row says which; a document that was never owed is its own Critical row, once.
#[tokio::test]
async fn g12_another_document_of_ours_is_a_persons_and_named() {
    for (state, superseded, reading) in [
        (
            "REQUIRES_MANUAL_RECONCILIATION",
            true,
            Reading::OwnRuledOut { lnd: 1 },
        ),
        (
            "REQUIRES_MANUAL_RECONCILIATION",
            false,
            Reading::OwnUndecided { lnd: 1 },
        ),
        ("ABORTED", false, Reading::OwnNeverOwed { lnd: 1 }),
    ] {
        let (_dir, app) = boot_app().await;
        let tax = TaxService::new();
        hold_in_the_first_drain(
            &app,
            &tax,
            vec![
                Send::Accept("SFN-BEGIN"),
                Send::Accept("SFN-S1"),
                Send::LostNotTaken,
            ],
        )
        .await;
        let sends_before = tax.sends();
        let begin = tax.envelopes()[0].check_sign.clone();
        // A ledger as it is after a ruling, or a stop, on an earlier document (set by hand).
        sqlx::query(
            "UPDATE fiscal_documents SET state = ?, \
                    chain_superseded_at = CASE WHEN ? THEN '2026-01-01T00:00:00Z' END \
             WHERE fiscal_number = ? AND lnd = 1",
        )
        .bind(state)
        .bind(superseded)
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();

        let_the_window_pass(app.db()).await;
        for _ in 0..2 {
            tax.script_last(Ok(ack("SFN-BEGIN", begin.clone())));
            let r = resolve(&app, &tax).await.expect("a hold rests");
            assert_eq!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::AnotherOfOurs {
                    actual_id: "SFN-BEGIN".into(),
                    reading,
                })
            );
            assert!(!r.last_chk_not_asked, "{reading:?}: an answer");
        }
        assert_eq!(tax.sends(), sends_before, "{reading:?}: nothing sent");
        let marks = audits(app.db(), held_resolution::HELD_NEEDS_A_PERSON_EVENT).await;
        assert_eq!(marks.len(), 1, "{reading:?}: marked for a person once");
        let kind = format!("{reading:?}");
        let kind = kind.split(' ').next().unwrap();
        assert!(marks[0].1.contains(kind), "{kind}: {}", marks[0].1);
        let never_owed = audits(app.db(), "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT").await;
        assert_eq!(
            never_owed.len(),
            usize::from(state == "ABORTED"),
            "{reading:?}"
        );
    }
}

/// G13 — the tax service refuses the QUESTION with a definite code: an answer (the interrupted
/// drain ends on it), the hold stays, nobody is called, one Error row names the code.
#[tokio::test]
async fn g13_a_refused_question_is_recorded_once_and_the_hold_stays() {
    let (_dir, app) = boot_app().await;
    let tax = TaxService::new();
    hold_in_the_first_drain(
        &app,
        &tax,
        vec![Send::Accept("SFN-BEGIN"), Send::LostNotTaken],
    )
    .await;
    let_the_window_pass(app.db()).await;
    for _ in 0..2 {
        tax.script_last(Err(DpsError::Server {
            code: -5,
            message: "ERROR_FN".into(),
        }));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::Indeterminate { .. })
            ),
            "{:?}",
            r.outcome
        );
        assert!(!r.last_chk_not_asked, "it answered");
    }
    let rows = audits(app.db(), "TAX_SERVICE_REFUSED_QUESTION").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(payload(&rows[0])["code"], -5);
    assert!(audits(app.db(), held_resolution::HELD_NEEDS_A_PERSON_EVENT)
        .await
        .is_empty());
}

/// G14 — the predecessor's id over a content nothing of ours has: read by the id (the predecessor),
/// and one Warning row says the two disagree.
#[tokio::test]
async fn g14_an_id_and_a_content_that_disagree_are_recorded_once() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let (res, _) = accept_first_hold_second(&app, &tax, Send::LostNotTaken).await;
    let sends_before = tax.sends();
    for _ in 0..2 {
        tax.script_last(Ok(ack("SFN-1", attached_cms(b"<RQ>not ours</RQ>"))));
        let r = resolve(&app, &tax).await.expect("a hold rests");
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::ResendTooSoon { .. })
            ),
            "the resend arm: {:?}",
            r.outcome
        );
        assert_hold_untouched(&app, 2, res).await;
    }
    assert_eq!(tax.sends(), sends_before, "nothing sent");
    let rows = audits(app.db(), "TAX_ANSWER_ID_CONTENT_DISAGREE").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(payload(&rows[0])["id_names_document_lnd"], 1);
}

/// G9 — the operator's «Передати ще раз» asks the same question with the same verdict: the
/// register's first document, refused by the tax service (a cause since removed), the service
/// still holding nothing — sent again and accepted; a document with a predecessor — refused, the
/// answer is behind.
#[tokio::test]
async fn g9_the_operators_resend_follows_the_same_rule() {
    use prro::services::reconciliation::delivery_retry::{retry_delivery, RetryError};
    use prro::services::time_budget::SystemClock;

    for (shape, nothing) in no_document_answers() {
        let (_dir, app) = boot_app().await;
        let tax = TaxService::new();
        hold_in_the_first_drain(&app, &tax, vec![Send::Refuse(-5, "ERROR_FN")]).await;
        let_the_window_pass(app.db()).await;
        tax.script_last(nothing);
        tax.will(Send::Accept("SFN-BEGIN"));
        let done = retry_delivery(
            app.db(),
            tax.as_ref(),
            &fn_sign(),
            FN,
            Some("operator"),
            &SystemClock,
        )
        .await
        .unwrap_or_else(|e| panic!("{shape}: {e}"));
        assert_eq!(done.server_fiscal_no, "SFN-BEGIN", "{shape}");
        assert_eq!(done.sent, Some(2), "{shape}: one resend");
    }
    for (shape, nothing) in no_document_answers() {
        let (_dir, app) = boot_app().await;
        let tax = TaxService::new();
        hold_in_the_first_drain(
            &app,
            &tax,
            vec![Send::Accept("SFN-BEGIN"), Send::Refuse(-5, "ERROR_FN")],
        )
        .await;
        let sends_before = tax.sends();
        let_the_window_pass(app.db()).await;
        tax.script_last(nothing);
        let refused = retry_delivery(
            app.db(),
            tax.as_ref(),
            &fn_sign(),
            FN,
            Some("operator"),
            &SystemClock,
        )
        .await
        .expect_err("a register with history");
        let RetryError::Refused(refused) = refused else {
            panic!("{shape}: {refused}");
        };
        assert_eq!(refused.code(), "DELIVERY_RETRY_ANSWER_BEHIND", "{shape}");
        assert!(
            refused
                .message()
                .contains("named no document of this register"),
            "{shape}: {}",
            refused.message()
        );
        assert_eq!(tax.sends(), sends_before, "{shape}: nothing sent");
    }
}

/// G10 — only an answer with neither an id nor a content is "no document". An id without a content
/// says the tax service holds SOMETHING: the first document is not sent again.
#[tokio::test]
async fn g10_an_id_without_content_is_not_no_document() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    let res = hold_the_first_document(&app, &tax, Send::LostNotTaken).await;

    let_the_window_pass(app.db()).await;
    tax.script_last(Ok(ack("SFN-1", vec![])));
    let r = resolve(&app, &tax).await.expect("a hold rests");
    assert_eq!(
        r.outcome,
        HeldOutcome::Kept(KeepReason::Unreadable {
            actual_id: "SFN-1".into()
        })
    );
    assert_eq!(tax.sends(), 1, "nothing sent");
    assert_hold_untouched(&app, 1, res).await;
}

// ─── The pure verdict ───

/// The resolver's verdict on `probe` for a held document of content `h` with `before` before it.
fn decide(h: &[u8; 32], before: Before, probe: &ProbeOutcome) -> Decision {
    let subject = Subject::Document {
        lnd: 2,
        server_fiscal_no: None,
        unsigned_xml_sha256: *h,
        previous_hash: None,
    };
    let ours = Ours {
        before,
        ..Ours::default()
    };
    let raw = Raw::from_probe(probe);
    let words = match probe {
        ProbeOutcome::TransportRetry { reason } | ProbeOutcome::DecodeEscalate { reason } => {
            Some(reason.clone())
        }
        ProbeOutcome::Unexpected { dps_error, .. } => Some(dps_error.clone()),
        _ => None,
    };
    held_resolution::decide(
        tax_answer::read(&raw, &subject, &ours),
        &Asked {
            raw,
            words,
            reply: None,
        },
    )
}

/// What the resolver does with every reading a check can have beside those of `decide_table`.
#[test]
fn decide_by_the_reading() {
    let asked = Asked::without_words(Raw::Check {
        id: "ID".into(),
        content: tax_answer::Content::Unopenable,
    });
    let of = |reading| match held_resolution::decide(reading, &asked) {
        Decision::Accept { .. } => "accept",
        Decision::Keep(KeepReason::AnswerBehind {
            actual_id,
            reading: named,
        }) => {
            assert_eq!((actual_id.as_str(), named), ("ID", reading));
            "behind"
        }
        Decision::Keep(KeepReason::AnotherOfOurs {
            actual_id,
            reading: named,
        }) => {
            assert_eq!((actual_id.as_str(), named), ("ID", reading));
            "a person's"
        }
        Decision::Keep(KeepReason::Indeterminate { .. }) => "no answer",
        Decision::Keep(KeepReason::Unreadable { .. }) => "unreadable",
        Decision::Keep(_) => "another",
    };
    for (reading, expected) in [
        (Reading::This, "accept"),
        (Reading::OwnBehind { lnd: 1 }, "behind"),
        (
            Reading::OwnRequest {
                state: RequestState::Superseded,
            },
            "behind",
        ),
        (
            Reading::OwnRequest {
                state: RequestState::Outstanding,
            },
            "a person's",
        ),
        (
            Reading::OwnRequest {
                state: RequestState::Granted,
            },
            "a person's",
        ),
        (
            Reading::OwnRequest {
                state: RequestState::ConfirmedLate,
            },
            "a person's",
        ),
        (
            Reading::OwnLater {
                lnd: 9,
                is_our_tip: true,
            },
            "a person's",
        ),
        (Reading::OwnRuledOut { lnd: 1 }, "a person's"),
        (Reading::OwnUndecided { lnd: 1 }, "a person's"),
        (Reading::OwnNeverOwed { lnd: 1 }, "a person's"),
        (Reading::SaysNothing(Why::Unopenable), "unreadable"),
        (Reading::SaysNothing(Why::Undecodable), "no answer"),
        (Reading::Refused { code: Some(-5) }, "no answer"),
        (Reading::NoAnswer, "no answer"),
    ] {
        assert_eq!(of(reading), expected, "{reading:?}");
    }
}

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
            ProbeOutcome::Match {
                ack: ack("", vec![]),
            },
            Decision::Keep(KeepReason::NoChecks),
        ),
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
                class: RetryClass::TransientRetry,
            },
            Decision::Keep(KeepReason::Indeterminate {
                reason: "-4".into(),
            }),
        ),
    ];
    let predecessor = Before::Element(ChainElement {
        hash: p,
        server_fiscal_no: None,
    });
    for (probe, expected) in rows {
        assert_eq!(
            decide(&h, predecessor.clone(), &probe),
            expected,
            "probe {probe:?}"
        );
    }
    // Genesis (no predecessor): the predecessor's content is foreign.
    for no_hash in [Before::Nothing, Before::Unknown] {
        assert_eq!(
            decide(&h, no_hash, &mismatch("ID-PREV", attached_cms(prev))),
            Decision::Keep(KeepReason::Foreign {
                actual_id: "ID-PREV".into()
            })
        );
    }
    // "No document of this register", in both shapes: the first document's predecessor; for a
    // document with history before it (a ledger that contradicts itself included) — NoChecks.
    for nothing in [
        ProbeOutcome::NotFound,
        ProbeOutcome::Match {
            ack: ack("", vec![]),
        },
    ] {
        assert_eq!(
            decide(&h, Before::Nothing, &nothing),
            Decision::Keep(KeepReason::NoChecksBeforeFirst)
        );
        assert_eq!(
            decide(&h, Before::Unknown, &nothing),
            Decision::Keep(KeepReason::NoChecks)
        );
    }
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
fn the_resend_window_is_the_longest_wire_deadline_plus_one_minute() {
    assert_eq!(
        HELD_RESEND_MIN_GAP_SECS, 180,
        "three minutes between a document's wire attempts (and before a not-accepted ruling \
         after a resend) — change it knowingly"
    );
    assert_eq!(
        HELD_RESEND_MIN_GAP_SECS,
        prro::config::DPS_REQUEST_TIMEOUT_MAX_SECONDS as i64 + 60,
        "the window is the longest per-call deadline production can run with, plus a minute: \
         raising that ceiling must be a conscious edit of this test"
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
