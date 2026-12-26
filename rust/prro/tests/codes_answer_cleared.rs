//! A lost answer to a request for offline codes (T=112) is CLEARED by asking the tax service.
//!
//! A code request is a link of the tax service's chain: once it is processed, the service's tip
//! is `sha256(request_xml)`. When its answer is lost after the service processed it, our seed is
//! behind the service's tip and the next document earns `-12`. The replenish service now records
//! the request's hash and the seed it was built on, and asks the service's latest check
//! (`lastChk`):
//!
//! - the request itself → the seed advances to its hash (CAS on the old seed), the
//!   `chain_seed_transitions` witness (`T112_CONFIRMED_LATE`), an Info
//!   `OFFLINE_CODES_REQUEST_CLEARED` `processed`; no codes;
//! - the seed it was built on → Info `not_processed`, nothing else moves;
//! - no answer, the seed moved since, anything else → nothing written, the ambiguity stays
//!   outstanding, and every later request settles it FIRST or is refused
//!   (`CODES_REQUEST_PENDING_CLEAR`).
//!
//! The tax service here is a stub with a real chain: it takes a document only when its previous
//! hash is its tip (else `-12`), a processed code request moves its tip to the request's hash, and
//! `lastChk` answers its latest check with the signed content — readable, because the register's
//! signer here builds a real attached CMS. Only the simulated tax service is ever asked.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
use prro::db::models::ids::{DocumentId, RequestId, ShiftId};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::node_state;
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::auto_replenish::{
    self, tick_for_register, Failure, Memory, Outcome, Settings,
};
use prro::services::offline_sync::offline_code_replenish::{
    OfflineCodeReplenishService, ReplenishError, RequestedBy,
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

/// The register's signer: what it sends can be read back by content, as the tax service
/// returns it from `lastChk`.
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

/// The register's key: a session with a real certificate, so the register can sign its own
/// question to the tax service (`build_fn_sign`).
fn signing_ctx() -> SigningContext {
    SigningContext {
        provider: Arc::new(AttachedCmsCrypto) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test(
            "operator-1".into(),
            [7u8; 32],
            TEST_CERT_DER.to_vec(),
        ),
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
}

fn hash_of_content(signed: &[u8]) -> [u8; 32] {
    let content = prro_crypto::cms::signed_data::extract_econtent(signed)
        .expect("the register signs an attached CMS");
    Sha256::digest(&content).into()
}

fn xml_of(signed: &[u8]) -> String {
    String::from_utf8(
        prro_crypto::cms::signed_data::extract_econtent(signed)
            .expect("the register signs an attached CMS"),
    )
    .expect("the request is text")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.to_string(),
        id_sign: vec![],
        data_sign,
    }
}

// ─── The tax service, with a chain ───

struct TaxService {
    pool: SqlitePool,
    /// Its chain tip: the hash of the last check it took.
    tip: Mutex<Option<[u8; 32]>>,
    /// Its latest check: id and the signed content.
    latest: Mutex<Option<(String, Vec<u8>)>>,
    codes_q: Mutex<VecDeque<Result<OfflineCodesResponse, DpsError>>>,
    /// Scripted `lastChk` answers, used before the latest check (e.g. an answer that never came).
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    /// Whether a code request whose answer is lost was PROCESSED.
    processes_lost: AtomicBool,
    /// Every code request it received, signed, in order.
    code_requests: Mutex<Vec<Vec<u8>>>,
    /// Another mover of the register's seed, ignoring the register's lease: the seed it writes
    /// during the next `lastChk`.
    move_seed_on_last_chk: Mutex<Option<[u8; 32]>>,
    sends: AtomicUsize,
    lasts: AtomicUsize,
    taken: AtomicUsize,
}

impl TaxService {
    fn new(pool: &SqlitePool) -> Self {
        Self {
            pool: pool.clone(),
            tip: Mutex::new(None),
            latest: Mutex::new(None),
            codes_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            processes_lost: AtomicBool::new(true),
            code_requests: Mutex::new(Vec::new()),
            move_seed_on_last_chk: Mutex::new(None),
            sends: AtomicUsize::new(0),
            lasts: AtomicUsize::new(0),
            taken: AtomicUsize::new(0),
        }
    }
    fn push_codes(&self, r: Result<OfflineCodesResponse, DpsError>) {
        self.codes_q.lock().unwrap().push_back(r);
    }
    fn push_last(&self, r: Result<CheckAck, DpsError>) {
        self.last_q.lock().unwrap().push_back(r);
    }
    fn lost_answers_are_processed(&self, processed: bool) {
        self.processes_lost.store(processed, Ordering::SeqCst);
    }
    fn code_request(&self, i: usize) -> Vec<u8> {
        self.code_requests.lock().unwrap()[i].clone()
    }
    fn code_request_count(&self) -> usize {
        self.code_requests.lock().unwrap().len()
    }
    fn lasts(&self) -> usize {
        self.lasts.load(Ordering::SeqCst)
    }
    /// The tax service finishes the `i`-th code request LATE — after the question that followed
    /// its lost answer: its tip and its latest check become that request.
    fn process_late(&self, i: usize) {
        let request = self.code_request(i);
        *self.tip.lock().unwrap() = Some(hash_of_content(&request));
        *self.latest.lock().unwrap() = Some((format!("T112-late-{i}"), request));
    }
}

/// Time passes beyond the gap after every loss so far: the `OFFLINE_CODES_REQUEST_AMBIGUOUS` rows'
/// time moves back by the gap + 1 s (it is judged by SQLite's clock). The held-resolver tests'
/// `let_the_window_pass` (`tests/held_send_auto_accept.rs`), the same shape on the row this gap
/// is measured from — no sleep.
async fn let_the_gap_pass(pool: &SqlitePool) {
    let back = format!(
        "-{} seconds",
        prro::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS + 1
    );
    sqlx::query(
        "UPDATE audit_log SET created_at = datetime(created_at, ?) \
         WHERE event_type = 'OFFLINE_CODES_REQUEST_AMBIGUOUS'",
    )
    .bind(&back)
    .execute(pool)
    .await
    .unwrap();
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.sends.fetch_add(1, Ordering::SeqCst);
        // The document on the wire: the register's one SENDING row (committed before the wire).
        let (prev, own): (Option<Vec<u8>>, Option<Vec<u8>>) = sqlx::query_as(
            "SELECT previous_hash, unsigned_xml_sha256 FROM fiscal_documents \
             WHERE fiscal_number = ? AND state = 'SENDING'",
        )
        .bind(FN)
        .fetch_one(&self.pool)
        .await
        .expect("exactly one document on the wire");
        let tip = *self.tip.lock().unwrap();
        if prev.as_deref() != tip.as_ref().map(|t| &t[..]) {
            return Err(DpsError::Server {
                code: -12,
                message: format!(
                    "ERROR_BAD_HASH_PREV  store {} chk {}",
                    hex(&tip.unwrap_or([0u8; 32])),
                    hex(prev.as_deref().unwrap_or(&[0u8; 32])),
                ),
            });
        }
        let n = self.taken.fetch_add(1, Ordering::SeqCst) + 1;
        let sfn = format!("SFN-{n}");
        let own: [u8; 32] = own
            .expect("a document on the wire has its hash")
            .try_into()
            .expect("32 bytes");
        *self.tip.lock().unwrap() = Some(own);
        *self.latest.lock().unwrap() = Some((sfn.clone(), envelope.check_sign));
        Ok(ack(&sfn, vec![]))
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
        self.lasts.fetch_add(1, Ordering::SeqCst);
        let moved = self.move_seed_on_last_chk.lock().unwrap().take();
        if let Some(seed) = moved {
            sqlx::query(
                "UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?",
            )
            .bind(&seed[..])
            .bind(FN)
            .execute(&self.pool)
            .await
            .expect("the other mover writes the seed");
        }
        let scripted = self.last_q.lock().unwrap().pop_front();
        if let Some(scripted) = scripted {
            return scripted;
        }
        let latest = self.latest.lock().unwrap().clone();
        match latest {
            Some((id, data_sign)) => Ok(ack(&id, data_sign)),
            None => Err(DpsError::NotFound),
        }
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("ping is not exercised here")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        unreachable!("status_rro is not exercised here")
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("not exercised here".into()))
    }
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.code_requests
            .lock()
            .unwrap()
            .push(envelope.check_sign.clone());
        let answer = self
            .codes_q
            .lock()
            .unwrap()
            .pop_front()
            .expect("codes_q empty");
        let processed = match &answer {
            Ok(_) => true,
            Err(DpsError::Transport(_)) => self.processes_lost.load(Ordering::SeqCst),
            Err(_) => false,
        };
        if processed {
            let n = self.code_request_count();
            *self.tip.lock().unwrap() = Some(hash_of_content(&envelope.check_sign));
            *self.latest.lock().unwrap() = Some((format!("T112-{n}"), envelope.check_sign));
        }
        answer
    }
}

fn lost() -> Result<OfflineCodesResponse, DpsError> {
    Err(DpsError::Transport("connection reset".into()))
}

fn no_answer() -> Result<CheckAck, DpsError> {
    Err(DpsError::Transport("connection reset".into()))
}

fn granted(first: usize, count: usize) -> Result<OfflineCodesResponse, DpsError> {
    Ok(OfflineCodesResponse {
        codes: (first..first + count)
            .map(|i| format!("code-{i}"))
            .collect(),
    })
}

// ─── The ledger ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("clear.db")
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

/// One online SELL through the real write path against `tax`; its final state.
async fn issue_receipt(app: &App, tax: &TaxService, n: i64) -> DocState {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SELL_PAYLOAD.as_bytes()).into();
    let idempotency_key = format!("idem-clear-{n}");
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
            business_ts: Some("2026-12-21T12:00:00Z".into()),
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
        received_at: "2026-12-21T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-21T12:00:00Z".into()),
        total_sum_kop: Some(TOTAL_KOP),
    };
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    match inline::run(
        app.db(),
        app.db_secure(),
        tax,
        &signing_ctx(),
        &CheckSignBlob(vec![0xAB, 0xCD]),
        &guard,
        &row,
        prro::services::time_budget::system_gate(),
    )
    .await
    {
        Ok(outcome) => outcome.document_state,
        Err(e) => panic!("receipt {n}: {e:?}"),
    }
}

/// One manual code request (`prro admin request-offline-codes`, as the service runs it).
async fn request_codes(app: &App, tax: &TaxService, di: u32) -> Result<(), ReplenishError> {
    let ctx = signing_ctx();
    OfflineCodeReplenishService::replenish_signed_by(
        app,
        tax,
        &ctx,
        FN,
        TN,
        di,
        10,
        RequestedBy::Operator,
    )
    .await
    .map(|_| ())
}

async fn seed(pool: &SqlitePool) -> Option<[u8; 32]> {
    node_state::get(pool, FN)
        .await
        .unwrap()
        .unwrap()
        .last_known_unsigned_xml_sha256
}

/// `(new_seed, source)` of every seed witness, oldest first.
async fn witnesses(pool: &SqlitePool) -> Vec<(Vec<u8>, String)> {
    sqlx::query_as(
        "SELECT new_seed, source FROM chain_seed_transitions WHERE fiscal_number = ? \
         ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `(severity, payload)` of every `node_state` audit row of `event`, oldest first.
async fn rows(pool: &SqlitePool, event: &str) -> Vec<(String, serde_json::Value)> {
    let raw: Vec<(String, String)> = sqlx::query_as(
        "SELECT severity, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ? \
         ORDER BY audit_id",
    )
    .bind(FN)
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    raw.into_iter()
        .map(|(s, p)| (s, serde_json::from_str(&p).unwrap()))
        .collect()
}

async fn codes(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

const AMBIGUOUS: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";
const CLEARED: &str = "OFFLINE_CODES_REQUEST_CLEARED";

// ─── 1: processed, asked at once ───

/// The answer is lost after the tax service processed the request; the same call asks its
/// latest check, which IS the request: the seed advances to the request's hash with its witness,
/// no codes are stored, and the next ONLINE document chains onto the tip the tax service holds —
/// accepted, no `-12`.
#[tokio::test]
async fn a_lost_answer_the_tax_service_processed_is_cleared_at_once_and_the_next_receipt_goes_through(
) {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
    let h1 = seed(pool).await.expect("the receipt moved the seed");
    // (The write path asks `lastChk` itself for a receipt; only the delta is this request's.)
    let asked_before = tax.lasts();

    tax.push_codes(lost());
    let result = request_codes(&app, &tax, 1).await;
    assert!(result.is_err(), "no codes arrived: {result:?}");
    let hs = hash_of_content(&tax.code_request(0));

    assert_eq!(
        seed(pool).await,
        Some(hs),
        "the seed is the request's hash: the tip the tax service holds"
    );
    let w = witnesses(pool).await;
    assert_eq!(w.len(), 1, "one witness: {w:?}");
    assert_eq!(w[0].0, hs.to_vec());
    assert_eq!(w[0].1, "T112_CONFIRMED_LATE");
    assert_eq!(codes(pool).await, 0, "no codes: none arrived");
    assert_eq!(
        tax.lasts() - asked_before,
        1,
        "the tax service was asked once"
    );

    let ambiguous = rows(pool, AMBIGUOUS).await;
    assert_eq!(ambiguous.len(), 1);
    assert_eq!(ambiguous[0].0, "CRITICAL");
    assert_eq!(ambiguous[0].1["request_sha256"], hex(&hs));
    assert_eq!(ambiguous[0].1["built_on_seed"], hex(&h1));
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].0, "INFO");
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["request_sha256"], hex(&hs));

    // The next document chains onto the tip the tax service holds.
    assert_eq!(
        issue_receipt(&app, &tax, 2).await,
        DocState::Ack,
        "the next online receipt is accepted, no -12"
    );
    let prev: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT previous_hash FROM fiscal_documents WHERE fiscal_number = ? AND lnd = 2",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(prev, Some(hs.to_vec()));
    assert_eq!(tax.sends.load(Ordering::SeqCst), 2, "one send per receipt");
    let violations = prro::db::invariant_scan::scan(pool).await.unwrap();
    assert!(violations.is_empty(), "{violations:?}");
}

// ─── 2: not processed ───

/// The answer is lost and the tax service did NOT process the request: its latest check is the
/// receipt the request was built on. Asked at once that proves nothing (the ruling of 2026-12-21:
/// the request may still be in progress there) — nothing is written. Asked again once the gap has
/// passed, the same answer settles it `not_processed`: nothing moved, and the request that asked
/// goes out in the same call, built on the seed it always had.
#[tokio::test]
async fn a_lost_answer_the_tax_service_did_not_process_is_cleared_and_nothing_moves() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    tax.lost_answers_are_processed(false);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
    let h1 = seed(pool).await.expect("the receipt moved the seed");

    tax.push_codes(lost());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    assert!(
        rows(pool, CLEARED).await.is_empty(),
        "inside the gap: nothing"
    );

    let_the_gap_pass(pool).await;
    tax.push_codes(granted(0, 10));
    request_codes(&app, &tax, 2)
        .await
        .expect("settled, then the request goes out and is granted");

    let w = witnesses(pool).await;
    assert_eq!(w.len(), 1, "only the granted request's witness: {w:?}");
    assert_eq!(w[0].1, "T112");
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].0, "INFO");
    assert_eq!(cleared[0].1["outcome"], "not_processed");
    assert_eq!(cleared[0].1["trigger"], "before_request");
    assert_eq!(codes(pool).await, 10);
    assert!(
        xml_of(&tax.code_request(1)).contains(&format!("<MAC>{}</MAC>", hex(&h1))),
        "nothing moved: the request is built on the seed it always had"
    );
}

/// The ruling's first half, by itself: the question asked right after the loss shows the OLD tip
/// — nothing is written and the ambiguity stays outstanding, exactly as for an unanswered
/// question. Inside the gap: a new request is refused `CODES_REQUEST_PENDING_CLEAR` with nothing
/// sent; the automatic tick waits with its back-off and writes no row; a restart's tip guard sees
/// our own tip and passes (the register is not blocked), and the ambiguity is still outstanding.
#[tokio::test]
async fn a_question_inside_the_gap_that_shows_the_old_tip_writes_nothing() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    tax.lost_answers_are_processed(false);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
    let h1 = seed(pool).await;

    tax.push_codes(lost());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    assert!(rows(pool, CLEARED).await.is_empty(), "nothing written");
    assert_eq!(seed(pool).await, h1);
    assert!(outstanding(pool).await, "outstanding");

    tax.push_codes(granted(0, 10)); // must not be reached
    let refused = request_codes(&app, &tax, 2).await;
    let text = format!("{}", refused.expect_err("refused inside the gap"));
    assert!(text.contains("CODES_REQUEST_PENDING_CLEAR"), "{text}");
    assert_eq!(tax.code_request_count(), 1, "nothing sent");

    let audit_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap();
    let waiting = tick(&app, &tax, &mut Memory::default(), Instant::now()).await;
    assert!(
        format!("{waiting:?}").contains("PendingClear"),
        "the tick waits: {waiting:?}"
    );
    let audit_rows_now: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(audit_rows_now, audit_rows, "no row for the tick");

    start(&app, &tax).await;
    assert_eq!(mode(pool).await, "ONLINE", "the tip is ours: not blocked");
    assert_eq!(rows(pool, "TIP_GUARD_OK").await.len(), 1);
    assert!(
        rows(pool, CLEARED).await.is_empty(),
        "still nothing written"
    );
    assert!(outstanding(pool).await, "still outstanding");
}

/// Is a lost answer of the register still waiting for its check (the one reader)?
async fn outstanding(pool: &SqlitePool) -> bool {
    prro::services::offline_sync::offline_code_replenish::outstanding_ambiguity(pool, FN)
        .await
        .unwrap()
        .is_some()
}

/// The tax service processes the request LATE — after the question that followed the loss showed
/// its old tip. The next question (here inside the gap: "processed" needs no wait) finds the
/// request as its tip and settles it `processed`; the new request is built on it, and the next
/// online document is accepted.
#[tokio::test]
async fn a_request_processed_late_is_settled_by_the_next_question_and_the_next_receipt_goes_through(
) {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    tax.lost_answers_are_processed(false);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);

    tax.push_codes(lost());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    assert!(
        rows(pool, CLEARED).await.is_empty(),
        "inside the gap: nothing"
    );
    tax.process_late(0);
    let hs1 = hash_of_content(&tax.code_request(0));

    tax.push_codes(granted(0, 10));
    request_codes(&app, &tax, 2)
        .await
        .expect("settled processed, then granted");

    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["trigger"], "before_request");
    assert!(xml_of(&tax.code_request(1)).contains(&format!("<MAC>{}</MAC>", hex(&hs1))));
    let hs2 = hash_of_content(&tax.code_request(1));
    assert_eq!(
        witnesses(pool).await,
        vec![
            (hs1.to_vec(), "T112_CONFIRMED_LATE".to_string()),
            (hs2.to_vec(), "T112".to_string()),
        ]
    );
    assert_eq!(
        issue_receipt(&app, &tax, 2).await,
        DocState::Ack,
        "the next online document is accepted"
    );
}

// ─── 3: the question unanswered → outstanding → refused → settled at the next attempt ───

/// The answer is lost AND the question that follows gets no answer: the ambiguity stays
/// outstanding and nothing moves. The next request is refused `CODES_REQUEST_PENDING_CLEAR`
/// before it is built — nothing sent. The attempt after that is answered: the ambiguity is
/// settled (processed) and the request goes out in the same call, built on the request's hash.
#[tokio::test]
async fn an_unanswered_question_keeps_the_ambiguity_the_next_request_is_refused_then_settled_and_sent(
) {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
    let h1 = seed(pool).await.expect("the receipt moved the seed");

    // 1 — lost, processed; the question after it unanswered.
    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    let hs1 = hash_of_content(&tax.code_request(0));
    assert_eq!(seed(pool).await, Some(h1), "nothing moved yet");
    assert!(witnesses(pool).await.is_empty());
    assert!(rows(pool, CLEARED).await.is_empty(), "still outstanding");

    // 2 — the next request: the question again unanswered → refused, nothing sent.
    tax.push_last(no_answer());
    tax.push_codes(granted(0, 10)); // must not be reached by this attempt
    let refused = request_codes(&app, &tax, 2).await;
    let text = format!("{}", refused.expect_err("refused while outstanding"));
    assert!(
        text.contains("CODES_REQUEST_PENDING_CLEAR"),
        "the caller is told why: {text}"
    );
    assert_eq!(tax.code_request_count(), 1, "nothing was sent");
    assert_eq!(seed(pool).await, Some(h1));
    assert_eq!(
        rows(pool, AMBIGUOUS).await.len(),
        1,
        "no row for the refusal"
    );
    assert!(rows(pool, CLEARED).await.is_empty());
    assert!(rows(pool, "OFFLINE_CODES_REQUEST_REFUSED").await.is_empty());

    // 3 — answered now: settled first, then the request goes out in the same call.
    request_codes(&app, &tax, 3)
        .await
        .expect("settled, then the request is granted");
    assert_eq!(tax.code_request_count(), 2);
    assert!(
        xml_of(&tax.code_request(1)).contains(&format!("<MAC>{}</MAC>", hex(&hs1))),
        "the new request is built on the request the tax service processed"
    );
    let hs3 = hash_of_content(&tax.code_request(1));
    assert_eq!(seed(pool).await, Some(hs3));
    let w = witnesses(pool).await;
    assert_eq!(
        w,
        vec![
            (hs1.to_vec(), "T112_CONFIRMED_LATE".to_string()),
            (hs3.to_vec(), "T112".to_string()),
        ]
    );
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["trigger"], "before_request");
    assert_eq!(codes(pool).await, 10);
    assert_eq!(
        issue_receipt(&app, &tax, 2).await,
        DocState::Ack,
        "and the chains agree"
    );
}

// ─── 4: the seed moved since the request ───

/// The seed moved since the request (here by a mover that is not an accepted document — an
/// operator's reseed, say), and the tax service's latest check is the receipt the request was
/// built on: nothing is written, the ambiguity stays outstanding, the request is refused.
#[tokio::test]
async fn when_the_seed_moved_since_the_request_nothing_is_written() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    tax.lost_answers_are_processed(false);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());

    let moved = [0x5Au8; 32];
    node_state::seed_prevhash(pool, FN, &moved).await.unwrap();
    // Past the gap, so that only the moved seed — not the gap — keeps "not processed" unwritten.
    let_the_gap_pass(pool).await;

    tax.push_codes(granted(0, 10)); // must not be reached
    let refused = request_codes(&app, &tax, 2).await;
    let text = format!("{}", refused.expect_err("refused: the seed moved"));
    assert!(text.contains("CODES_REQUEST_PENDING_CLEAR"), "{text}");
    assert_eq!(
        seed(pool).await,
        Some(moved),
        "the seed stays where it was put"
    );
    assert!(witnesses(pool).await.is_empty());
    assert!(rows(pool, CLEARED).await.is_empty(), "nothing written");
    assert_eq!(tax.code_request_count(), 1, "nothing sent");
}

// ─── 4a: "no document of this register", in both its shapes, and an answer that is behind ───

/// An answer to `lastChk`, made anew at every use.
type Answered = fn() -> Result<CheckAck, DpsError>;

/// The two shapes "no document of this register" comes in: the code `-2` and an empty check.
fn empty_shapes() -> [(&'static str, Answered); 2] {
    [
        ("-2", || Err(DpsError::NotFound)),
        ("an empty check", || Ok(ack("", vec![]))),
    ]
}

/// The register's FIRST request — built on nothing — is lost, and the tax service holds no document
/// of the register: what the request was built on. Inside the gap nothing is written; past it the
/// request is settled `not_processed` and the next one goes out. Both shapes alike.
#[tokio::test]
async fn no_document_at_all_settles_the_request_built_on_nothing_in_both_shapes() {
    for (shape, empty) in empty_shapes() {
        let (_dir, app) = boot_app().await;
        let pool = app.db();
        seed_online_register(pool).await;
        let tax = TaxService::new(pool);
        tax.lost_answers_are_processed(false);
        assert_eq!(seed(pool).await, None, "fixture: nothing issued");

        tax.push_codes(lost());
        tax.push_last(empty());
        assert!(request_codes(&app, &tax, 1).await.is_err());
        assert!(outstanding(pool).await, "{shape}: inside the gap: nothing");
        assert!(rows(pool, CLEARED).await.is_empty(), "{shape}");

        let_the_gap_pass(pool).await;
        tax.push_last(empty());
        tax.push_codes(granted(0, 10));
        request_codes(&app, &tax, 2)
            .await
            .unwrap_or_else(|e| panic!("{shape}: settled, then granted: {e}"));
        let cleared = rows(pool, CLEARED).await;
        assert_eq!(cleared.len(), 1, "{shape}: {cleared:?}");
        assert_eq!(cleared[0].1["outcome"], "not_processed", "{shape}");
        let w = witnesses(pool).await;
        assert_eq!(w.len(), 1, "{shape}: only the granted request's: {w:?}");
        assert_eq!(w[0].1, "T112", "{shape}");
    }
}

/// The request was built on the register's second receipt. An answer that is behind — the first
/// receipt, or "no document" of a register it took receipts of — says nothing of the request, even
/// past the gap: it stays outstanding, the next one is refused with nothing sent. The answer that
/// shows the second receipt settles it.
#[tokio::test]
async fn an_answer_that_is_behind_leaves_the_request_outstanding() {
    let mut behind = vec!["the receipt before"];
    behind.extend(empty_shapes().map(|(shape, _)| shape));
    for (i, shape) in behind.into_iter().enumerate() {
        let (_dir, app) = boot_app().await;
        let pool = app.db();
        seed_online_register(pool).await;
        let tax = TaxService::new(pool);
        tax.lost_answers_are_processed(false);
        assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
        let first = tax.latest.lock().unwrap().clone().expect("taken");
        assert_eq!(issue_receipt(&app, &tax, 2).await, DocState::Ack);
        let h2 = seed(pool).await;
        let answer = || match i {
            0 => Ok(ack(&first.0, first.1.clone())),
            i => empty_shapes()[i - 1].1(),
        };

        tax.push_codes(lost());
        tax.push_last(answer());
        assert!(request_codes(&app, &tax, 1).await.is_err());
        let_the_gap_pass(pool).await;
        tax.push_last(answer());
        tax.push_codes(granted(0, 10)); // must not be reached by this attempt
        let refused = request_codes(&app, &tax, 2).await;
        let text = format!("{}", refused.expect_err("refused: the answer is behind"));
        assert!(
            text.contains("CODES_REQUEST_PENDING_CLEAR"),
            "{shape}: {text}"
        );
        assert!(outstanding(pool).await, "{shape}");
        assert!(rows(pool, CLEARED).await.is_empty(), "{shape}");
        assert_eq!(seed(pool).await, h2, "{shape}: nothing moved");
        assert_eq!(tax.code_request_count(), 1, "{shape}: nothing sent");

        request_codes(&app, &tax, 3)
            .await
            .unwrap_or_else(|e| panic!("{shape}: settled by the true answer: {e}"));
        assert_eq!(
            rows(pool, CLEARED).await[0].1["outcome"],
            "not_processed",
            "{shape}"
        );
    }
}

/// The answer a caller already holds (the start's tip guard, the recheck of its block) is read by
/// the same rule, whether it comes as the answer itself or as the probe's outcome: an answer that
/// names nothing leaves the request outstanding, "no document" settles the first request past the
/// gap.
#[tokio::test]
async fn an_answer_the_caller_already_holds_is_read_the_same_way() {
    use prro::services::offline_sync::offline_code_replenish::{
        settle_with_latest_answer, settle_with_latest_check,
    };
    use prro::services::reconciliation::last_chk_probe::ProbeOutcome;
    use prro::services::reconciliation::tax_answer::Raw;
    for as_outcome in [false, true] {
        let (_dir, app) = boot_app().await;
        let pool = app.db();
        seed_online_register(pool).await;
        let tax = TaxService::new(pool);
        tax.lost_answers_are_processed(false);
        tax.push_codes(lost());
        tax.push_last(no_answer());
        assert!(request_codes(&app, &tax, 1).await.is_err());
        let_the_gap_pass(pool).await;

        for nothing_named in [Raw::NoAnswer, Raw::Refused { code: Some(-13) }] {
            settle_with_latest_answer(pool, FN, &nothing_named, "test").await;
            assert!(outstanding(pool).await, "{nothing_named:?}");
        }
        if as_outcome {
            settle_with_latest_check(pool, FN, &ProbeOutcome::NotFound, "test").await;
        } else {
            settle_with_latest_answer(pool, FN, &Raw::Empty, "test").await;
        }
        assert!(!outstanding(pool).await, "as_outcome={as_outcome}");
        let cleared = rows(pool, CLEARED).await;
        assert_eq!(cleared[0].1["outcome"], "not_processed");
        assert_eq!(cleared[0].1["trigger"], "test");
    }
}

// ─── 5: the seed moved while the question was on the wire ───

/// The tax service processed the request, and while its latest check is being asked another
/// mover writes the register's seed: the write is a compare-and-set on the seed the request was
/// built on, so the other mover's seed is NOT overwritten and nothing is written.
#[tokio::test]
async fn a_seed_moved_during_the_question_is_not_overwritten() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());

    let other = [0xA5u8; 32];
    *tax.move_seed_on_last_chk.lock().unwrap() = Some(other);
    tax.push_codes(granted(0, 10)); // must not be reached
    let refused = request_codes(&app, &tax, 2).await;
    let text = format!(
        "{}",
        refused.expect_err("refused: the seed moved meanwhile")
    );
    assert!(text.contains("CODES_REQUEST_PENDING_CLEAR"), "{text}");
    assert_eq!(
        seed(pool).await,
        Some(other),
        "the other mover's seed stands"
    );
    assert!(witnesses(pool).await.is_empty(), "no witness");
    assert!(rows(pool, CLEARED).await.is_empty(), "nothing written");
    assert_eq!(tax.code_request_count(), 1, "nothing sent");
}

// ─── 6: the automatic request ───

struct Reach;
#[async_trait]
impl DpsReachability for Reach {
    async fn reachable(&self, _timeout: Duration) -> bool {
        true
    }
}

fn settings() -> Settings {
    Settings {
        enabled: true,
        min_free: 50,
        batch: 60,
        check_every: Duration::from_secs(300),
        backoff: Duration::from_secs(3600),
        reach_timeout: Duration::from_millis(200),
    }
}

async fn tick(app: &App, tax: &TaxService, memory: &mut Memory, now: Instant) -> Outcome {
    tick_for_register(
        app,
        tax,
        &signing_ctx(),
        Some(&Reach),
        &settings(),
        FN,
        memory,
        now,
    )
    .await
}

/// The automatic request loses its answer and the question after it is unanswered: the
/// ambiguity is outstanding. The next tick only tries to settle it — answered now, settled — and
/// the automation goes on in that same tick: codes requested, granted.
#[tokio::test]
async fn the_automatic_request_settles_an_outstanding_ambiguity_and_goes_on() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    let mut memory = Memory::default();
    let t0 = Instant::now();

    tax.push_codes(lost());
    tax.push_last(no_answer());
    let first = tick(&app, &tax, &mut memory, t0).await;
    assert!(
        matches!(first, Outcome::Failed(_)),
        "the answer was lost: {first:?}"
    );
    let hs1 = hash_of_content(&tax.code_request(0));
    assert_eq!(seed(pool).await, None, "nothing moved yet");

    tax.push_codes(granted(0, 60));
    let next = tick(&app, &tax, &mut memory, t0 + settings().backoff).await;
    assert_eq!(
        next,
        Outcome::Granted { inserted: 60 },
        "settled, then the automation goes on"
    );
    assert!(xml_of(&tax.code_request(1)).contains(&format!("<MAC>{}</MAC>", hex(&hs1))));
    let hs2 = hash_of_content(&tax.code_request(1));
    assert_eq!(seed(pool).await, Some(hs2));
    assert_eq!(
        witnesses(pool).await,
        vec![
            (hs1.to_vec(), "T112_CONFIRMED_LATE".to_string()),
            (hs2.to_vec(), "T112".to_string()),
        ]
    );
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].1["trigger"], "service_tick");
    assert_eq!(cleared[0].1["requested_by"], "service");
}

/// While the question cannot be answered, the tick asks for no codes and writes no row; it
/// rests for the back-off and asks again after it.
#[tokio::test]
async fn an_automatic_tick_that_cannot_settle_rests_and_writes_nothing() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    let mut memory = Memory::default();
    let t0 = Instant::now();
    let backoff = settings().backoff;

    tax.push_codes(lost());
    tax.push_last(no_answer());
    tick(&app, &tax, &mut memory, t0).await;
    let audit_rows_after_loss: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap();

    tax.push_last(no_answer());
    let waiting = tick(&app, &tax, &mut memory, t0 + backoff).await;
    assert!(
        format!("{waiting:?}").contains("PendingClear"),
        "it waits for the check: {waiting:?}"
    );
    assert_eq!(tax.code_request_count(), 1, "no codes asked for");
    let resting = tick(
        &app,
        &tax,
        &mut memory,
        t0 + backoff + Duration::from_secs(1),
    )
    .await;
    assert_eq!(resting, Outcome::Resting, "the loop's own back-off");
    let audit_rows_now: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        audit_rows_now, audit_rows_after_loss,
        "no row for an attempt that could not ask"
    );
    assert_eq!(tax.lasts(), 2, "the at-once question and one tick's");

    tax.push_codes(granted(0, 60));
    assert_eq!(
        tick(&app, &tax, &mut memory, t0 + backoff * 2).await,
        Outcome::Granted { inserted: 60 },
        "answered after the back-off: settled, and the automation goes on"
    );
}

/// The severity of every `AUTO_REPLENISH_AMBIGUOUS` row the automatic request wrote for the
/// register, oldest first.
async fn lost_answer_severities(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT severity FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? AND event_type = ? ORDER BY audit_id",
    )
    .bind(auto_replenish::AUDIT_ENTITY)
    .bind(FN)
    .bind(auto_replenish::EVENT_AMBIGUOUS)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// What the problem journal makes of the automatic request's lost answer after one collection
/// tick: `(source, code, class, count)` of each of its problems of that kind for the register.
async fn lost_answer_problems(pool: &SqlitePool) -> Vec<(String, String, String, i64)> {
    use prro::problems::{journal, store};
    journal::Journal::new(
        pool.clone(),
        journal::Thresholds::from_cfg(&prro::config::ProblemsCfg::default()),
        Arc::new(prro::services::time_budget::SystemClock),
    )
    .tick()
    .await
    .expect("the journal reads the audit log");
    store::list(pool, Some(FN))
        .await
        .unwrap()
        .into_iter()
        .filter(|p| p.kind == auto_replenish::EVENT_AMBIGUOUS)
        .map(|p| (p.source, p.code, p.class, p.count))
        .collect()
}

/// The journal takes a WARNING row and a CRITICAL one alike (it keeps no severity), and this kind
/// is the second row of the event: the problem is the request's own row,
/// `OFFLINE_CODES_REQUEST_AMBIGUOUS`, written before it.
fn no_problem_of_its_own() -> Vec<(String, String, String, i64)> {
    Vec::new()
}

/// The automatic request loses its answer, and the tax service, asked at once, shows the request
/// as its latest check: the chain is confirmed and only the codes are late. The automation's row
/// for it is written once and is a WARNING, not a CRITICAL one.
#[tokio::test]
async fn an_automatic_request_confirmed_at_once_leaves_a_warning_not_a_critical_row() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);

    tax.push_codes(lost());
    let outcome = tick(&app, &tax, &mut Memory::default(), Instant::now()).await;

    assert_eq!(outcome, Outcome::Failed(Failure::Ambiguous));
    assert_eq!(
        seed(pool).await,
        Some(hash_of_content(&tax.code_request(0))),
        "confirmed: the seed is the request's hash"
    );
    assert!(!outstanding(pool).await, "nothing is left to settle");
    assert_eq!(
        lost_answer_severities(pool).await,
        ["WARNING"],
        "the chain is confirmed, only the codes are late"
    );
    assert_eq!(lost_answer_problems(pool).await, no_problem_of_its_own());
}

/// The automatic request loses its answer and nothing is settled — the question right after it is
/// not answered, or its answer is still the old tip inside the gap: the automation's row is
/// written once and is CRITICAL.
#[tokio::test]
async fn an_automatic_request_left_unsettled_leaves_a_critical_row() {
    for question_answered in [false, true] {
        let (_dir, app) = boot_app().await;
        let pool = app.db();
        seed_online_register(pool).await;
        let tax = TaxService::new(pool);
        assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
        let before = seed(pool).await;

        tax.push_codes(lost());
        if question_answered {
            tax.lost_answers_are_processed(false); // its latest check stays the receipt
        } else {
            tax.push_last(no_answer());
        }
        let outcome = tick(&app, &tax, &mut Memory::default(), Instant::now()).await;

        let case = format!("question answered: {question_answered}");
        assert_eq!(outcome, Outcome::Failed(Failure::Ambiguous), "{case}");
        assert_eq!(seed(pool).await, before, "{case}: nothing moved");
        assert!(outstanding(pool).await, "{case}: still to settle");
        assert_eq!(
            lost_answer_severities(pool).await,
            ["CRITICAL"],
            "{case}: whether the tax service's tip moved is unknown"
        );
        assert_eq!(
            lost_answer_problems(pool).await,
            no_problem_of_its_own(),
            "{case}"
        );
    }
}

// ─── 7: the backlog precondition holds for the clear too ───

/// An undelivered offline document rests: no code request may go out, and the clear of an
/// outstanding ambiguity is refused just the same — the tax service is not even asked.
#[tokio::test]
async fn a_clear_under_an_undelivered_offline_backlog_is_refused_as_a_request_is() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
    let h1 = seed(pool).await;

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    let asked = tax.lasts();

    // An offline document, issued and not delivered.
    sqlx::query(
        "INSERT INTO fiscal_documents( \
            document_id, request_id, fiscal_number, lnd, doc_type, state, \
            backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, previous_hash, unsigned_xml_sha256, offline_fiscal_no) \
         VALUES (?, ?, ?, 50, 'SELL', 'OFFLINE_LOCAL_ACK', 'b', 't', 'OFFLINE', \
            '2026-12-21T12:00:00Z', '{}', ?, ?, ?, 50)",
    )
    .bind(DbDocumentId(DocumentId::new()))
    .bind(&DocumentId::new().as_bytes()[..])
    .bind(FN)
    .bind(&[0u8; 32][..])
    .bind(h1.map(|h| h.to_vec()))
    .bind(&[0x77u8; 32][..])
    .execute(pool)
    .await
    .unwrap();

    let refused = request_codes(&app, &tax, 2).await;
    assert!(
        matches!(refused, Err(ReplenishError::UndrainedOfflineBacklog { .. })),
        "{refused:?}"
    );
    let outcome = tick(&app, &tax, &mut Memory::default(), Instant::now()).await;
    assert!(
        format!("{outcome:?}").contains("UndrainedBacklog"),
        "the tick does not ask either: {outcome:?}"
    );
    assert_eq!(tax.lasts(), asked, "the tax service was not asked");
    assert!(rows(pool, CLEARED).await.is_empty());
    assert_eq!(seed(pool).await, h1);
    assert_eq!(tax.code_request_count(), 1);
}

// ─── 9: the start (2026-12-21, item 4(d)) ───

/// The start, as the service runs it: boot reconciliation and the boot tip guard, with the
/// register's key and `tax` as its tax service.
async fn start(app: &App, tax: &TaxService) {
    use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
    let ctx = signing_ctx();
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    }))
    .await
    .expect("the start reconciles");
}

async fn mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The answer is lost after the tax service processed the request, the question right after it
/// goes unanswered, and the machine is restarted before any next request: the start's tip guard
/// meets the tax service's latest check — the request, not our tip. The outstanding ambiguity is
/// settled with that very answer BEFORE the guard decides: the seed is the request's hash, the
/// witness is written, the guard passes, the register is not blocked, and the next online
/// document is accepted. (The fuzzer's `[GoOnline, OnlineZReport, Replenish(Ambiguous), Reboot]`,
/// whose loss the base could not settle.)
#[tokio::test]
async fn after_a_restart_the_start_settles_the_lost_answer_and_the_register_trades() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    let hs = hash_of_content(&tax.code_request(0));
    assert!(
        rows(pool, CLEARED).await.is_empty(),
        "outstanding before the start"
    );

    start(&app, &tax).await;

    assert_eq!(mode(pool).await, "ONLINE", "not blocked");
    assert!(rows(pool, "TIP_GUARD_STALE_LEDGER").await.is_empty());
    assert_eq!(
        rows(pool, "TIP_GUARD_OK").await.len(),
        1,
        "the guard passed"
    );
    assert_eq!(seed(pool).await, Some(hs), "the seed is the request's hash");
    assert_eq!(
        witnesses(pool).await,
        vec![(hs.to_vec(), "T112_CONFIRMED_LATE".to_string())]
    );
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["trigger"], "boot_tip_guard");
    assert_eq!(
        issue_receipt(&app, &tax, 2).await,
        DocState::Ack,
        "the next online document is accepted"
    );
}

/// The same restart with the start's own question unanswered: the guard defers as it does for
/// any unanswered probe (it does not block on a tip it could not read), the ambiguity stays
/// outstanding, and the next request settles it first and goes out.
#[tokio::test]
async fn a_start_whose_question_goes_unanswered_defers_and_the_next_request_settles() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);
    let h1 = seed(pool).await;

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    let hs = hash_of_content(&tax.code_request(0));

    tax.push_last(no_answer());
    start(&app, &tax).await;

    assert_eq!(mode(pool).await, "ONLINE", "not blocked");
    assert!(rows(pool, "TIP_GUARD_STALE_LEDGER").await.is_empty());
    assert_eq!(seed(pool).await, h1, "nothing moved");
    assert!(rows(pool, CLEARED).await.is_empty(), "still outstanding");

    tax.push_codes(granted(0, 10));
    request_codes(&app, &tax, 2)
        .await
        .expect("settled first, then granted");
    assert_eq!(
        witnesses(pool).await[0],
        (hs.to_vec(), "T112_CONFIRMED_LATE".to_string())
    );
    assert_eq!(codes(pool).await, 10);
}

/// A register the start BLOCKED for this very cause before this version (a tip MISMATCH while
/// its lost answer was outstanding, the seed unchanged) — the state built by hand — is lifted at
/// the next start: the recheck of the block settles the ambiguity with its own answer first, and
/// then finds the tax service's latest check to be our tip.
#[tokio::test]
async fn a_register_blocked_by_a_lost_answer_before_is_lifted_at_the_next_start() {
    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    assert_eq!(issue_receipt(&app, &tax, 1).await, DocState::Ack);

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    let hs = hash_of_content(&tax.code_request(0));
    // The block the start of an earlier version left: mode BLOCKED, its MISMATCH row.
    sqlx::query("UPDATE node_state SET mode = 'BLOCKED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    prro::db::repositories::audit_log::append(
        pool,
        "node_state",
        FN,
        "TIP_GUARD_STALE_LEDGER",
        prro::db::models::enums::Severity::Critical,
        None,
        Some(
            &serde_json::json!({
                "fiscal_number": FN,
                "divergence": "MISMATCH",
                "expected_server_fiscal_no": "SFN-1",
                "dps_last_chk_id": "T112-1",
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();

    start(&app, &tax).await;

    assert_eq!(mode(pool).await, "ONLINE", "the block is lifted");
    assert_eq!(seed(pool).await, Some(hs));
    assert_eq!(
        witnesses(pool).await,
        vec![(hs.to_vec(), "T112_CONFIRMED_LATE".to_string())]
    );
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["trigger"], "tip_recheck");
    assert_eq!(issue_receipt(&app, &tax, 2).await, DocState::Ack);
}

// ─── 8: what the status says ───

/// The register's status says a request waits for its check while the ambiguity is outstanding
/// (`CODES_REQUEST_PENDING_CHECK`, not the automation's stop), and nothing once it is settled.
#[tokio::test]
async fn the_status_says_a_lost_answer_waits_for_its_check_and_nothing_once_settled() {
    use prro::services::register_health;
    use prro::services::time_budget::SystemClock;

    let (_dir, app) = boot_app().await;
    let pool = app.db();
    seed_online_register(pool).await;
    let tax = TaxService::new(pool);
    let attention = |pending: bool, counters: &register_health::Counters| {
        register_health::attention_with_codes_check(
            NodeMode::Online,
            ShiftState::Opened,
            true,
            false,
            counters,
            register_health::DetachedShifts::default(),
            false,
            pending,
        )
    };

    tax.push_codes(lost());
    tax.push_last(no_answer());
    assert!(request_codes(&app, &tax, 1).await.is_err());
    let pending = register_health::codes_request_pending_check(pool, FN)
        .await
        .unwrap();
    assert!(pending, "outstanding");
    let counters = register_health::counters(pool, &SystemClock, FN)
        .await
        .unwrap();
    assert!(!counters.auto_replenish_stopped, "not a stop");
    let reasons = attention(pending, &counters);
    assert!(
        reasons.contains(&"CODES_REQUEST_PENDING_CHECK"),
        "{reasons:?}"
    );
    assert!(!reasons.contains(&"AUTO_REPLENISH_STOPPED"), "{reasons:?}");

    // Settled by the next request (answered now): nothing to say any more.
    tax.push_codes(granted(0, 10));
    request_codes(&app, &tax, 2)
        .await
        .expect("settled and granted");
    let pending = register_health::codes_request_pending_check(pool, FN)
        .await
        .unwrap();
    assert!(!pending, "settled");
    assert!(!attention(pending, &counters).contains(&"CODES_REQUEST_PENDING_CHECK"));
}
