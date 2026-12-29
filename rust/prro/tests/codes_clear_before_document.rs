//! A lost answer to a request for offline codes is settled BEFORE the next online document.
//!
//! The request's own call asks the tax service's latest check right after the loss
//! (`codes_answer_cleared.rs`). When that question goes unanswered too — or shows the old tip
//! inside the gap — the ambiguity stays outstanding, and until now only the next code request, the
//! automatic tick or a restart settled it: a sale made before them was signed on a seed the tax
//! service had moved past, earned `-12`, and the register waited for a person. Now the write path
//! asks first, by the same rule, for a register marked as worth asking (`App`'s in-memory mark;
//! the ledger stays the truth).
//!
//! The write path here is the PRODUCTION binding (`InlineWritePath` over a `BindingsRegistry`),
//! because the mark reaches the write path through it. The tax service is a stub with a real
//! chain (the shape of `codes_answer_cleared.rs`): a document is taken only when its previous hash
//! is the service's tip (else `-12`), a processed code request moves the tip to its hash, and
//! `lastChk` answers the latest check with its signed content. Only this stub is ever asked.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, Severity, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::{
    audit_log, fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig, node_state,
    operators as ops_repo,
};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::{production_write_path, InlineWritePath};
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::offline_code_replenish::{
    outstanding_ambiguity, OfflineCodeReplenishService, ReplenishError, RequestedBy,
};
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::services::write_path::AutoZOutcome;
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
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;

const AMBIGUOUS: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";
const CLEARED: &str = "OFFLINE_CODES_REQUEST_CLEARED";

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
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("fetch_cert_by_ski is not exercised here");
    }
}

fn signing_ctx_for(operator_id: &str) -> SigningContext {
    SigningContext {
        provider: Arc::new(AttachedCmsCrypto) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            TEST_CERT_DER.to_vec(),
        ),
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
}

/// The registry's key loader: every operator gets the signer above.
struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx_for(operator_id))
    }
}

fn hash_of_content(signed: &[u8]) -> [u8; 32] {
    let content = prro_crypto::cms::signed_data::extract_econtent(signed)
        .expect("the register signs an attached CMS");
    Sha256::digest(&content).into()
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
    /// The register's database, to read the document on the wire (replaced at a restart).
    pool: Mutex<SqlitePool>,
    /// Its chain tip: the hash of the last check it took.
    tip: Mutex<Option<[u8; 32]>>,
    /// Its latest check: id and the signed content.
    latest: Mutex<Option<(String, Vec<u8>)>>,
    codes_q: Mutex<VecDeque<Result<OfflineCodesResponse, DpsError>>>,
    /// Scripted `lastChk` answers, used before the latest check (an answer that never came).
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    /// Whether a code request whose answer is lost was PROCESSED.
    processes_lost: AtomicBool,
    /// Every code request it received, signed, in order.
    code_requests: Mutex<Vec<Vec<u8>>>,
    /// How many documents the register's ledger held at each `lastChk`.
    documents_at_question: Mutex<Vec<i64>>,
    sends: AtomicUsize,
    lasts: AtomicUsize,
    taken: AtomicUsize,
}

impl TaxService {
    fn new(pool: &SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            pool: Mutex::new(pool.clone()),
            tip: Mutex::new(None),
            latest: Mutex::new(None),
            codes_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            processes_lost: AtomicBool::new(true),
            code_requests: Mutex::new(Vec::new()),
            documents_at_question: Mutex::new(Vec::new()),
            sends: AtomicUsize::new(0),
            lasts: AtomicUsize::new(0),
            taken: AtomicUsize::new(0),
        })
    }
    fn pool(&self) -> SqlitePool {
        self.pool.lock().unwrap().clone()
    }
    fn push_codes(&self, r: Result<OfflineCodesResponse, DpsError>) {
        self.codes_q.lock().unwrap().push_back(r);
    }
    /// The next `lastChk` goes unanswered.
    fn push_no_answer(&self) {
        self.last_q
            .lock()
            .unwrap()
            .push_back(Err(DpsError::Transport("connection reset".into())));
    }
    fn lost_answers_are_processed(&self, processed: bool) {
        self.processes_lost.store(processed, Ordering::SeqCst);
    }
    fn code_request_hash(&self, i: usize) -> [u8; 32] {
        hash_of_content(&self.code_requests.lock().unwrap()[i])
    }
    fn code_request_count(&self) -> usize {
        self.code_requests.lock().unwrap().len()
    }
    fn lasts(&self) -> usize {
        self.lasts.load(Ordering::SeqCst)
    }
    fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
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
        .fetch_one(&self.pool())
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
        let held = documents(&self.pool()).await;
        self.documents_at_question.lock().unwrap().push(held);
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
        Err(DpsError::Transport("not exercised here".into()))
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

fn granted(count: usize) -> Result<OfflineCodesResponse, DpsError> {
    Ok(OfflineCodesResponse {
        codes: (0..count).map(|i| format!("code-{i}")).collect(),
    })
}

/// The automatic offline entry's connection probe: answers what it is told.
struct Reach(AtomicBool);

#[async_trait]
impl DpsReachability for Reach {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

// ─── The register, behind the production write path ───

struct Rig {
    _dir: tempfile::TempDir,
    db_path: PathBuf,
    app: App,
    tax: Arc<TaxService>,
    wp: Arc<dyn WritePathEntry>,
    /// How many times one ordinary accepted sale asks `lastChk` itself (its confirmation).
    asked_by_a_sale: usize,
}

async fn boot_app(db_path: &Path) -> App {
    let db = db_path.display().to_string().replace('\\', "/");
    App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap()
}

async fn registry(app: &App, tax: &Arc<TaxService>) -> Arc<BindingsRegistry> {
    Arc::new(
        BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            Arc::clone(tax) as Arc<dyn DpsChannel>,
            &FixtureLoader,
        )
        .await
        .expect("the registry builds"),
    )
}

/// A register just taken into work behind the production write path: configured, its cashier's key
/// loaded, no shift and no document.
async fn fresh_register() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("codes_doc.db");
    let app = boot_app(&db_path).await;
    fn_repo::insert(
        app.db(),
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
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let tax = TaxService::new(app.db());
    let wp = production_write_path(app.clone(), registry(&app, &tax).await);
    Rig {
        _dir: dir,
        db_path,
        app,
        tax,
        wp,
        asked_by_a_sale: 0,
    }
}

/// [`fresh_register`] trading online: the shift opened online and one sale accepted.
async fn trading_register() -> Rig {
    let mut rig = fresh_register().await;
    let open = rig
        .request("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, None, "open")
        .await
        .expect("the shift opens online");
    assert_eq!(open.document_state, DocState::Ack);
    let before = rig.tax.lasts();
    assert_eq!(rig.sale("first").await, DocState::Ack);
    rig.asked_by_a_sale = rig.tax.lasts() - before;
    rig
}

impl Rig {
    fn pool(&self) -> &SqlitePool {
        self.app.db()
    }

    /// One request through the production write path.
    async fn request(
        &self,
        op: &str,
        payload: &str,
        total: Option<i64>,
        idem: &str,
    ) -> Result<FiscalOutcome, FiscalError> {
        let entry = NewInboxEntry {
            request_id: *RequestId::new().as_bytes(),
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: format!("idem-{idem}"),
            payload_json: payload.into(),
            payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some(chrono::Utc::now().to_rfc3339()),
            total_sum_kop: total,
        };
        let row = match inbox::insert(self.pool(), &entry).await.unwrap() {
            InboxInsertOutcome::Created(row) => row,
            other => panic!("expected a fresh inbox row, got {other:?}"),
        };
        self.wp.fiscalize(&row).await
    }

    async fn try_sale(&self, idem: &str) -> Result<FiscalOutcome, FiscalError> {
        self.request("SELL", SELL_PAYLOAD, Some(TOTAL_KOP), idem)
            .await
    }

    async fn sale(&self, idem: &str) -> DocState {
        match self.try_sale(idem).await {
            Ok(outcome) => outcome.document_state,
            Err(e) => panic!("sale {idem}: {e:?}"),
        }
    }

    /// One manual code request (`prro admin request-offline-codes`, as the service runs it).
    async fn request_codes(&self) -> Result<(), ReplenishError> {
        let ctx = signing_ctx_for(CASHIER);
        OfflineCodeReplenishService::replenish_signed_by(
            &self.app,
            self.tax.as_ref(),
            &ctx,
            FN,
            TN,
            1,
            10,
            RequestedBy::Operator,
        )
        .await
        .map(|_| ())
    }

    /// Is the register marked: worth asking about before its next online document?
    fn marked(&self) -> bool {
        self.app.unsettled_codes().is_set(FN)
    }

    /// A code request whose answer is lost and whose own question goes unanswered too.
    async fn lose_a_code_answer_unasked(&self) -> [u8; 32] {
        self.tax.push_codes(lost());
        self.tax.push_no_answer();
        assert!(self.request_codes().await.is_err(), "no codes arrived");
        assert!(outstanding(self.pool()).await, "outstanding");
        self.tax
            .code_request_hash(self.tax.code_request_count() - 1)
    }

    /// The service stops and starts over the same database; the start reconciles the register
    /// against the same tax service.
    async fn restart(self) -> Rig {
        let Rig {
            _dir,
            db_path,
            app,
            tax,
            wp,
            asked_by_a_sale,
        } = self;
        app.db().close().await;
        app.db_secure().close().await;
        // The last handles on the first process' `App`: its process lock goes with them.
        drop(wp);
        drop(app);
        let app = boot_app(&db_path).await;
        *tax.pool.lock().unwrap() = app.db().clone();
        let ctx = signing_ctx_for(CASHIER);
        let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
        app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
            dps: tax.as_ref(),
            signing_ctx: &ctx,
            fn_sign: &fn_sign,
        }))
        .await
        .expect("the start reconciles");
        let wp = production_write_path(app.clone(), registry(&app, &tax).await);
        Rig {
            _dir,
            db_path,
            app,
            tax,
            wp,
            asked_by_a_sale,
        }
    }
}

// ─── Reading the ledger ───

async fn documents(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn seed(pool: &SqlitePool) -> Option<[u8; 32]> {
    node_state::get(pool, FN)
        .await
        .unwrap()
        .unwrap()
        .last_known_unsigned_xml_sha256
}

async fn mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Is a lost answer of the register still waiting for its check (the one reader)?
async fn outstanding(pool: &SqlitePool) -> bool {
    outstanding_ambiguity(pool, FN).await.unwrap().is_some()
}

/// The newest document: `(state, previous_hash, unsigned_xml_sha256)`.
async fn newest_document(pool: &SqlitePool) -> (String, Option<Vec<u8>>, Option<Vec<u8>>) {
    sqlx::query_as(
        "SELECT state, previous_hash, unsigned_xml_sha256 FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(audit_id, payload)` of every `node_state` audit row of `event`, oldest first.
async fn rows(pool: &SqlitePool, event: &str) -> Vec<(i64, serde_json::Value)> {
    let raw: Vec<(i64, String)> = sqlx::query_as(
        "SELECT audit_id, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ? \
         ORDER BY audit_id",
    )
    .bind(FN)
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    raw.into_iter()
        .map(|(id, p)| (id, serde_json::from_str(&p).unwrap()))
        .collect()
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

async fn assert_ledger_clean(pool: &SqlitePool) {
    let violations = prro::db::invariant_scan::scan(pool).await.unwrap();
    assert!(violations.is_empty(), "{violations:?}");
}

/// Time passes beyond the gap after every loss so far (`codes_answer_cleared.rs`, the same).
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

// ─── 1: processed ───

/// The tax service processed the request, its answer was lost and the question right after it
/// went unanswered. The next online sale settles it FIRST: the seed advances to the request's
/// hash with its witness, and only then is the sale minted — chained on the tip the tax service
/// holds, accepted, one send, no `-12`.
#[tokio::test]
async fn a_processed_request_is_settled_before_the_next_online_sale() {
    let rig = trading_register().await;
    let pool = rig.pool();
    let hs = rig.lose_a_code_answer_unasked().await;
    let documents_before = documents(pool).await;
    let (sends_before, lasts_before) = (rig.tax.sends(), rig.tax.lasts());

    assert_eq!(
        rig.sale("after-the-loss").await,
        DocState::Ack,
        "accepted, no -12"
    );

    let (state, previous, own) = newest_document(pool).await;
    assert_eq!(state, "ACK");
    assert_eq!(previous, Some(hs.to_vec()), "the chain: request -> sale");
    assert_eq!(seed(pool).await.map(|s| s.to_vec()), own);
    assert_eq!(rig.tax.sends() - sends_before, 1, "one send");
    assert_eq!(
        rig.tax.lasts() - lasts_before,
        1 + rig.asked_by_a_sale,
        "one question before the sale, then the sale's own confirmation"
    );
    assert_eq!(
        rig.tax.documents_at_question.lock().unwrap()[lasts_before],
        documents_before,
        "asked before the sale exists in the ledger"
    );
    let w = witnesses(pool).await;
    assert_eq!(w, vec![(hs.to_vec(), "T112_CONFIRMED_LATE".to_string())]);

    let ambiguous = rows(pool, AMBIGUOUS).await;
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["trigger"], "before_document");
    assert_eq!(cleared[0].1["requested_by"], "service");
    assert_eq!(cleared[0].1["request_sha256"], hex(&hs));
    let first_of_the_sale: Option<i64> = sqlx::query_scalar(
        "SELECT MIN(audit_id) FROM audit_log WHERE audit_id > ? AND event_type <> ?",
    )
    .bind(ambiguous[0].0)
    .bind(CLEARED)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        first_of_the_sale.expect("the sale leaves audit rows") > cleared[0].0,
        "the clear's row precedes every row of the sale"
    );
    assert!(!rig.marked(), "settled: the mark went with it");
    assert_ledger_clean(pool).await;
}

/// The first request of all — the one made by itself right after the register was added, no document
/// and an empty chain — was processed and its answer lost: the shift open settles it first, and is
/// chained on the request.
#[tokio::test]
async fn a_request_lost_right_after_the_register_was_added_is_settled_before_the_shift_opens() {
    use prro::services::offline_sync::auto_replenish::{
        ask_once_after_added, Failure, Outcome, Settings,
    };
    let rig = fresh_register().await;
    let pool = rig.pool();
    // "No document of this register", then no answer about the request.
    rig.tax.last_q.lock().unwrap().extend([
        Err(DpsError::NotFound),
        Err(DpsError::Transport("connection reset".into())),
    ]);
    rig.tax.push_codes(lost());
    let settings = Settings {
        enabled: true,
        min_free: 50,
        batch: 500,
        check_every: Duration::from_secs(300),
        backoff: Duration::from_secs(3600),
        reach_timeout: Duration::from_millis(200),
    };
    let ctx = signing_ctx_for(CASHIER);
    let reach = Reach(AtomicBool::new(true));

    let outcome = ask_once_after_added(
        &rig.app,
        rig.tax.as_ref(),
        &ctx,
        Some(&reach),
        &settings,
        FN,
    )
    .await;

    assert_eq!(outcome, Outcome::Failed(Failure::Ambiguous));
    assert!(outstanding(pool).await);
    assert_eq!(seed(pool).await, None, "the chain has not moved");
    let hs = rig.tax.code_request_hash(0);

    let open = rig
        .request("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, None, "open")
        .await
        .expect("the shift opens online");

    assert_eq!(open.document_state, DocState::Ack, "accepted, no -12");
    let (_, previous, _) = newest_document(pool).await;
    assert_eq!(previous, Some(hs.to_vec()), "the chain: request -> shift");
    assert_eq!(rig.tax.sends(), 1, "one send");
    assert_eq!(
        witnesses(pool).await,
        vec![(hs.to_vec(), "T112_CONFIRMED_LATE".to_string())]
    );
    assert!(!outstanding(pool).await);
    assert_ledger_clean(pool).await;
}

// ─── 2: not processed, the gap passed ───

/// The tax service did not process the request. Once the gap has passed, the question before the
/// next sale settles it `not_processed`: nothing moves, the sale is built on the seed it always
/// had and is accepted.
#[tokio::test]
async fn a_request_not_processed_is_settled_before_the_next_sale_once_the_gap_has_passed() {
    let rig = trading_register().await;
    let pool = rig.pool();
    rig.tax.lost_answers_are_processed(false);
    let seed_before = seed(pool).await.expect("documents were issued");
    rig.lose_a_code_answer_unasked().await;
    let_the_gap_pass(pool).await;

    assert_eq!(rig.sale("after-the-gap").await, DocState::Ack);

    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "not_processed");
    assert_eq!(cleared[0].1["trigger"], "before_document");
    let (_, previous, _) = newest_document(pool).await;
    assert_eq!(previous, Some(seed_before.to_vec()), "nothing moved");
    assert!(witnesses(pool).await.is_empty(), "no seed witness");
    assert!(!rig.marked(), "settled: the mark went with it");
    assert_ledger_clean(pool).await;
}

// ─── 3: inside the gap ───

/// Inside the gap the old tip proves nothing: the question before the sale is asked, nothing is
/// written, and the sale goes on as before this step existed — here the tax service did not
/// process the request, so it is accepted, and the ambiguity is over with it (a document accepted
/// after it).
#[tokio::test]
async fn inside_the_gap_the_old_tip_writes_nothing_and_the_sale_goes_on() {
    let rig = trading_register().await;
    let pool = rig.pool();
    rig.tax.lost_answers_are_processed(false);
    let seed_before = seed(pool).await.expect("documents were issued");
    rig.lose_a_code_answer_unasked().await;
    let lasts_before = rig.tax.lasts();

    assert_eq!(rig.sale("inside-the-gap").await, DocState::Ack);

    assert!(rows(pool, CLEARED).await.is_empty(), "nothing written");
    assert!(witnesses(pool).await.is_empty());
    let (_, previous, _) = newest_document(pool).await;
    assert_eq!(previous, Some(seed_before.to_vec()));
    assert!(!outstanding(pool).await, "a document accepted after it");
    assert_eq!(
        rig.tax.lasts() - lasts_before,
        1 + rig.asked_by_a_sale,
        "it WAS asked before the sale"
    );
    assert_ledger_clean(pool).await;
}

// ─── 4: no answer again ───

/// The question before the sale goes unanswered too: nothing is written, and the sale goes on
/// exactly as it did before this step existed — signed on the stale seed, one send, `-12`, the
/// document rests `SENDING` and the register stops for a person.
#[tokio::test]
async fn an_unanswered_question_before_the_sale_writes_nothing_and_the_sale_goes_on() {
    let rig = trading_register().await;
    let pool = rig.pool();
    let seed_before = seed(pool).await.expect("documents were issued");
    rig.lose_a_code_answer_unasked().await;
    let (sends_before, lasts_before) = (rig.tax.sends(), rig.tax.lasts());

    rig.tax.push_no_answer();
    let _ = rig.try_sale("no-answer").await;

    let (state, previous, _) = newest_document(pool).await;
    assert_eq!(state, "SENDING", "held");
    assert_eq!(previous, Some(seed_before.to_vec()), "on the stale seed");
    assert_eq!(rig.tax.sends() - sends_before, 1, "one send, refused -12");
    assert_eq!(mode(pool).await, "STOP_MODE");
    assert_eq!(seed(pool).await, Some(seed_before), "the seed did not move");
    assert!(rows(pool, CLEARED).await.is_empty(), "nothing written");
    assert!(witnesses(pool).await.is_empty());
    assert_eq!(
        rig.tax.lasts() - lasts_before,
        1,
        "it WAS asked before the sale (a held sale asks nothing itself)"
    );
    assert!(rig.marked(), "not settled: still worth asking");
}

// ─── 5: no mark ───

/// A register that is not marked is not asked about, and its ledger is not read for it: the sale
/// makes only its own confirmation, whatever the ledger says. Here an outstanding ambiguity is
/// written straight into the ledger past the request's own path, which is what marks a register.
#[tokio::test]
async fn an_unmarked_register_is_not_asked_about() {
    let rig = trading_register().await;
    let pool = rig.pool();
    let lasts_before = rig.tax.lasts();
    assert_eq!(rig.sale("nothing-lost").await, DocState::Ack);
    assert_eq!(rig.tax.lasts() - lasts_before, rig.asked_by_a_sale);

    let seed_now = seed(pool).await.expect("documents were issued");
    let accepted: i64 =
        sqlx::query_scalar("SELECT MAX(lnd) FROM fiscal_documents WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap();
    audit_log::append(
        pool,
        "node_state",
        FN,
        AMBIGUOUS,
        Severity::Critical,
        None,
        Some(
            &serde_json::json!({
                "request_sha256": hex(&[9u8; 32]),
                "built_on_seed": hex(&seed_now),
                "accepted_lnd": accepted,
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(outstanding(pool).await, "outstanding in the ledger");
    assert!(!rig.marked(), "and not marked");

    let lasts_before = rig.tax.lasts();
    assert_eq!(rig.sale("unmarked").await, DocState::Ack);
    assert_eq!(
        rig.tax.lasts() - lasts_before,
        rig.asked_by_a_sale,
        "only the sale's own confirmation"
    );
}

// ─── 6: a stale mark ───

/// A mark that outlived its ambiguity (settled past the paths that clear it — here the row is
/// written straight into the ledger) asks the tax service nothing: the ledger is read first.
#[tokio::test]
async fn a_stale_mark_asks_nothing() {
    let rig = trading_register().await;
    let pool = rig.pool();
    rig.tax.lost_answers_are_processed(false);
    let hs = rig.lose_a_code_answer_unasked().await;
    audit_log::append(
        pool,
        "node_state",
        FN,
        CLEARED,
        Severity::Info,
        None,
        Some(
            &serde_json::json!({ "request_sha256": hex(&hs), "outcome": "not_processed" })
                .to_string(),
        ),
    )
    .await
    .unwrap();
    assert!(!outstanding(pool).await, "nothing outstanding any more");
    assert!(rig.marked(), "the mark outlived it");

    let lasts_before = rig.tax.lasts();
    assert_eq!(rig.sale("stale-mark").await, DocState::Ack);
    assert_eq!(
        rig.tax.lasts() - lasts_before,
        rig.asked_by_a_sale,
        "nothing outstanding, nothing asked"
    );
    assert!(!rig.marked(), "and the stale mark is gone");
}

// ─── 7: a restart ───

/// The service is restarted with the ambiguity outstanding, and the start's own question goes
/// unanswered as well: the register is marked again from the ledger, and the next online sale
/// settles it first and is accepted.
#[tokio::test]
async fn after_a_restart_that_could_not_settle_it_the_next_sale_does() {
    let rig = trading_register().await;
    let hs = rig.lose_a_code_answer_unasked().await;

    rig.tax.push_no_answer();
    let rig = rig.restart().await;
    let pool = rig.pool();
    assert_eq!(mode(pool).await, "ONLINE", "offline-first: not blocked");
    assert!(rows(pool, CLEARED).await.is_empty());
    assert!(outstanding(pool).await, "the start could not settle it");
    assert!(rig.marked(), "the start marked the register again");

    assert_eq!(rig.sale("after-the-restart").await, DocState::Ack);
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["trigger"], "before_document");
    let (_, previous, _) = newest_document(pool).await;
    assert_eq!(previous, Some(hs.to_vec()));
    assert_ledger_clean(pool).await;
}

/// The tax service did not process the request, and the service is restarted once the gap has
/// passed: the start's tip guard finds the register's own last document as the tax service's
/// latest check, and that very answer settles the ambiguity `not_processed`. Nothing is left for
/// a later question — a code request made while the tax service answers no question goes out
/// instead of being refused `CODES_REQUEST_PENDING_CLEAR`.
#[tokio::test]
async fn a_start_that_finds_our_own_last_document_settles_a_request_not_processed() {
    let rig = trading_register().await;
    rig.tax.lost_answers_are_processed(false);
    let seed_before = seed(rig.pool()).await.expect("documents were issued");
    rig.lose_a_code_answer_unasked().await;
    let_the_gap_pass(rig.pool()).await;
    let lasts_before = rig.tax.lasts();

    let rig = rig.restart().await;
    let pool = rig.pool();

    let guard = rows(pool, "TIP_GUARD_OK").await;
    assert_eq!(guard.len(), 1, "{guard:?}");
    assert_eq!(
        guard[0].1["matched_by"], "SERVER_FISCAL_NO",
        "the latest check is our own last document"
    );
    assert_eq!(
        rig.tax.lasts() - lasts_before,
        1,
        "the guard's one question"
    );
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "the start settles it: {cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "not_processed");
    assert_eq!(cleared[0].1["trigger"], "boot_tip_guard");
    assert!(!outstanding(pool).await, "nothing outstanding");
    assert!(!rig.marked(), "nothing to ask before the next document");
    assert_eq!(seed(pool).await, Some(seed_before), "nothing moved");
    assert!(witnesses(pool).await.is_empty(), "no seed witness");

    rig.tax.push_no_answer(); // must not be reached
    rig.tax.push_codes(granted(10));
    rig.request_codes()
        .await
        .expect("nothing to settle first, so the request goes out and is granted");
    assert_eq!(rig.tax.lasts() - lasts_before, 1, "and nothing more asked");
    assert_ledger_clean(pool).await;
}

// ─── 8: the seed is already the request's hash ───

/// The chain seed got to the request's hash another way (an operator's reseed to the tip the tax
/// service named, an adoption) while the ambiguity was still outstanding: it is settled — one Info
/// row `already_there`, nothing asked, nothing else moved — and a later request goes out instead
/// of being refused `CODES_REQUEST_PENDING_CLEAR` for good.
#[tokio::test]
async fn a_seed_that_is_already_the_requests_hash_settles_the_ambiguity() {
    let rig = trading_register().await;
    let pool = rig.pool();
    let hs = rig.lose_a_code_answer_unasked().await;
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(&hs[..])
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let lasts_before = rig.tax.lasts();

    rig.tax.push_codes(granted(10));
    rig.request_codes()
        .await
        .expect("settled, so the request goes out and is granted");

    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["outcome"], "already_there");
    assert_eq!(cleared[0].1["request_sha256"], hex(&hs));
    assert_eq!(cleared[0].1["trigger"], "before_request");
    assert_eq!(rig.tax.lasts(), lasts_before, "nothing asked");
    let w = witnesses(pool).await;
    assert_eq!(w.len(), 1, "only the granted request's witness: {w:?}");
    assert_eq!(w[0].1, "T112");
    assert!(!rig.marked(), "settled: the mark went with it");
}

// ─── 9: an offline document ───

/// A sale issued OFFLINE is not the subject of this step: it is not sent now, and its chain is
/// the drain's business. The register is moved offline by the automatic entry of the same request
/// (the connection is gone); nothing is asked, nothing is written, the ambiguity stays.
#[tokio::test]
async fn a_sale_issued_offline_asks_nothing() {
    let mut rig = trading_register().await;
    let reach = Arc::new(Reach(AtomicBool::new(true)));
    rig.wp = Arc::new(
        InlineWritePath::new(rig.app.clone(), registry(&rig.app, &rig.tax).await)
            .with_reachability(reach.clone()),
    );
    let pool = rig.pool();
    let codes: Vec<String> = (0..5).map(|i| format!("OFF-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
    rig.lose_a_code_answer_unasked().await;
    let (sends_before, lasts_before) = (rig.tax.sends(), rig.tax.lasts());

    reach.0.store(false, Ordering::SeqCst);
    assert_eq!(rig.sale("offline").await, DocState::OfflineLocalAck);

    assert_eq!(mode(pool).await, "OFFLINE");
    assert_eq!(rig.tax.lasts(), lasts_before, "nothing asked");
    assert_eq!(rig.tax.sends(), sends_before, "nothing sent");
    assert!(rows(pool, CLEARED).await.is_empty(), "nothing written");
    assert!(rig.marked(), "kept for the next online document");
}

// ─── 10: the automatic Z ───

/// The automatic Z is an online document like any other and does not come through the ingress
/// binding: it settles the lost answer first as well, and is accepted.
#[tokio::test]
async fn the_automatic_z_settles_it_first_too() {
    let rig = trading_register().await;
    let pool = rig.pool();
    let hs = rig.lose_a_code_answer_unasked().await;
    let ctx = signing_ctx_for(CASHIER);
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let later = (chrono::Utc::now() + chrono::Duration::hours(25)).to_rfc3339();

    let outcome = rig
        .app
        .auto_z_close_over_limit_for_fn(
            FN,
            &FixedClock::from_rfc3339(&later),
            &RuntimeView {
                dps: rig.tax.as_ref(),
                signing_ctx: &ctx,
                fn_sign: &fn_sign,
            },
        )
        .await
        .unwrap();

    assert!(matches!(outcome, AutoZOutcome::Issued), "{outcome:?}");
    let (state, previous, _) = newest_document(pool).await;
    assert_eq!(state, "ACK");
    assert_eq!(previous, Some(hs.to_vec()), "the chain: request -> Z");
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0].1["trigger"], "before_document");
    assert_ledger_clean(pool).await;
}
