//! `prro admin adopt-register`, slice 1 — a register that never issued a document here continues
//! its chain from the tax service's latest document (design brief "adopt a register from the tax
//! service", 2026-12-13, §8.1).
//!
//! The tax service is the scripted double (`common::scripted_dps`) with a peer ledger that holds
//! history from elsewhere and DERIVES `-12` for a document that does not chain onto its tip — so
//! "the first shift open is accepted after adoption" is decided by the double, as the real tax
//! service decides it. The other program's documents are real attached CMS around chosen XML
//! (the committed public test certificate, stubbed signature value).

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use common::scripted_dps::{DpsCall, PeerLedger, ScriptedDps};
use prro::admin::{self, AdminError, AdoptRegisterOutcome};
use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, Protocol};
use prro::db::models::ids::{DocumentId, RequestId};
use prro::db::repositories::delivery_reservation::{self, NewReservation, OperatorResolution};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::tx::with_immediate;
use prro::operator_actions::{ActionRequest, OperatorAction};
use prro::services::reconciliation::adopt::{
    z_counter_after, Adopted, CheckOutcome, DryRun, DryRunVerdict, Refused, TaxService, ZMove,
};
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::inline;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::doc_summary::{parse_doc_summary, DocSummary};
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::App;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000001";
const TN: &str = "12345678";
const CASHIER: &str = "test-cashier";
/// The id the tax service gave the other program's latest document.
const OTHER_ID: &str = "WC-LAST-1";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;

// ─── Signed documents: real attached CMS around chosen content ───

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

/// The register signs its own documents the same way: what it sends can be read back.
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

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A document as another program writes it: single quotes, `ПН ` (windows-1251) before the
/// taxpayer's digits, `body` inside `<DAT>`.
fn other_doc(fiscal_number: &str, tax_number: &str, di: u32, body: &str) -> Vec<u8> {
    let mut xml = format!(
        "<?xml version='1.0' encoding='windows-1251'?><RQ V ='1'><DAT FN='{fiscal_number}' TN='"
    )
    .into_bytes();
    xml.extend_from_slice(&[0xCF, 0xCD, b' ']);
    xml.extend_from_slice(
        format!(
            "{tax_number}' DI='{di}' ZN='0' V='1'>{body}<TS>20261212120000</TS></DAT><MAC>ab</MAC></RQ>"
        )
        .as_bytes(),
    );
    xml
}

fn other_sale() -> Vec<u8> {
    other_doc(FN, TN, 17, "<C T='0'></C>")
}

fn other_z(z_no: u32) -> Vec<u8> {
    other_doc(
        FN,
        TN,
        18,
        &format!("<Z NO='{z_no}'><M T='0' NM='x' SMI='0' SMO='0'/></Z>"),
    )
}

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.to_string(),
        id_sign: vec![],
        data_sign,
    }
}

fn status(open_shift: bool, online: bool) -> StatusSnapshot {
    StatusSnapshot {
        open_shift,
        online,
        last_signer: "other-program".into(),
    }
}

// ─── The stand: a fresh database, the register, its tax service ───

struct Stand {
    _dir: tempfile::TempDir,
    db_path: PathBuf,
    app: App,
    dps: Arc<ScriptedDps>,
    peer: Arc<PeerLedger>,
    sends: Arc<AtomicUsize>,
    idem: AtomicUsize,
}

/// A fresh database with the register configured, started once (the boot bootstraps its node
/// state: ONLINE, shift CLOSED, `next_lnd = 1`, no seed). The tax service has no history yet.
async fn fresh_register() -> Stand {
    let stand = unstarted_register().await;
    stand.start().await;
    assert_eq!(
        stand.seed().await,
        None,
        "fixture: a fresh register has no seed"
    );
    stand
}

/// A fresh database with the register configured and the service never started (`migrate` +
/// `add-fn`): no `node_state` row.
async fn unstarted_register() -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("adopt.db");
    let db = db_path.display().to_string().replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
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
    let peer = PeerLedger::new(app.db().clone(), FN.to_string());
    peer.enable_derived_rejects();
    let sends = Arc::new(AtomicUsize::new(0));
    let dps = Arc::new(
        ScriptedDps::new(Arc::clone(&sends), Arc::new(AtomicUsize::new(0)))
            .with_peer(Arc::clone(&peer)),
    );
    Stand {
        _dir: dir,
        db_path,
        app,
        dps,
        peer,
        sends,
        idem: AtomicUsize::new(0),
    }
}

/// The address the tests' tax service is recorded under.
const ENDPOINT: &str = "https://tax.test.invalid:9443";

/// A register that worked under another program: its latest document on the tax service is
/// `xml` (returned under [`OTHER_ID`]).
async fn register_with_history(xml: &[u8]) -> Stand {
    let stand = fresh_register().await;
    stand.history(OTHER_ID, xml);
    stand
}

impl Stand {
    fn pool(&self) -> &SqlitePool {
        self.app.db()
    }

    /// A (re)start: the boot reconciliation as the supervisor runs it (tip guard on).
    async fn start(&self) {
        let ctx = signing_ctx();
        let fs = fn_sign();
        self.app
            .reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
                dps: self.dps.as_ref(),
                signing_ctx: &ctx,
                fn_sign: &fs,
            }))
            .await
            .expect("boot reconciliation");
    }

    /// The tax service now holds `xml` as the register's latest document, under `id`.
    fn history(&self, id: &str, xml: &[u8]) -> [u8; 32] {
        let tip = sha(xml);
        self.peer
            .history_from_elsewhere(id, attached_cms(xml), tip.to_vec());
        tip
    }

    /// The tax service's next `lastChk` answer: its latest check, or "not found".
    fn last_chk_answers_latest(&self) {
        match self.peer.latest_check() {
            Some(lc) => self.dps.push_last(Ok(ack(&lc.id, lc.data_sign))),
            None => self.dps.push_last(Err(DpsError::NotFound)),
        }
    }

    /// What the tax service answers the adoption: `statusRro`, then its latest check.
    fn answers(&self, open_shift: bool, online: bool) {
        self.dps.push_status(Ok(status(open_shift, online)));
        self.last_chk_answers_latest();
    }

    /// `adopt-register` as the runner runs it: under the register's write lease.
    async fn adopt(&self, next_z: Option<u32>) -> Result<AdoptRegisterOutcome, AdminError> {
        self.adopt_with(self.dps.as_ref(), next_z).await
    }

    async fn adopt_with(
        &self,
        dps: &dyn DpsChannel,
        next_z: Option<u32>,
    ) -> Result<AdoptRegisterOutcome, AdminError> {
        let _lease = self.app.acquire_fn_gate(FN).await;
        let fs = fn_sign();
        let tax = TaxService {
            dps,
            fn_sign: &fs,
            endpoint: Some(ENDPOINT),
        };
        admin::adopt_register_by(self.pool(), FN, tax, None, next_z).await
    }

    /// `adopt-register --dry-run` on `dps`: its report.
    async fn dry_run_with(&self, dps: &dyn DpsChannel, next_z: Option<u32>) -> DryRun {
        let fs = fn_sign();
        let tax = TaxService {
            dps,
            fn_sign: &fs,
            endpoint: Some(ENDPOINT),
        };
        match admin::dry_run_adopt_register(self.pool(), FN, tax, next_z).await {
            Ok(AdoptRegisterOutcome::DryRun { report, .. }) => report,
            other => panic!("expected a dry-run report, got {other:?}"),
        }
    }

    async fn adopted(&self, next_z: Option<u32>) -> Adopted {
        match self.adopt(next_z).await {
            Ok(AdoptRegisterOutcome::Adopted { adopted, .. }) => adopted,
            other => panic!("expected Adopted, got {other:?}"),
        }
    }

    /// One document through the real write path, the tax service answering `sfn` (the peer may
    /// override with a derived `-12`). `confirm` — queue the `lastChk` that confirms an
    /// accepted document.
    async fn issue(
        &self,
        operation: &str,
        sfn: &str,
        confirm: bool,
    ) -> Result<
        prro::runtime::ingress::seam::FiscalOutcome,
        prro::runtime::ingress::seam::FiscalError,
    > {
        let (payload, total) = match operation {
            "SHIFT_OPEN" => (r#"{"opening_sum_kop":0}"#, None),
            "SELL" => (SELL_PAYLOAD, Some(15000)),
            "Z_REPORT" => ("{}", None),
            other => panic!("no payload for {other}"),
        };
        let n = self.idem.fetch_add(1, Ordering::SeqCst);
        let request_id: [u8; 16] = *RequestId::new().as_bytes();
        let payload_sha256_canonical: [u8; 32] = sha(payload.as_bytes());
        let idempotency_key = format!("idem-adopt-{n}");
        let ts = "2026-12-13T09:00:00Z";
        inbox::insert(
            self.pool(),
            &NewInboxEntry {
                request_id,
                fiscal_number: FN.into(),
                protocol: Protocol::Rest,
                operation_type: operation.into(),
                idempotency_key: idempotency_key.clone(),
                payload_json: payload.into(),
                payload_sha256_canonical,
                correlation_id: None,
                signed_by_cashier_id: Some(CASHIER.into()),
                driver_id: Some("drv-test".into()),
                business_ts: Some(ts.into()),
                total_sum_kop: total,
            },
        )
        .await
        .unwrap();
        let row = InboxRow {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: operation.into(),
            idempotency_key,
            status: "NEW".into(),
            payload_json: payload.into(),
            payload_sha256_canonical,
            correlation_id: None,
            received_at: ts.into(),
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some(ts.into()),
            total_sum_kop: total,
        };
        self.dps.push_send(Ok(ack(sfn, vec![])));
        if confirm {
            self.dps.push_last(Ok(ack(sfn, vec![0xDE; 64])));
        }
        let guard = self.app.acquire_fn_gate(FN).await;
        inline::run(
            self.pool(),
            self.app.db_secure(),
            self.dps.as_ref(),
            &signing_ctx(),
            &fn_sign(),
            &guard,
            &row,
            prro::services::time_budget::system_gate(),
        )
        .await
    }

    async fn accepted(&self, operation: &str, sfn: &str) {
        let outcome = self
            .issue(operation, sfn, true)
            .await
            .unwrap_or_else(|e| panic!("{operation} must be accepted: {e:?}"));
        assert_eq!(outcome.document_state, DocState::Ack, "{operation} → ACK");
    }

    // ── reads ──

    /// The node's seed (`None` too when there is no node state yet).
    async fn seed(&self) -> Option<Vec<u8>> {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
        )
        .bind(FN)
        .fetch_optional(self.pool())
        .await
        .unwrap()
        .flatten()
    }

    async fn node(&self) -> (String, String, i64, i64) {
        sqlx::query_as(
            "SELECT mode, shift_state, next_lnd, next_z_report_number FROM node_state \
             WHERE fiscal_number = ?",
        )
        .bind(FN)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn set_node(&self, column_and_value: &str) {
        sqlx::query(&format!(
            "UPDATE node_state SET {column_and_value} WHERE fiscal_number = ?"
        ))
        .bind(FN)
        .execute(self.pool())
        .await
        .unwrap();
    }

    /// `(lnd_at_write, new_seed, source)` of every witness, oldest first.
    async fn witnesses(&self) -> Vec<(i64, Vec<u8>, String)> {
        sqlx::query_as(
            "SELECT lnd_at_write, new_seed, source FROM chain_seed_transitions \
             WHERE fiscal_number = ? ORDER BY rowid",
        )
        .bind(FN)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    async fn projected_tip(&self) -> Option<Vec<u8>> {
        prro::db::repositories::fiscal_documents::active_chain_tip_unsigned_xml_sha256(
            self.pool(),
            FN,
        )
        .await
        .unwrap()
    }

    /// `(severity, actor, payload)` of every audit row of `event`, oldest first.
    async fn rows(&self, event: &str) -> Vec<(String, Option<String>, serde_json::Value)> {
        let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT severity, actor, COALESCE(event_payload_json, '{}') FROM audit_log \
             WHERE event_type = ? ORDER BY audit_id",
        )
        .bind(event)
        .fetch_all(self.pool())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(s, a, p)| (s, a, serde_json::from_str(&p).unwrap()))
            .collect()
    }

    async fn scan_clean(&self, when: &str) {
        let violations = prro::db::invariant_scan::scan(self.pool()).await.unwrap();
        assert!(violations.is_empty(), "{when}: {violations:#?}");
    }

    /// `(doc_type, state, previous_hash, unsigned_xml_sha256)` of the documents, by lnd.
    async fn docs(&self) -> Vec<(String, String, Option<Vec<u8>>, Option<Vec<u8>>)> {
        sqlx::query_as(
            "SELECT doc_type, state, previous_hash, unsigned_xml_sha256 FROM fiscal_documents \
             WHERE fiscal_number = ? ORDER BY lnd",
        )
        .bind(FN)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// Nothing reached the tax service.
    fn no_wire_call(&self) {
        assert!(self.dps.calls().is_empty(), "{:?}", self.dps.calls());
        assert_eq!(self.dps.status_calls(), 0, "no statusRro");
    }

    fn last_chk_calls(&self) -> usize {
        self.dps
            .calls()
            .iter()
            .filter(|c| matches!(c, DpsCall::LastChk(_)))
            .count()
    }

    /// A raw document row, by hand — only to put the ledger in a state a precondition refuses.
    async fn hand_doc(
        &self,
        lnd: i64,
        doc_type: &str,
        state: &str,
        server_fiscal_no: Option<&str>,
        offline_fiscal_no: Option<i64>,
    ) -> [u8; 16] {
        let id = *DocumentId::new().as_bytes();
        let request_id = *RequestId::new().as_bytes();
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical, server_fiscal_no, offline_fiscal_no, \
                unsigned_xml_sha256) \
             VALUES (?, ?, ?, ?, ?, ?, 'b', 't', ?, '2026-12-01T10:00:00Z', '{}', ?, ?, ?, ?)",
        )
        .bind(&id[..])
        .bind(&request_id[..])
        .bind(FN)
        .bind(lnd)
        .bind(doc_type)
        .bind(state)
        .bind(if offline_fiscal_no.is_some() {
            "OFFLINE"
        } else {
            "ONLINE"
        })
        .bind(&[0u8; 32][..])
        .bind(server_fiscal_no)
        .bind(offline_fiscal_no)
        .bind(&sha(format!("hand-made {lnd}").as_bytes())[..])
        .execute(self.pool())
        .await
        .unwrap();
        id
    }
}

/// A refusal on a register that has no seed yet: its code, its WARNING row, and nothing else
/// written (still no seed, no witness, no other adoption row).
async fn assert_refused(
    stand: &Stand,
    result: Result<AdoptRegisterOutcome, AdminError>,
    code: &str,
) {
    match &result {
        Err(AdminError::AdoptRefused { refusal, .. }) => assert_eq!(refusal.code(), code),
        other => panic!("expected the refusal {code}, got {other:?}"),
    }
    assert_eq!(result.as_ref().unwrap_err().exit_code(), 64);
    let refused = stand.rows("REGISTER_ADOPT_REFUSED").await;
    assert_eq!(refused.len(), 1, "one WARNING row: {refused:?}");
    assert_eq!(refused[0].0, "WARNING");
    assert_eq!(refused[0].2["code"], code);
    assert_eq!(refused[0].2["fiscal_number"], FN);
    assert!(
        !refused[0].2["message"].as_str().unwrap_or("").is_empty(),
        "the sentence is recorded: {:?}",
        refused[0].2
    );
    assert_eq!(stand.seed().await, None, "no seed written");
    assert!(stand.witnesses().await.is_empty(), "no witness");
    for event in [
        "REGISTER_ADOPTED_FROM_TAX_SERVICE",
        "REGISTER_ADOPT_NOTHING_TO_DO",
        "REGISTER_CHAIN_START_CONFIRMED",
    ] {
        assert!(stand.rows(event).await.is_empty(), "no {event}");
    }
}

// ═══════════════════════════ the gap, and the exit ═══════════════════════════

/// Teeth for the gap (today's behaviour without adoption): a register with history on the tax
/// service, a fresh database — the first shift open is signed with an empty previous hash, the
/// tax service answers `-12`, the document is held, the register stops. One send only: nothing
/// re-signs or re-sends by itself.
#[tokio::test]
async fn without_adoption_the_first_shift_open_earns_minus_12_and_stops_the_register() {
    let stand = register_with_history(&other_sale()).await;

    let refused = stand.issue("SHIFT_OPEN", "SFN-NEVER", false).await;

    // Held, not accepted: whatever the write path answers its caller, it is not an ACK.
    assert!(
        !matches!(&refused, Ok(o) if o.document_state == DocState::Ack),
        "{refused:?}"
    );
    assert_eq!(stand.sends.load(Ordering::SeqCst), 1, "exactly one send");
    let docs = stand.docs().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(
        (docs[0].0.as_str(), docs[0].1.as_str()),
        ("SHIFT_OPEN", "SENDING")
    );
    assert_eq!(docs[0].2, None, "signed with an empty previous hash");
    assert_eq!(stand.node().await.0, "STOP_MODE");
}

/// Answer 1 of the brief's open questions, pinned on the whole exit path: empty database →
/// shift open → `-12` → stopped → `resolve-operator-pending --resolution not-accepted` (the
/// document rests `REQUIRES_MANUAL_RECONCILIATION`, NOT issued; the shift `CLOSED`; the node
/// back `ONLINE` — nothing else needed) → adopt → the next shift open is accepted, chained from
/// the adopted seed.
#[tokio::test]
async fn the_whole_exit_after_a_refused_first_shift_open() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    refused_first_shift_open_ruled_not_accepted(&stand).await;

    let (state, sfn): (String, Option<String>) = sqlx::query_as(
        "SELECT state, server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(stand.pool())
    .await
    .unwrap();
    assert_eq!(state, "REQUIRES_MANUAL_RECONCILIATION");
    assert_eq!(sfn, None, "not issued");
    let (mode, shift_state, next_lnd, _) = stand.node().await;
    assert_eq!((mode.as_str(), shift_state.as_str()), ("ONLINE", "CLOSED"));
    assert_eq!(next_lnd, 2, "the refused shift open used lnd 1");

    stand.answers(false, true);
    let adopted = stand.adopted(None).await;

    assert_eq!(adopted.adopted_seed, sha(&other));
    assert_eq!(
        stand.witnesses().await,
        vec![(2, sha(&other).to_vec(), "ADOPTED".to_string())]
    );
    stand.scan_clean("after adoption").await;

    stand.accepted("SHIFT_OPEN", "SFN-1").await;
    assert_eq!(stand.sends.load(Ordering::SeqCst), 2);
    let docs = stand.docs().await;
    assert_eq!(docs[1].0, "SHIFT_OPEN");
    assert_eq!(
        docs[1].2.as_deref(),
        Some(&sha(&other)[..]),
        "chained from the adopted seed"
    );
    assert_eq!(stand.node().await.0, "ONLINE");
    stand.scan_clean("after the shift open").await;
}

/// The first shift open on a fresh database earns `-12` and stops the register; the operator
/// rules it not accepted (`resolve-operator-pending --resolution not-accepted`).
async fn refused_first_shift_open_ruled_not_accepted(stand: &Stand) {
    let refused = stand.issue("SHIFT_OPEN", "SFN-NEVER", false).await;
    assert!(
        !matches!(&refused, Ok(o) if o.document_state == DocState::Ack),
        "{refused:?}"
    );
    assert_eq!(stand.node().await.0, "STOP_MODE");
    let reservation: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(stand.pool())
    .await
    .unwrap();
    admin::resolve_operator_pending(
        stand.pool(),
        FN,
        reservation.try_into().unwrap(),
        OperatorResolution::NotAccepted,
    )
    .await
    .expect("the operator's ruling");
}

/// Answer 4, NC-03: the node state lost after adoption on a ledger that HAS a row (the refused
/// first shift open): the start rebuilds the node state from the ledger, and the seed it projects
/// is the adopted one — the `ADOPTED` witness is read like any other. (The rebuilt register is
/// BLOCKED by design: NC-03 never lets a rebuilt register trade by itself.)
#[tokio::test]
async fn a_lost_node_state_is_rebuilt_with_the_adopted_seed() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    refused_first_shift_open_ruled_not_accepted(&stand).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(stand.pool())
        .await
        .unwrap();
    let wire_before = stand.dps.calls().len();

    stand.start().await;

    assert_eq!(
        stand.seed().await.as_deref(),
        Some(&sha(&other)[..]),
        "the adopted seed, projected from its witness"
    );
    let (mode, _, next_lnd, _) = stand.node().await;
    assert_eq!((mode.as_str(), next_lnd), ("BLOCKED", 2));
    assert_eq!(
        stand
            .rows("BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED")
            .await
            .len(),
        1
    );
    assert_eq!(stand.dps.calls().len(), wire_before, "no question asked");
    stand.scan_clean("after the rebuild").await;
}

// ═══════════════════════════ what adoption writes ═══════════════════════════

#[tokio::test]
async fn adoption_writes_the_seed_one_witness_and_a_critical_row() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.answers(false, true);

    let adopted = stand.adopted(None).await;

    assert_eq!(
        adopted.adopted_seed,
        sha(&other),
        "sha256 of the signed content"
    );
    assert_eq!(adopted.previous_seed, None);
    assert_eq!(adopted.dps_last_chk_id, OTHER_ID);
    assert!(adopted.witness_written);
    assert_eq!(stand.seed().await.as_deref(), Some(&sha(&other)[..]));
    assert_eq!(
        stand.witnesses().await,
        vec![(1, sha(&other).to_vec(), "ADOPTED".to_string())],
        "one witness at the next local number"
    );
    let (mode, shift_state, next_lnd, next_z) = stand.node().await;
    assert_eq!((mode.as_str(), shift_state.as_str()), ("ONLINE", "CLOSED"));
    assert_eq!(next_lnd, 1, "the local numbering is not touched");
    assert_eq!(
        next_z, 1,
        "the latest document is not a Z: the Z counter is not touched"
    );
    let rows = stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (severity, actor, p) = &rows[0];
    assert_eq!(severity, "CRITICAL");
    assert_eq!(actor, &None, "the command line's actor");
    assert_eq!(p["fiscal_number"], FN);
    assert_eq!(p["asked_by"], "operator");
    assert_eq!(p["endpoint"], ENDPOINT, "the address asked is recorded");
    assert_eq!(p["dps_last_chk_id"], OTHER_ID);
    assert_eq!(p["adopted_seed"], hex(&sha(&other)));
    assert_eq!(p["previous_seed"], serde_json::Value::Null);
    let cms = stand.peer.latest_check().unwrap().data_sign;
    assert_eq!(p["data_sign_sha256"], hex(&sha(&cms)));
    assert_eq!(p["tip_document"]["kind"], "SALE");
    assert_eq!(p["tip_document"]["di"], 17);
    assert_eq!(p["tip_document"]["offline"], false);
    assert_eq!(p["tip_document"]["ts"], "20261212120000");
    assert_eq!(p["server_status"]["open_shift"], false);
    assert_eq!(p["server_status"]["online"], true);
    assert_eq!(p["server_status"]["last_signer"], "other-program");
    assert_eq!(p["ledger"]["documents"], 0);
    assert_eq!(p["ledger"]["lnd_at_write"], 1);
    assert_eq!(p["witness_written"], true);
    assert_eq!(p["z_counter"]["before"], 1);
    assert_eq!(p["z_counter"]["after"], 1);
    assert_eq!(p["z_counter"]["source"], "unchanged");
    assert_eq!(p["mode_before"], "ONLINE");
    assert_eq!(p["mode_after"], "ONLINE");
    // Exactly two questions to the tax service, nothing sent.
    assert_eq!(stand.dps.status_calls(), 1);
    assert_eq!(stand.last_chk_calls(), 1);
    assert_eq!(stand.sends.load(Ordering::SeqCst), 0);
    stand.scan_clean("after adoption").await;
}

/// Answer 4 (c) and the Z counter: after adoption a whole shift — open, sale, Z — is accepted by
/// a tax service that refuses anything not chained onto its tip; every document chains from the
/// one before, the first from the adopted seed; the oracle is clean after every step. The
/// latest document was the other program's Z No. 41, so our first Z carries 42.
#[tokio::test]
async fn after_adoption_a_whole_shift_chains_from_the_adopted_seed() {
    let other = other_z(41);
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    let adopted = stand.adopted(None).await;
    assert_eq!(
        (adopted.z_before, adopted.z_after, adopted.z_source),
        (1, 42, "tip_document")
    );
    assert_eq!(adopted.tip_kind, "Z(NO=41)");
    stand.scan_clean("after adoption").await;

    stand.accepted("SHIFT_OPEN", "SFN-1").await;
    stand.scan_clean("after the shift open").await;
    stand.accepted("SELL", "SFN-2").await;
    stand.scan_clean("after the sale").await;
    stand.accepted("Z_REPORT", "SFN-3").await;
    stand.scan_clean("after the Z").await;

    let docs = stand.docs().await;
    let kinds: Vec<&str> = docs.iter().map(|d| d.0.as_str()).collect();
    assert_eq!(kinds, vec!["SHIFT_OPEN", "SELL", "Z_REPORT"]);
    assert_eq!(
        docs[0].2.as_deref(),
        Some(&sha(&other)[..]),
        "the shift open chains from the adopted seed"
    );
    assert_eq!(docs[1].2, docs[0].3, "the sale chains from the shift open");
    assert_eq!(docs[2].2, docs[1].3, "the Z chains from the sale");
    assert_eq!(stand.seed().await, docs[2].3, "the seed is the Z's hash");
    let z_number: i64 = sqlx::query_scalar(
        "SELECT z_report_number FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_one(stand.pool())
    .await
    .unwrap();
    assert_eq!(
        z_number, 42,
        "the first Z continues the other program's numbering"
    );
    assert_eq!(stand.node().await.3, 43);
    assert_eq!(
        stand.sends.load(Ordering::SeqCst),
        3,
        "no document was refused"
    );
}

/// Answer 4 (a): a restart right after adoption leaves the register ONLINE with the same seed
/// (the tip guard has no submitted document of ours to compare: no question, no block); after
/// our accepted shift open a restart asks the tax service, whose latest check is that shift
/// open — `TIP_GUARD_OK`, still ONLINE.
#[tokio::test]
async fn a_restart_after_adoption_keeps_the_register_online_with_the_same_seed() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    let last_chk_before = stand.last_chk_calls();

    stand.start().await;

    assert_eq!(stand.node().await.0, "ONLINE");
    assert_eq!(stand.seed().await.as_deref(), Some(&sha(&other)[..]));
    assert_eq!(
        stand.last_chk_calls(),
        last_chk_before,
        "nothing to compare yet"
    );
    assert!(stand.rows("TIP_GUARD_STALE_LEDGER").await.is_empty());
    stand.scan_clean("after the restart").await;

    stand.accepted("SHIFT_OPEN", "SFN-1").await;
    stand.last_chk_answers_latest();
    stand.start().await;

    assert_eq!(stand.node().await.0, "ONLINE");
    assert_eq!(stand.seed().await, stand.docs().await[0].3);
    let ok = stand.rows("TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "{ok:?}");
    assert!(stand.rows("TIP_GUARD_STALE_LEDGER").await.is_empty());
    stand.scan_clean("after the second restart").await;
}

/// Answer 4 (d): a request for offline codes right after adoption signs with the adopted seed,
/// moves the seed to the request and leaves its own witness; the oracle stays clean.
#[tokio::test]
async fn a_code_request_after_adoption_signs_with_the_adopted_seed() {
    use prro::services::offline_sync::offline_code_replenish::{
        OfflineCodeReplenishService, RequestedBy,
    };
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    stand.dps.push_ask_codes(Ok(OfflineCodesResponse {
        codes: vec!["code-1".into(), "code-2".into()],
    }));

    let summary = OfflineCodeReplenishService::replenish_signed_by(
        &stand.app,
        stand.dps.as_ref(),
        &signing_ctx(),
        FN,
        TN,
        1,
        2,
        RequestedBy::Operator,
    )
    .await
    .expect("the code request is accepted");

    assert!(
        summary
            .request_xml
            .contains(&format!("<MAC>{}</MAC>", hex(&sha(&other)))),
        "signed with the adopted seed: {}",
        summary.request_xml
    );
    assert_eq!(
        stand.seed().await.as_deref(),
        Some(&sha(summary.request_xml.as_bytes())[..])
    );
    let sources: Vec<String> = stand.witnesses().await.into_iter().map(|w| w.2).collect();
    assert_eq!(sources, vec!["ADOPTED", "T112"]);
    stand.scan_clean("after the code request").await;
}

/// The NC-03 note of the brief (§3.1): the node state lost after adoption, before any document —
/// the start bootstraps it with no seed (the witness is not read for an empty ledger); adopting
/// again restores the same seed WITHOUT a second witness (the projection already holds it).
#[tokio::test]
async fn a_lost_node_state_after_adoption_is_adopted_again_to_the_same_seed() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(stand.pool())
        .await
        .unwrap();

    stand.start().await;
    assert_eq!(stand.seed().await, None, "bootstrapped without a seed");
    assert_eq!(stand.rows("NODE_STATE_INITIALISED").await.len(), 2);

    stand.answers(false, true);
    let again = stand.adopted(None).await;

    assert_eq!(again.adopted_seed, sha(&other));
    assert!(
        !again.witness_written,
        "the projection already held the seed"
    );
    assert_eq!(stand.seed().await.as_deref(), Some(&sha(&other)[..]));
    assert_eq!(stand.witnesses().await.len(), 1, "still one witness");
    assert_eq!(
        stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await.len(),
        2
    );
    assert_eq!(stand.node().await.3, 1, "the latest document is no Z");
    stand.scan_clean("after adopting again").await;

    // The operator's number from the last printed Z, given once the chain is in step.
    stand.answers(false, true);
    let raised = stand.adopt(Some(42)).await.expect("in step, Z raised");
    assert_eq!(
        raised,
        AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number: FN.into(),
            dps_last_chk_id: OTHER_ID.into(),
            z_raised: Some(ZMove {
                before: 1,
                after: 42,
                source: "operator"
            }),
        }
    );
    assert_eq!(stand.node().await.3, 42);
    stand.scan_clean("after the Z raise").await;
}

/// The Z number is restored too: a node state lost after adoption from the other program's Z
/// No. 41 is bootstrapped with the counter at 1; adopting again restores 42.
#[tokio::test]
async fn re_adoption_after_a_lost_node_state_restores_the_z_number() {
    let stand = register_with_history(&other_z(41)).await;
    stand.answers(false, true);
    assert_eq!(stand.adopted(None).await.z_after, 42);
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(stand.pool())
        .await
        .unwrap();
    stand.start().await;
    assert_eq!(
        stand.node().await.3,
        1,
        "bootstrapped: the counter starts again"
    );

    stand.answers(false, true);
    let again = stand.adopted(None).await;

    assert_eq!(
        (again.z_before, again.z_after, again.z_source),
        (1, 42, "tip_document")
    );
    assert_eq!(stand.node().await.3, 42);
}

/// A request for offline codes as the tax service's latest document: its kind is unknown to the
/// summary (`C(T=112)`) and that does not stop the adoption.
#[tokio::test]
async fn a_code_request_as_the_latest_document_is_adopted() {
    let other = other_doc(FN, TN, 1, "<C T='112'><H SIZE='1'></H></C>");
    let stand = register_with_history(&other).await;
    stand.answers(false, true);

    let adopted = stand.adopted(None).await;

    assert_eq!(adopted.tip_kind, "C(T=112)");
    assert_eq!(adopted.adopted_seed, sha(&other));
}

/// The artifacts real refusals leave — here two first shift opens refused with `-12` and ruled
/// not accepted, rows with their content hashes, local numbers from the allocator — do not stop
/// the adoption; the witness lands above them, the oracle is clean, and the next shift open
/// chains from the adopted seed.
#[tokio::test]
async fn non_issued_artifacts_do_not_stop_the_adoption() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    refused_first_shift_open_ruled_not_accepted(&stand).await;
    refused_first_shift_open_ruled_not_accepted(&stand).await;
    let docs = stand.docs().await;
    assert_eq!(docs.len(), 2);
    for d in &docs {
        assert_eq!(d.1, "REQUIRES_MANUAL_RECONCILIATION");
        assert!(d.3.is_some(), "a real row carries its content hash");
    }
    stand.answers(false, true);

    let adopted = stand.adopted(None).await;

    assert_eq!(adopted.adopted_seed, sha(&other));
    assert_eq!(stand.witnesses().await[0].0, 3, "above both documents");
    let p = &stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert_eq!(p["ledger"]["documents"], 2);
    assert_eq!(p["ledger"]["max_lnd"], 2);
    stand.scan_clean("after adoption over the artifacts").await;
    stand.accepted("SHIFT_OPEN", "SFN-1").await;
    assert_eq!(stand.docs().await[2].2.as_deref(), Some(&sha(&other)[..]));
    stand.scan_clean("after the shift open").await;
}

/// The other resting non-issued states — a refused sale, a sale aborted after signing, a
/// cancelled offline document — cannot be reached by a real flow on a ledger that never issued
/// a document with its shift closed, so they are written by hand (content hashes, signed at
/// genesis, numbered as the allocator would); the adoption admits them too.
#[tokio::test]
async fn hand_made_refusal_artifacts_do_not_stop_the_adoption() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.hand_doc(1, "SELL", "REJECTED", None, None).await;
    stand.hand_doc(2, "SELL", "ABORTED", None, None).await;
    stand.hand_doc(3, "SELL", "CANCELLED", None, Some(7)).await;
    stand.set_node("next_lnd = 4").await;
    stand.answers(false, true);

    let adopted = stand.adopted(None).await;

    assert_eq!(adopted.adopted_seed, sha(&other));
    assert_eq!(stand.witnesses().await[0].0, 4, "above every document");
}

// ═══════════════════════════ idempotency ═══════════════════════════

#[tokio::test]
async fn adopting_twice_writes_nothing_the_second_time() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    stand.answers(false, true);

    let second = stand.adopt(None).await.expect("in step");

    assert_eq!(
        second,
        AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number: FN.into(),
            dps_last_chk_id: OTHER_ID.into(),
            z_raised: None,
        }
    );
    assert_eq!(stand.witnesses().await.len(), 1, "no second witness");
    assert!(stand
        .rows("REGISTER_ADOPT_Z_COUNTER_RAISED")
        .await
        .is_empty());
    assert_eq!(
        stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await.len(),
        1
    );
    let info = stand.rows("REGISTER_ADOPT_NOTHING_TO_DO").await;
    assert_eq!(info.len(), 1, "{info:?}");
    assert_eq!(info[0].0, "INFO");
    assert_eq!(info[0].2["dps_last_chk_id"], OTHER_ID);
    assert_eq!(info[0].2["matched_by"], "CHAIN_TIP_CONTENT");
    assert_eq!(stand.seed().await.as_deref(), Some(&sha(&other)[..]));
}

/// The other program used the register once more after the first adoption: the second
/// adoption moves the seed again, a second witness at the same ordinal, and the newer one wins
/// in the projection.
#[tokio::test]
async fn when_the_tax_services_tip_moves_a_second_adoption_follows_it() {
    let first = other_sale();
    let stand = register_with_history(&first).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    let second_doc = other_doc(FN, TN, 18, "<C T='0'><P N='1'></P></C>");
    stand.history("WC-LAST-2", &second_doc);
    stand.answers(false, true);

    let second = stand.adopted(None).await;

    assert_eq!(second.previous_seed, Some(sha(&first)));
    assert_eq!(second.adopted_seed, sha(&second_doc));
    let w = stand.witnesses().await;
    assert_eq!(w.len(), 2, "{w:?}");
    assert_eq!((w[0].0, w[1].0), (1, 1), "the same ordinal");
    assert_eq!(
        stand.projected_tip().await.as_deref(),
        Some(&sha(&second_doc)[..])
    );
    stand.scan_clean("after the second adoption").await;
}

/// Genesis: the tax service holds no document of the register (`lastChk` not found, or an empty
/// signed content) — nothing to adopt; one INFO row, once.
#[tokio::test]
async fn a_register_without_documents_on_the_tax_service_has_nothing_to_adopt() {
    let stand = fresh_register().await;
    stand.answers(false, true);

    let outcome = stand.adopt(None).await.expect("genesis");

    assert_eq!(
        outcome,
        AdoptRegisterOutcome::Genesis {
            fiscal_number: FN.into(),
            z_raised: None,
        }
    );
    assert_eq!(stand.seed().await, None);
    assert!(stand.witnesses().await.is_empty());
    let info = stand.rows("REGISTER_CHAIN_START_CONFIRMED").await;
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].0, "INFO");

    // An empty signed content says the same; the row is not written twice.
    stand.dps.push_status(Ok(status(false, true)));
    stand.dps.push_last(Ok(ack("EMPTY", vec![])));
    let outcome = stand.adopt(None).await.expect("genesis");
    assert_eq!(
        outcome,
        AdoptRegisterOutcome::Genesis {
            fiscal_number: FN.into(),
            z_raised: None,
        }
    );
    assert_eq!(
        stand.rows("REGISTER_CHAIN_START_CONFIRMED").await.len(),
        1,
        "once"
    );
    assert!(stand
        .rows("REGISTER_ADOPTED_FROM_TAX_SERVICE")
        .await
        .is_empty());

    // The operator's number is honoured on a register without documents too (the same rule).
    stand.answers(false, true);
    let outcome = stand.adopt(Some(7)).await.expect("genesis, Z raised");
    assert_eq!(
        outcome,
        AdoptRegisterOutcome::Genesis {
            fiscal_number: FN.into(),
            z_raised: Some(ZMove {
                before: 1,
                after: 7,
                source: "operator"
            }),
        }
    );
    assert_eq!(stand.node().await.3, 7);
    let raised = stand.rows("REGISTER_ADOPT_Z_COUNTER_RAISED").await;
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].0, "CRITICAL");
    assert_eq!(raised[0].2["matched_by"], "GENESIS");
    assert_eq!(stand.seed().await, None, "no seed");
}

// ═══════════════════════════ the Z counter ═══════════════════════════

/// The Z counter is only ever raised: the tax service's last Z + 1, the operator's number,
/// whichever is higher — never below where it is.
#[test]
fn the_z_counter_is_only_ever_raised() {
    assert_eq!(z_counter_after(1, None, None), (1, "unchanged"));
    assert_eq!(z_counter_after(1, Some(41), None), (42, "tip_document"));
    assert_eq!(z_counter_after(50, Some(41), None), (50, "unchanged"));
    assert_eq!(z_counter_after(42, Some(41), None), (42, "unchanged"));
    assert_eq!(z_counter_after(43, Some(41), None), (43, "unchanged"));
    assert_eq!(z_counter_after(1, None, Some(7)), (7, "operator"));
    assert_eq!(z_counter_after(7, None, Some(7)), (7, "unchanged"));
    assert_eq!(z_counter_after(8, None, Some(7)), (8, "unchanged"));
    assert_eq!(z_counter_after(1, Some(41), Some(60)), (60, "operator"));
    assert_eq!(z_counter_after(1, Some(41), Some(42)), (42, "tip_document"));
    assert_eq!(z_counter_after(1, Some(41), Some(30)), (42, "tip_document"));
}

/// A Z counter above the tax service's last Z stays where it is.
#[tokio::test]
async fn a_z_counter_above_the_tax_services_last_z_stays() {
    let stand = register_with_history(&other_z(41)).await;
    stand.set_node("next_z_report_number = 50").await;
    stand.answers(false, true);

    let adopted = stand.adopted(None).await;

    assert_eq!(
        (adopted.z_before, adopted.z_after, adopted.z_source),
        (50, 50, "unchanged")
    );
    assert_eq!(stand.node().await.3, 50);
}

/// The operator's number raises the counter; one below it is refused before anything is asked.
#[tokio::test]
async fn the_operators_next_z_number_raises_the_counter_and_is_never_lowered() {
    let stand = register_with_history(&other_sale()).await;
    stand.set_node("next_z_report_number = 5").await;

    let below = stand.adopt(Some(4)).await;
    stand.no_wire_call();
    assert_refused(&stand, below, "ADOPT_NEXT_Z_NUMBER_TOO_LOW").await;
    assert_eq!(stand.node().await.3, 5);

    stand.answers(false, true);
    let adopted = stand.adopted(Some(9)).await;
    assert_eq!(
        (adopted.z_before, adopted.z_after, adopted.z_source),
        (5, 9, "operator")
    );
    assert_eq!(stand.node().await.3, 9);
    let p = &stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert_eq!(p["z_counter"]["source"], "operator");
}

/// The boundary: a number EQUAL to the counter is accepted (and changes nothing) — only a
/// number below it is refused.
#[tokio::test]
async fn a_next_z_number_equal_to_the_counter_is_accepted() {
    let stand = register_with_history(&other_sale()).await;
    stand.set_node("next_z_report_number = 5").await;
    stand.answers(false, true);

    let adopted = stand.adopted(Some(5)).await;

    assert_eq!(
        (adopted.z_before, adopted.z_after, adopted.z_source),
        (5, 5, "unchanged")
    );
    assert!(stand.rows("REGISTER_ADOPT_REFUSED").await.is_empty());
}

/// Item A: the chain already in step — the operator's number is NOT dropped: it raises the
/// counter in its own write transaction, with a CRITICAL row naming before, after and source,
/// and the command line says the Z number was raised. A number below the counter is refused
/// before anything is asked; no number writes nothing new.
#[tokio::test]
async fn in_step_the_operators_number_still_raises_the_z_counter() {
    let stand = register_with_history(&other_sale()).await;
    stand.answers(false, true);
    stand.adopted(None).await;
    assert_eq!(stand.node().await.3, 1);

    stand.answers(false, true);
    let raised = stand.adopt(Some(42)).await.expect("in step, Z raised");

    let z = ZMove {
        before: 1,
        after: 42,
        source: "operator",
    };
    assert_eq!(
        raised,
        AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number: FN.into(),
            dps_last_chk_id: OTHER_ID.into(),
            z_raised: Some(z),
        }
    );
    assert_eq!(stand.node().await.3, 42);
    let rows = stand.rows("REGISTER_ADOPT_Z_COUNTER_RAISED").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "CRITICAL");
    assert_eq!(rows[0].2["z_counter"]["before"], 1);
    assert_eq!(rows[0].2["z_counter"]["after"], 42);
    assert_eq!(rows[0].2["z_counter"]["source"], "operator");
    assert_eq!(rows[0].2["dps_last_chk_id"], OTHER_ID);
    assert_eq!(rows[0].2["endpoint"], ENDPOINT);
    assert!(stand.rows("REGISTER_ADOPT_NOTHING_TO_DO").await.is_empty());
    assert_eq!(stand.witnesses().await.len(), 1, "the chain untouched");
    let line = &prro::operator_actions::report(
        "adopt-register",
        &Ok(prro::operator_actions::ActionOutcome::RegisterAdopted(
            raised,
        )),
    )
    .stdout[0];
    assert!(
        line.contains("next_z_report_number=42 (raised from 1, z_source=operator)")
            && line.contains("only the Z number was raised"),
        "{line}"
    );
    stand.scan_clean("after the Z raise").await;

    // Below the counter: refused before anything is asked.
    let status_calls = stand.dps.status_calls();
    let lower = stand.adopt(Some(10)).await;
    assert_eq!(stand.dps.status_calls(), status_calls, "nothing asked");
    match lower {
        Err(AdminError::AdoptRefused { refusal, .. }) => {
            assert_eq!(refusal.code(), "ADOPT_NEXT_Z_NUMBER_TOO_LOW")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(stand.node().await.3, 42);

    // No number: nothing new.
    stand.answers(false, true);
    let again = stand.adopt(None).await.expect("in step");
    assert_eq!(
        again,
        AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number: FN.into(),
            dps_last_chk_id: OTHER_ID.into(),
            z_raised: None,
        }
    );
    assert_eq!(stand.rows("REGISTER_ADOPT_Z_COUNTER_RAISED").await.len(), 1);
    assert_eq!(stand.node().await.3, 42);
}

// ═══════════════════════════ a fresh database ═══════════════════════════

/// Item 1: a database the service never started with (`migrate` + `add-fn`) is adopted in one
/// step: the adopting transaction creates the initial node state with the boot's own
/// initialiser (its `NODE_STATE_INITIALISED` row), then the seed. The next start takes the
/// already-initialised path and keeps the seed and the Z counter; the first shift open is
/// accepted, a restart ends in `TIP_GUARD_OK`, the oracle is clean.
#[tokio::test]
async fn a_fresh_database_is_adopted_in_one_step() {
    let other = other_z(41);
    let stand = unstarted_register().await;
    stand.history(OTHER_ID, &other);
    assert_eq!(
        node_state_rows(stand.pool()).await,
        0,
        "fixture: never started"
    );
    stand.answers(false, true);

    let adopted = stand.adopted(None).await;

    assert_eq!(adopted.adopted_seed, sha(&other));
    assert_eq!(adopted.previous_seed, None);
    assert_eq!((adopted.z_before, adopted.z_after), (1, 42));
    assert_eq!(
        node_state_rows(stand.pool()).await,
        1,
        "created by the adoption"
    );
    let initialised = stand.rows("NODE_STATE_INITIALISED").await;
    assert_eq!(initialised.len(), 1, "{initialised:?}");
    assert_eq!(initialised[0].2["branch"], "a", "the boot's own row");
    assert_eq!(
        stand.witnesses().await,
        vec![(1, sha(&other).to_vec(), "ADOPTED".to_string())]
    );
    stand.scan_clean("after the adoption").await;

    stand.start().await;

    assert_eq!(
        stand.rows("NODE_STATE_INITIALISED").await.len(),
        1,
        "the start does not initialise again"
    );
    assert_eq!(stand.rows("NODE_STATE_BOOT_IDEMPOTENT").await.len(), 1);
    assert_eq!(
        stand.seed().await.as_deref(),
        Some(&sha(&other)[..]),
        "seed kept"
    );
    let (mode, shift_state, next_lnd, next_z) = stand.node().await;
    assert_eq!(
        (mode.as_str(), shift_state.as_str(), next_lnd, next_z),
        ("ONLINE", "CLOSED", 1, 42),
        "the Z counter kept"
    );

    stand.accepted("SHIFT_OPEN", "SFN-1").await;
    assert_eq!(stand.docs().await[0].2.as_deref(), Some(&sha(&other)[..]));
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.rows("TIP_GUARD_OK").await.len(), 1);
    assert_eq!(stand.node().await.0, "ONLINE");
    stand.scan_clean("after the restart").await;
}

/// Item 1: a refusal on a fresh database leaves NO node state (it is created only by the
/// transaction that adopts); the next start initialises normally, and adopting after it works.
#[tokio::test]
async fn a_refusal_on_a_fresh_database_creates_no_node_state() {
    let other = other_sale();
    let stand = unstarted_register().await;
    stand.history(OTHER_ID, &other);
    stand.answers(true, true);

    let refused = stand.adopt(None).await;

    assert_refused(&stand, refused, "ADOPT_SHIFT_OPEN_ON_SERVER").await;
    assert_eq!(node_state_rows(stand.pool()).await, 0, "nothing created");
    assert!(stand.rows("NODE_STATE_INITIALISED").await.is_empty());

    stand.start().await;
    assert_eq!(
        stand.rows("NODE_STATE_INITIALISED").await.len(),
        1,
        "the start initialises"
    );
    assert_eq!(stand.seed().await, None);

    stand.answers(false, true);
    assert_eq!(stand.adopted(None).await.adopted_seed, sha(&other));
}

// ═══════════════════════════ the dry run ═══════════════════════════

/// The database's change counter, read on a connection of its own: any commit by another
/// connection moves it.
async fn data_version(conn: &mut sqlx::SqliteConnection) -> i64 {
    sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(conn)
        .await
        .unwrap()
}

async fn audit_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn outcome_of<'a>(report: &'a DryRun, check: &str) -> &'a CheckOutcome {
    &report
        .checks
        .iter()
        .find(|c| c.check == check)
        .unwrap_or_else(|| panic!("no line {check:?} in {report:#?}"))
        .outcome
}

fn refuses(report: &DryRun, check: &str, code: &str) {
    match outcome_of(report, check) {
        CheckOutcome::WouldRefuse(refusal) => assert_eq!(refusal.code(), code, "{check}"),
        other => panic!("{check}: expected {code}, got {other:?}"),
    }
}

fn ok_with(report: &DryRun, check: &str, words: &str) {
    match outcome_of(report, check) {
        CheckOutcome::Ok(found) => assert!(found.contains(words), "{check}: {found}"),
        other => panic!("{check}: expected ok, got {other:?}"),
    }
}

fn not_evaluated(report: &DryRun, check: &str) {
    assert!(
        matches!(outcome_of(report, check), CheckOutcome::NotEvaluated(_)),
        "{check}: {:?}",
        outcome_of(report, check)
    );
}

/// Item 2: the operator's case — a register trading in another program with its shift OPEN on
/// the tax service, on a database the service never started with. The dry run does not stop at
/// the open shift: it reads the latest document to the end (envelope, content with its length
/// and hash, the fields, both register / taxpayer pairs), says what the seed and the Z counter
/// would become, and gives the verdict. It writes nothing — no node state, no audit row, no
/// commit at all — and holds no write lock while it asks.
#[tokio::test]
async fn the_dry_run_reads_everything_and_writes_nothing() {
    let other = other_z(41);
    let stand = unstarted_register().await;
    stand.history(OTHER_ID, &other);
    stand.answers(true, true);
    let probe = LockProbe::new(Arc::clone(&stand.dps), &stand.db_path).await;
    let mut observer = {
        use sqlx::ConnectOptions;
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&stand.db_path)
            .connect()
            .await
            .unwrap()
    };
    let version = data_version(&mut observer).await;
    let audits = audit_rows(stand.pool()).await;

    let report = stand.dry_run_with(&probe, None).await;

    ok_with(&report, "node state", "none yet");
    ok_with(&report, "mode", "ONLINE");
    ok_with(&report, "shift (here)", "closed");
    refuses(&report, "shift (tax service)", "ADOPT_SHIFT_OPEN_ON_SERVER");
    ok_with(&report, "offline (tax service)", "online");
    ok_with(&report, "lastChk", OTHER_ID);
    ok_with(&report, "envelope", "readable");
    ok_with(
        &report,
        "content",
        &format!("{} bytes, sha256 {}", other.len(), hex(&sha(&other))),
    );
    ok_with(
        &report,
        "fields",
        "kind Z(NO=41), Z number 41, local number 18, date 20261212120000",
    );
    ok_with(
        &report,
        "register (FN)",
        &format!("{FN} = this register's {FN}"),
    );
    ok_with(
        &report,
        "taxpayer (TN)",
        &format!("{TN} = this register's {TN}"),
    );
    ok_with(
        &report,
        "latest document kind",
        "not an offline session's BEGIN",
    );
    ok_with(
        &report,
        "seed",
        &format!("would become {} (now none)", hex(&sha(&other))),
    );
    ok_with(
        &report,
        "Z counter",
        "would become 42 (now 1, from the tip_document)",
    );
    assert_eq!(
        report.verdict,
        DryRunVerdict::WouldRefuse(vec!["ADOPT_SHIFT_OPEN_ON_SERVER"])
    );
    assert_eq!(report.exit_code(), 64);

    assert_eq!(
        data_version(&mut observer).await,
        version,
        "nothing committed"
    );
    assert_eq!(audit_rows(stand.pool()).await, audits, "no audit row");
    assert_eq!(node_state_rows(stand.pool()).await, 0, "no node state");
    assert!(
        probe.locked_at.lock().unwrap().is_empty(),
        "a write lock during: {:?}",
        probe.locked_at.lock().unwrap()
    );
    assert_eq!(stand.dps.status_calls(), 1);
    assert_eq!(stand.last_chk_calls(), 1);
}

/// Every refusal is listed, in order, and what cannot be evaluated says so: the shift open
/// here, the register offline on the tax service, an unreadable envelope.
#[tokio::test]
async fn the_dry_run_lists_every_refusal_and_what_was_not_evaluated() {
    let stand = fresh_register().await;
    stand
        .peer
        .history_from_elsewhere(OTHER_ID, b"not a CMS".to_vec(), vec![0x77; 32]);
    stand.set_node("shift_state = 'OPENED'").await;
    stand.answers(false, false);

    let report = stand.dry_run_with(stand.dps.as_ref(), None).await;

    refuses(&report, "shift (here)", "ADOPT_SHIFT_OPEN");
    refuses(
        &report,
        "offline (tax service)",
        "ADOPT_OFFLINE_SESSION_ON_SERVER",
    );
    refuses(&report, "envelope", "ADOPT_TIP_UNREADABLE");
    for step in [
        "content",
        "fields",
        "register (FN)",
        "taxpayer (TN)",
        "latest document kind",
        "seed",
    ] {
        not_evaluated(&report, step);
    }
    assert_eq!(
        report.verdict,
        DryRunVerdict::WouldRefuse(vec![
            "ADOPT_SHIFT_OPEN",
            "ADOPT_OFFLINE_SESSION_ON_SERVER",
            "ADOPT_TIP_UNREADABLE"
        ])
    );
    assert!(
        stand.rows("REGISTER_ADOPT_REFUSED").await.is_empty(),
        "no row"
    );
}

/// Item F and the foreign-register report: both pairs are shown, digits only and cut — whatever
/// the other document carries — in the dry run, the refusal row and the command line.
#[tokio::test]
async fn a_foreign_document_shows_both_pairs_bounded() {
    let junk_fn = format!("4000-000002script{}", "9".repeat(60));
    let foreign = other_doc(&junk_fn, "87654321", 17, "<C T='0'></C>");
    let stand = register_with_history(&foreign).await;
    stand.answers(false, true);

    let report = stand.dry_run_with(stand.dps.as_ref(), None).await;

    let bounded_fn = format!("4000000002{}", "9".repeat(10));
    match outcome_of(&report, "register (FN)") {
        CheckOutcome::WouldRefuse(refusal) => {
            let text = refusal.message();
            assert!(
                text.contains(&format!(
                    "names register {bounded_fn} and taxpayer 87654321"
                )) && text.contains(&format!("this register is {FN}, taxpayer {TN}")),
                "{text}"
            );
            assert!(!text.contains("script"), "{text}");
        }
        other => panic!("{other:?}"),
    }
    assert!(
        matches!(outcome_of(&report, "taxpayer (TN)"), CheckOutcome::Note(_)),
        "a differing taxpayer number is a note: {report:#?}"
    );
    assert_eq!(
        report.verdict,
        DryRunVerdict::WouldRefuse(vec!["ADOPT_TIP_FOREIGN_REGISTER"])
    );

    stand.answers(false, true);
    let result = stand.adopt(None).await;
    let cli = result.as_ref().unwrap_err().to_string();
    assert!(
        cli.contains(&bounded_fn) && !cli.contains("script"),
        "{cli}"
    );
    assert_refused(&stand, result, "ADOPT_TIP_FOREIGN_REGISTER").await;
    let row = stand.rows("REGISTER_ADOPT_REFUSED").await[0].2.to_string();
    assert!(
        !row.contains("script") && !row.contains(&"9".repeat(21)),
        "{row}"
    );
}

/// The other verdicts and their exit codes: would adopt (0), already in step (0), genesis (0),
/// not answered (75 — unreachable; 77 — refused by the tax service).
#[tokio::test]
async fn the_dry_run_verdicts_and_exit_codes() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    let report = stand.dry_run_with(stand.dps.as_ref(), Some(3)).await;
    assert_eq!(report.verdict, DryRunVerdict::WouldAdopt);
    assert_eq!(report.exit_code(), 0);
    ok_with(&report, "next Z number given", "3, not below the counter 1");
    ok_with(
        &report,
        "Z counter",
        "would become 3 (now 1, from the operator)",
    );

    stand.answers(false, true);
    stand.adopted(None).await;
    stand.answers(false, true);
    let report = stand.dry_run_with(stand.dps.as_ref(), None).await;
    assert_eq!(report.verdict, DryRunVerdict::AlreadyInStep);
    ok_with(&report, "seed", "in step");

    let genesis = fresh_register().await;
    genesis.answers(false, true);
    let report = genesis.dry_run_with(genesis.dps.as_ref(), None).await;
    assert_eq!(report.verdict, DryRunVerdict::Genesis);
    not_evaluated(&report, "envelope");

    genesis
        .dps
        .push_status(Err(DpsError::Transport("connection reset".into())));
    genesis.dps.push_last(Err(DpsError::NotFound));
    let report = genesis.dry_run_with(genesis.dps.as_ref(), None).await;
    assert!(
        matches!(report.verdict, DryRunVerdict::NotAnswered(_)),
        "{report:?}"
    );
    assert_eq!(report.exit_code(), 75);
    not_evaluated(&report, "shift (tax service)");
    ok_with(&report, "lastChk", "genesis");

    genesis.dps.push_status(Ok(status(false, true)));
    genesis.dps.push_last(Err(DpsError::Server {
        code: -13,
        message: "register not registered".into(),
    }));
    let report = genesis.dry_run_with(genesis.dps.as_ref(), None).await;
    assert_eq!(report.exit_code(), 77);
    assert!(matches!(
        outcome_of(&report, "lastChk"),
        CheckOutcome::NotAnswered(_)
    ));
    not_evaluated(&report, "envelope");
}

/// `--next-z-number` is a whole number, 1 or more; blank is none.
#[test]
fn the_next_z_number_argument_is_checked() {
    let parse = |v: Option<&str>| {
        ActionRequest::AdoptRegister {
            fiscal_number: FN.into(),
            next_z_number: v.map(str::to_string),
            dry_run: false,
            resume_after_other_program: false,
        }
        .parse()
    };
    for bad in ["0", "-1", "abc", "1.5"] {
        assert!(parse(Some(bad)).is_err(), "{bad}");
    }
    for (given, want) in [
        (None, None),
        (Some("  "), None),
        (Some(" 7 "), Some(7)),
        (Some("1"), Some(1)),
    ] {
        match parse(given) {
            Ok(OperatorAction::AdoptRegister { next_z_number, .. }) => {
                assert_eq!(next_z_number, want, "{given:?}")
            }
            other => panic!("{given:?}: {other:?}"),
        }
    }
}

// ═══════════════════════════ the local preconditions (no wire call) ═══════════════════════════

/// L5 — the register must be ONLINE.
#[tokio::test]
async fn refused_without_a_wire_call_when_the_register_is_not_online() {
    for mode in ["STOP_MODE", "OFFLINE", "BLOCKED", "GOING_ONLINE"] {
        let stand = register_with_history(&other_sale()).await;
        stand.set_node(&format!("mode = '{mode}'")).await;

        let result = stand.adopt(None).await;

        stand.no_wire_call();
        match &result {
            Err(AdminError::AdoptRefused { refusal, .. }) => match refusal.as_ref() {
                Refused::NodeMode { mode: seen } => assert_eq!(seen, mode),
                other => panic!("{mode}: {other:?}"),
            },
            other => panic!("{mode}: {other:?}"),
        }
        assert_refused(&stand, result, "ADOPT_NODE_MODE").await;
        assert_eq!(stand.node().await.0, mode, "mode unchanged");
    }
}

/// L1 — no delivery in flight (a reservation in a fence state).
#[tokio::test]
async fn refused_without_a_wire_call_while_a_delivery_is_in_flight() {
    let stand = register_with_history(&other_sale()).await;
    let doc = stand.hand_doc(1, "SELL", "SENDING", None, None).await;
    stand.set_node("next_lnd = 2").await;
    with_immediate(stand.pool(), move |tx| {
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

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    assert_refused(&stand, result, "ADOPT_DELIVERY_PENDING").await;
}

/// L1 — no delivery the node still points at (the active reservation pointer).
#[tokio::test]
async fn refused_without_a_wire_call_while_the_node_points_at_a_delivery() {
    let stand = register_with_history(&other_sale()).await;
    stand
        .set_node("active_delivery_reservation_id = X'01010101010101010101010101010101'")
        .await;

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    assert_refused(&stand, result, "ADOPT_DELIVERY_PENDING").await;
}

/// L2 — no document in flight.
#[tokio::test]
async fn refused_without_a_wire_call_while_a_document_is_in_flight() {
    let stand = register_with_history(&other_sale()).await;
    stand.hand_doc(1, "SELL", "SIGNED", None, None).await;
    stand.set_node("next_lnd = 2").await;

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    assert_refused(&stand, result, "ADOPT_DOCUMENT_IN_FLIGHT").await;
}

/// L2 — this slice adopts only a ledger that never issued a document.
#[tokio::test]
async fn refused_without_a_wire_call_when_the_ledger_issued_a_document() {
    for (state, sfn, offline) in [
        ("ACK", Some("SFN-OLD"), None),
        ("REQUIRES_MANUAL_RECONCILIATION", Some("SFN-OLD"), None),
        ("OFFLINE_LOCAL_ACK", None, Some(3)),
    ] {
        let stand = register_with_history(&other_sale()).await;
        stand.hand_doc(1, "SELL", state, sfn, offline).await;
        stand.set_node("next_lnd = 2").await;

        let result = stand.adopt(None).await;

        stand.no_wire_call();
        assert_refused(&stand, result, "ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS").await;
    }
}

/// L3 — no offline session.
#[tokio::test]
async fn refused_without_a_wire_call_while_an_offline_session_is_open() {
    let stand = register_with_history(&other_sale()).await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', '2026-12-08T10:00:00Z')",
    )
    .bind(&[0x5Au8; 16][..])
    .bind(FN)
    .execute(stand.pool())
    .await
    .unwrap();

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    assert_refused(&stand, result, "ADOPT_OFFLINE_SESSION_OPEN").await;
}

/// L4 — the shift closed here: the node's projection…
#[tokio::test]
async fn refused_without_a_wire_call_while_the_shift_is_open() {
    let stand = register_with_history(&other_sale()).await;
    stand.set_node("shift_state = 'OPENED'").await;

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    assert_refused(&stand, result, "ADOPT_SHIFT_OPEN").await;
}

/// L4 — …and every shift row.
#[tokio::test]
async fn refused_without_a_wire_call_while_a_shift_row_is_open() {
    let stand = register_with_history(&other_sale()).await;
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, ?)",
    )
    .bind(&[0x66u8; 16][..])
    .bind(FN)
    .bind(CASHIER)
    .execute(stand.pool())
    .await
    .unwrap();

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    assert_refused(&stand, result, "ADOPT_SHIFT_OPEN").await;
}

/// L0 — a node state lost while the ledger has documents is the start's to rebuild (NC-03), not
/// the adoption's: refused, with that advice, and no node state is created.
#[tokio::test]
async fn refused_without_a_wire_call_without_node_state_over_a_ledger() {
    let stand = register_with_history(&other_sale()).await;
    stand.hand_doc(1, "SELL", "REJECTED", None, None).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(stand.pool())
        .await
        .unwrap();

    let result = stand.adopt(None).await;

    stand.no_wire_call();
    match &result {
        Err(AdminError::AdoptRefused { refusal, .. }) => {
            assert_eq!(refusal.code(), "ADOPT_NO_NODE_STATE");
            assert!(
                refusal
                    .message()
                    .contains("start the service: it rebuilds the node state from the ledger"),
                "the advice: {}",
                refusal.message()
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(stand.rows("REGISTER_ADOPT_REFUSED").await.len(), 1);
    assert_eq!(
        node_state_rows(stand.pool()).await,
        0,
        "no node state created"
    );
}

/// The dry run on a node state lost over a ledger with documents: the node line refuses (the
/// start's NC-03 case), and the lines that read the node state — the mode, the shift here — are
/// "not evaluated", never an "ok" the register's state cannot back.
#[tokio::test]
async fn the_dry_run_without_node_state_over_a_ledger_does_not_call_the_shift_closed() {
    let stand = register_with_history(&other_sale()).await;
    stand.hand_doc(1, "SELL", "REJECTED", None, None).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(stand.pool())
        .await
        .unwrap();
    stand.answers(false, true);

    let report = stand.dry_run_with(stand.dps.as_ref(), None).await;

    refuses(&report, "node state", "ADOPT_NO_NODE_STATE");
    not_evaluated(&report, "mode");
    not_evaluated(&report, "shift (here)");
    assert_eq!(
        report.verdict,
        DryRunVerdict::WouldRefuse(vec!["ADOPT_NO_NODE_STATE"])
    );
}

async fn node_state_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ═══════════════════════════ the tax service's answers ═══════════════════════════

/// S5 — the tax service reports a shift open (operator decision D3).
#[tokio::test]
async fn refused_when_the_tax_service_reports_an_open_shift() {
    let stand = register_with_history(&other_sale()).await;
    stand.answers(true, true);

    let result = stand.adopt(None).await;

    let refused_row = {
        assert_refused(&stand, result, "ADOPT_SHIFT_OPEN_ON_SERVER").await;
        stand.rows("REGISTER_ADOPT_REFUSED").await.remove(0).2
    };
    assert_eq!(refused_row["server_status"]["open_shift"], true);
    assert_eq!(refused_row["dps_last_chk_id"], OTHER_ID);
    assert!(
        refused_row["message"]
            .as_str()
            .unwrap()
            .contains("close the shift (Z report) in the program that opened it"),
        "{refused_row}"
    );
    assert_eq!(stand.sends.load(Ordering::SeqCst), 0);
}

/// S6 — the tax service reports the register offline (another program's session unfinished).
#[tokio::test]
async fn refused_when_the_tax_service_reports_the_register_offline() {
    let stand = register_with_history(&other_sale()).await;
    stand.answers(false, false);

    let result = stand.adopt(None).await;

    assert_refused(&stand, result, "ADOPT_OFFLINE_SESSION_ON_SERVER").await;
    assert_eq!(
        stand.rows("REGISTER_ADOPT_REFUSED").await[0].2["server_status"]["online"],
        false
    );
}

/// S6 — the latest document is an offline session's BEGIN.
#[tokio::test]
async fn refused_when_the_latest_document_is_an_offline_begin() {
    let begin = other_doc(FN, TN, 8, "<C T='109'></C>");
    let stand = register_with_history(&begin).await;
    stand.answers(false, true);

    let result = stand.adopt(None).await;

    assert_refused(&stand, result, "ADOPT_OFFLINE_SESSION_ON_SERVER").await;
}

/// S4 — the latest document is another register's, another taxpayer's, or names no register.
#[tokio::test]
async fn refused_when_the_latest_document_is_not_this_registers() {
    for foreign in [
        other_doc("4000000002", TN, 17, "<C T='0'></C>"),
        b"<RQ V='1'><DAT DI='1'><C T='0'></C></DAT></RQ>".to_vec(),
    ] {
        let stand = register_with_history(&foreign).await;
        stand.answers(false, true);

        let result = stand.adopt(None).await;

        assert_refused(&stand, result, "ADOPT_TIP_FOREIGN_REGISTER").await;
    }
}

/// S4 is the register's number only: the other program writes the 12-digit VAT number into
/// `<DAT TN>` when the taxpayer has one (or `ПН 0` on older shift opens); the adoption proceeds
/// and records both numbers — the CRITICAL row, the command line's NOTE line, the dry run's
/// `note`.
#[tokio::test]
async fn a_differing_taxpayer_number_is_noted_not_refused() {
    let vat = "123456789012";
    let other = other_doc(FN, vat, 17, "<C T='0'></C>");
    let stand = register_with_history(&other).await;
    stand.answers(false, true);
    let report = stand.dry_run_with(stand.dps.as_ref(), None).await;
    match outcome_of(&report, "taxpayer (TN)") {
        CheckOutcome::Note(note) => assert_eq!(
            note,
            &format!(
                "the latest document carries taxpayer number {vat}, this register is configured \
                 with {TN} — check that it is the same taxpayer"
            )
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(report.verdict, DryRunVerdict::WouldAdopt);

    stand.answers(false, true);
    let outcome = stand.adopt(None).await.expect("adopted");

    let adopted = match &outcome {
        AdoptRegisterOutcome::Adopted { adopted, .. } => adopted.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(adopted.adopted_seed, sha(&other));
    let differs = adopted.taxpayer_differs.clone().expect("noted");
    assert_eq!(
        (differs.document.as_deref(), differs.configured.as_str()),
        (Some(vat), TN)
    );
    let p = &stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert_eq!(p["taxpayer_differs"]["document"], vat);
    assert_eq!(p["taxpayer_differs"]["configured"], TN);
    let printed = prro::operator_actions::report(
        "adopt-register",
        &Ok(prro::operator_actions::ActionOutcome::RegisterAdopted(
            outcome,
        )),
    );
    assert_eq!(
        printed.stdout[1],
        format!("ADMIN_ADOPT_REGISTER NOTE {}", differs.message())
    );

    // `ПН 0`, as older versions wrote on shift opens: adopted too.
    let zero = other_doc(FN, "0", 18, "<C T='100'></C>");
    let stand = register_with_history(&zero).await;
    stand.answers(false, true);
    let adopted = stand.adopted(None).await;
    assert_eq!(adopted.adopted_seed, sha(&zero));
    assert_eq!(
        adopted.taxpayer_differs.map(|t| t.document),
        Some(Some("0".to_string()))
    );

    // The same taxpayer: nothing noted.
    let same = register_with_history(&other_sale()).await;
    same.answers(false, true);
    assert_eq!(same.adopted(None).await.taxpayer_differs, None);
    let p = &same.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert_eq!(p["taxpayer_differs"], serde_json::Value::Null);
}

impl Stand {
    /// The register's VAT payer number in its configuration (`None` — it has none).
    async fn set_vat(&self, vat: Option<&str>) {
        sqlx::query("UPDATE fiscal_number_config SET vat_payer_inn = ? WHERE fiscal_number = ?")
            .bind(vat)
            .bind(FN)
            .execute(self.pool())
            .await
            .unwrap();
    }

    /// The dry run's line on the taxpayer (its verdict: would adopt), then the adoption's note
    /// as `(document, configured)` — checked against its CRITICAL row's.
    async fn taxpayer_seen(&self) -> (CheckOutcome, Option<(Option<String>, String)>) {
        self.answers(false, true);
        let report = self.dry_run_with(self.dps.as_ref(), None).await;
        let line = outcome_of(&report, "taxpayer (TN)").clone();
        assert_eq!(report.verdict, DryRunVerdict::WouldAdopt, "{report:#?}");
        self.answers(false, true);
        let adopted = self.adopted(None).await;
        let p = &self.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
        let noted = adopted.taxpayer_differs.map(|t| (t.document, t.configured));
        match &noted {
            None => assert_eq!(p["taxpayer_differs"], serde_json::Value::Null),
            Some((_, configured)) => assert_eq!(&p["taxpayer_differs"]["configured"], configured),
        }
        (line, noted)
    }
}

/// A register with a VAT payer number: its documents carry EITHER number in `<DAT TN>` (the
/// gateway's own carry the VAT number since the header follows `header_tn`; WebCheck's always
/// did) — a latest document naming either is its taxpayer's, nothing noted, the dry run's line
/// names the number it matched. A third number is still noted, with both configured numbers;
/// without a VAT number the tax number alone counts (as before); the register's number check
/// (S4) names both numbers too.
#[tokio::test]
async fn a_tip_carrying_either_of_the_registers_numbers_is_its_taxpayers() {
    let vat = "123456789012";

    // The VAT number.
    let stand = register_with_history(&other_doc(FN, vat, 17, "<C T='0'></C>")).await;
    stand.set_vat(Some(vat)).await;
    let (line, noted) = stand.taxpayer_seen().await;
    assert_eq!(
        line,
        CheckOutcome::Ok(format!("{vat} = this register's {vat}"))
    );
    assert_eq!(noted, None, "the VAT number is the register's");

    // The tax number, on the same kind of register.
    let stand = register_with_history(&other_sale()).await;
    stand.set_vat(Some(vat)).await;
    let (line, noted) = stand.taxpayer_seen().await;
    assert_eq!(
        line,
        CheckOutcome::Ok(format!("{TN} = this register's {TN}"))
    );
    assert_eq!(noted, None, "the tax number is the register's");

    // A third number: noted, naming both of the register's.
    let third = "987654321098";
    let stand = register_with_history(&other_doc(FN, third, 17, "<C T='0'></C>")).await;
    stand.set_vat(Some(vat)).await;
    let (line, noted) = stand.taxpayer_seen().await;
    let both = format!("{TN} or {vat}");
    assert_eq!(
        line,
        CheckOutcome::Note(format!(
            "the latest document carries taxpayer number {third}, this register is configured \
             with {both} — check that it is the same taxpayer"
        ))
    );
    assert_eq!(noted, Some((Some(third.to_string()), both.clone())));

    // The VAT number taken away: the VAT-carrying document is noted against the tax number.
    let stand = register_with_history(&other_doc(FN, vat, 17, "<C T='0'></C>")).await;
    stand.set_vat(None).await;
    let (_, noted) = stand.taxpayer_seen().await;
    assert_eq!(noted, Some((Some(vat.to_string()), TN.to_string())));

    // Another register's document: refused, the expected taxpayer names both numbers.
    let stand = register_with_history(&other_doc("4000000002", vat, 17, "<C T='0'></C>")).await;
    stand.set_vat(Some(vat)).await;
    stand.answers(false, true);
    let result = stand.adopt(None).await;
    let text = result.as_ref().unwrap_err().to_string();
    assert!(
        text.contains(&format!("this register is {FN}, taxpayer {both}")),
        "{text}"
    );
    assert_refused(&stand, result, "ADOPT_TIP_FOREIGN_REGISTER").await;
}

/// The BEGIN check comes before the register check: a BEGIN as the latest document — even one
/// naming another register — is reported as an unfinished offline session, with its advice.
#[tokio::test]
async fn an_offline_begin_is_reported_as_such_before_the_register_check() {
    let begin = other_doc("4000000002", TN, 17, "<C T='109'></C>");
    let stand = register_with_history(&begin).await;
    stand.answers(false, true);

    let result = stand.adopt(None).await;

    assert_refused(&stand, result, "ADOPT_OFFLINE_SESSION_ON_SERVER").await;
}

/// S3 — the latest document's signed content cannot be read.
#[tokio::test]
async fn refused_when_the_latest_document_cannot_be_read() {
    let stand = fresh_register().await;
    stand
        .peer
        .history_from_elsewhere(OTHER_ID, b"not a CMS".to_vec(), vec![0x77; 32]);
    stand.answers(false, true);

    let result = stand.adopt(None).await;

    assert_refused(&stand, result, "ADOPT_TIP_UNREADABLE").await;
}

/// S3, the content step: a readable envelope whose signed content is not empty but is no
/// fiscal document (no `<DAT`) is unreadable at the content step — not reported as another
/// register's document.
#[tokio::test]
async fn a_signed_content_without_a_fiscal_document_is_unreadable_at_the_content_step() {
    let stand = register_with_history(b"<NOTE>not a fiscal document</NOTE>").await;
    stand.answers(false, true);

    let result = stand.adopt(None).await;

    match &result {
        Err(AdminError::AdoptRefused { refusal, .. }) => match refusal.as_ref() {
            Refused::TipUnreadable { stage, .. } => assert_eq!(*stage, "content"),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    assert_refused(&stand, result, "ADOPT_TIP_UNREADABLE").await;
}

/// S1 — a tax service that cannot be asked: nothing written at all, exit 75.
#[tokio::test]
async fn nothing_is_written_when_the_tax_service_cannot_be_asked() {
    let stand = register_with_history(&other_sale()).await;
    stand
        .dps
        .push_status(Err(DpsError::Transport("connection reset".into())));
    let first = stand.adopt(None).await;
    stand.dps.push_status(Ok(status(false, true)));
    stand
        .dps
        .push_last(Err(DpsError::Transport("connection reset".into())));
    let second = stand.adopt(None).await;

    // The server refusing to answer (a signer not registered): not "try later".
    stand.dps.push_status(Err(DpsError::Authorization {
        code: -14,
        kind: prro::transports::dps::error::AuthorizationKind::FiscalNumberNotRegistered,
        message: "signer not registered".into(),
    }));
    let third = stand.adopt(None).await;

    for (result, question) in [(first, "statusRro"), (second, "lastChk")] {
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 75);
        let text = err.to_string();
        assert!(text.contains("could not be reached"), "{text}");
        assert!(text.contains("try again later"), "{text}");
        assert!(text.contains(question), "{text}");
    }
    let err = third.unwrap_err();
    assert_eq!(err.exit_code(), 77);
    let text = err.to_string();
    assert!(text.contains("refused to answer"), "{text}");
    assert!(text.contains("trying again will not help"), "{text}");
    assert!(!text.contains("try again later"), "{text}");

    // One WARNING row each, with the class; nothing else.
    let rows = stand.rows("REGISTER_ADOPT_NOT_ASKED").await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|r| r.0 == "WARNING"));
    let classes: Vec<&str> = rows
        .iter()
        .map(|r| r.2["class"].as_str().unwrap())
        .collect();
    assert_eq!(classes, vec!["TRANSPORT", "TRANSPORT", "REFUSED_BY_SERVER"]);
    assert_eq!(rows[0].2["question"], "statusRro");
    assert_eq!(rows[1].2["question"], "lastChk");
    assert_eq!(rows[0].2["endpoint"], ENDPOINT);
    assert_eq!(stand.seed().await, None);
    assert!(stand.witnesses().await.is_empty());
    for event in [
        "REGISTER_ADOPTED_FROM_TAX_SERVICE",
        "REGISTER_ADOPT_REFUSED",
        "REGISTER_ADOPT_NOTHING_TO_DO",
        "REGISTER_CHAIN_START_CONFIRMED",
    ] {
        assert!(stand.rows(event).await.is_empty(), "no {event}");
    }
}

// ═══════════════════════════ the write transaction ═══════════════════════════

/// The register changes while the tax service is asked (here: someone opens a shift — a breach
/// of the lease, simulated by hand): the write transaction re-checks and refuses; nothing but
/// the WARNING row is written.
#[tokio::test]
async fn a_precondition_broken_during_the_questions_is_refused_in_the_transaction() {
    let stand = register_with_history(&other_sale()).await;
    stand.answers(false, true);
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    stand.dps.hang_last(reached_tx, release_rx);
    let pool = stand.pool().clone();
    let changer = tokio::spawn(async move {
        reached_rx.await.unwrap();
        sqlx::query("UPDATE node_state SET shift_state = 'OPENED' WHERE fiscal_number = ?")
            .bind(FN)
            .execute(&pool)
            .await
            .unwrap();
        release_tx.send(()).unwrap();
    });

    let result = stand.adopt(None).await;
    changer.await.unwrap();

    assert_refused(&stand, result, "ADOPT_SHIFT_OPEN").await;
    let row = &stand.rows("REGISTER_ADOPT_REFUSED").await[0].2;
    assert_eq!(
        row["dps_last_chk_id"], OTHER_ID,
        "refused after the questions"
    );
}

/// The chain seed moves while the tax service is asked: the transaction rolls back (an error,
/// not a refusal — it cannot happen under the lease) and writes nothing.
#[tokio::test]
async fn a_seed_moved_during_the_questions_rolls_the_transaction_back() {
    let stand = register_with_history(&other_sale()).await;
    stand.answers(false, true);
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    stand.dps.hang_last(reached_tx, release_rx);
    let pool = stand.pool().clone();
    let changer = tokio::spawn(async move {
        reached_rx.await.unwrap();
        sqlx::query(
            "UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?",
        )
        .bind(&[0x99u8; 32][..])
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
        release_tx.send(()).unwrap();
    });

    let result = stand.adopt(None).await;
    changer.await.unwrap();

    assert!(
        matches!(result, Err(AdminError::Infrastructure(_))),
        "{result:?}"
    );
    assert_eq!(
        stand.seed().await,
        Some(vec![0x99; 32]),
        "the other writer's seed stays"
    );
    let aborted = stand.rows("REGISTER_ADOPT_ABORTED").await;
    assert_eq!(aborted.len(), 1, "the breach leaves a row: {aborted:?}");
    assert_eq!(aborted[0].0, "CRITICAL");
    assert!(
        aborted[0].2["error"].as_str().unwrap().contains("moved"),
        "{aborted:?}"
    );
    assert!(stand.witnesses().await.is_empty());
    assert!(stand
        .rows("REGISTER_ADOPTED_FROM_TAX_SERVICE")
        .await
        .is_empty());
}

/// A tax service that checks, at every question, that no write transaction holds the database:
/// it tries `BEGIN IMMEDIATE` on its own connection, which waits for nobody.
struct LockProbe {
    inner: Arc<ScriptedDps>,
    conn: tokio::sync::Mutex<sqlx::SqliteConnection>,
    locked_at: Mutex<Vec<&'static str>>,
}

impl LockProbe {
    async fn new(inner: Arc<ScriptedDps>, db: &std::path::Path) -> Self {
        use sqlx::ConnectOptions;
        let conn = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db)
            .busy_timeout(Duration::ZERO)
            .connect()
            .await
            .expect("probe connection");
        Self {
            inner,
            conn: tokio::sync::Mutex::new(conn),
            locked_at: Mutex::new(Vec::new()),
        }
    }

    async fn probe(&self, call: &'static str) {
        let mut conn = self.conn.lock().await;
        match sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await {
            Ok(_) => {
                sqlx::query("ROLLBACK").execute(&mut *conn).await.unwrap();
            }
            Err(_) => self.locked_at.lock().unwrap().push(call),
        }
    }
}

#[async_trait]
impl DpsChannel for LockProbe {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner.send_chk(envelope).await
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        self.inner.send_chk_observed(envelope).await
    }
    async fn last_chk(&self, fn_sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.probe("last_chk").await;
        self.inner.last_chk(fn_sign).await
    }
    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner.ping(envelope).await
    }
    async fn status_rro(&self, fn_sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.probe("status_rro").await;
        self.inner.status_rro(fn_sign).await
    }
    async fn info_rro(&self, fn_sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.inner.info_rro(fn_sign).await
    }
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.inner.ask_offline_codes(envelope).await
    }
}

/// Invariant #1: both questions are asked while no write transaction is open; the probe itself
/// is shown to see one when there is.
#[tokio::test]
async fn both_questions_are_asked_outside_every_write_transaction() {
    let other = other_sale();
    let stand = register_with_history(&other).await;
    let probe = LockProbe::new(Arc::clone(&stand.dps), &stand.db_path).await;
    // The probe can see a held write transaction.
    let mut held = stand.pool().acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *held)
        .await
        .unwrap();
    probe.probe("control").await;
    sqlx::query("ROLLBACK").execute(&mut *held).await.unwrap();
    drop(held);
    assert_eq!(*probe.locked_at.lock().unwrap(), vec!["control"]);
    probe.locked_at.lock().unwrap().clear();

    stand.answers(false, true);
    let outcome = stand.adopt_with(&probe, None).await;

    assert!(
        matches!(outcome, Ok(AdoptRegisterOutcome::Adopted { .. })),
        "{outcome:?}"
    );
    assert!(
        probe.locked_at.lock().unwrap().is_empty(),
        "a write transaction was open during: {:?}",
        probe.locked_at.lock().unwrap()
    );
    assert_eq!(stand.dps.status_calls(), 1);
    assert_eq!(stand.last_chk_calls(), 1);
}

// ═══════════════════════════ the document summary ═══════════════════════════

/// The summary reads the other program's shapes (single quotes, blanks around `=`, a
/// windows-1251 `ПН ` before the taxpayer's digits) and ours; `<CA ..>` is not `<C ..>`.
#[test]
fn the_document_summary_reads_the_shapes_the_tax_service_returns() {
    let z = other_z(4);
    let s = parse_doc_summary(&z);
    assert_eq!(s.fiscal_number.as_deref(), Some(FN));
    assert_eq!(s.tn_digits.as_deref(), Some(TN));
    assert_eq!((s.di, s.z_no), (Some(18), Some(4)));
    assert_eq!(s.zn.as_deref(), Some("0"));
    assert_eq!(s.ts.as_deref(), Some("20261212120000"));
    assert_eq!(s.kind(), "Z(NO=4)");

    let begin = b"<?xml version='1.0' encoding='windows-1251'?><RQ V ='1'><DAT  FN='4000000055' \
                  TN='3000000017' ZN='' DI='8' V='1'><C T='109'></C><TS>1</TS></DAT>\
                  <MAC ID='abc-1'>ff</MAC></RQ>";
    let s = parse_doc_summary(begin);
    assert_eq!(
        (s.kind().as_str(), s.di, s.mac_id.as_deref()),
        ("OFFLINE_BEGIN", Some(8), Some("abc-1"))
    );

    let ours = br#"<RQ NDv="prro" PrV="1" V="1"><DAT DI="0" FN="4000000001" TN="12345678" V="1" ZN="7"><C T="108"></C><TS>20261213090000</TS></DAT><MAC>00</MAC></RQ>"#;
    let s = parse_doc_summary(ours);
    assert_eq!(s.kind(), "SHIFT_OPEN");
    assert_eq!((s.di, s.mac_id.as_deref()), (Some(0), None));
    assert_eq!(s.fiscal_number.as_deref(), Some("4000000001"));

    let s = parse_doc_summary(b"<DAT DI=\"1\"><CA CA=\"x\"></CA><C T=\"0\"></C></DAT>");
    assert_eq!(s.c_type.as_deref(), Some("0"), "<CA> is not <C>");
    let s = parse_doc_summary(b"<DAT\tFN = \"1\"\nTN=\"x9\"><ZN></ZN><Z NO=\" 5 \"/></DAT>");
    assert_eq!(
        s.fiscal_number.as_deref(),
        Some("1"),
        "blanks around '=', a tab"
    );
    assert_eq!(s.tn_digits.as_deref(), Some("9"));
    assert_eq!(s.z_no, Some(5), "<ZN> is not <Z>; the number is trimmed");
}

/// Every kind in words; a code request is a kind the summary does not name.
#[test]
fn every_document_kind_reads_in_words() {
    let kind = |t: &str| {
        DocSummary {
            c_type: Some(t.into()),
            ..DocSummary::default()
        }
        .kind()
    };
    assert_eq!(kind("108"), "SHIFT_OPEN");
    assert_eq!(kind("109"), "OFFLINE_BEGIN");
    assert_eq!(kind("110"), "OFFLINE_END");
    assert_eq!(kind("0"), "SALE");
    assert_eq!(kind("1"), "RETURN");
    assert_eq!(kind("112"), "C(T=112)");
    assert_eq!(DocSummary::default().kind(), "UNKNOWN");
    let z = DocSummary {
        z_no: Some(3),
        c_type: Some("0".into()),
        ..DocSummary::default()
    };
    assert_eq!(z.kind(), "Z(NO=3)", "a Z number names a Z report");
}

/// The FIRST element of a name is the one read, an attribute-less one (`<Z>`, `<C/>`)
/// included — never a later one that happens to carry attributes.
#[test]
fn the_first_element_of_a_name_is_read_even_without_attributes() {
    let s = parse_doc_summary(
        b"<RQ V='1'><DAT FN='4000000001' TN='12345678' DI='5'><Z><Z NO='7'></Z></Z>\
          <C/><C T='0'></C></DAT></RQ>",
    );
    assert_eq!(s.fiscal_number.as_deref(), Some("4000000001"));
    assert_eq!(s.z_no, None, "the first <Z> has no number");
    assert_eq!(s.c_type, None, "the first <C/> has no type");
}

/// The bytes are another program's: an element that ends right after `=`, after blanks that
/// follow `=`, or inside a quoted value that is never closed, is read without a read past its
/// end — no value for the first two, the rest of the element for the third.
#[test]
fn an_element_cut_inside_an_attribute_is_read_without_a_panic() {
    for cut in [&b"<DAT FN=>"[..], b"<DAT FN= >", b"<DAT DI='1' FN=  >"] {
        assert_eq!(
            parse_doc_summary(cut).fiscal_number,
            None,
            "{}",
            String::from_utf8_lossy(cut)
        );
    }
    for cut in [&b"<DAT FN='4000000001>"[..], b"<DAT FN=\"4000000001>"] {
        assert_eq!(
            parse_doc_summary(cut).fiscal_number.as_deref(),
            Some("4000000001"),
            "{}",
            String::from_utf8_lossy(cut)
        );
    }
}

/// Garbage and every truncation read as "nothing readable" — never a panic.
#[test]
fn the_document_summary_never_panics() {
    assert_eq!(parse_doc_summary(b"garbage"), DocSummary::default());
    assert_eq!(parse_doc_summary(b""), DocSummary::default());
    let full = other_z(41);
    for end in 0..=full.len() {
        let _ = parse_doc_summary(&full[..end]);
    }
    for odd in [
        &b"<DAT"[..],
        b"<DAT FN",
        b"<DAT FN=",
        b"<DAT FN='4000",
        b"<DAT FN=4000>",
        b"<C T=\"",
        b"<TS>",
        b"<TS>1",
        b"<Z NO='x'>",
        b"<DAT \xff\xfe FN='1'>",
        "<DAT ПН='1' FN='2'>".as_bytes(),
        b"<MAC ID=''>",
    ] {
        let _ = parse_doc_summary(odd);
    }
    assert_eq!(
        parse_doc_summary(b"<DAT FN='4000").fiscal_number,
        None,
        "no closing '>'"
    );
    assert_eq!(
        parse_doc_summary(b"<DAT FN=4000>").fiscal_number,
        None,
        "an unquoted value"
    );
    assert_eq!(parse_doc_summary(b"<Z NO='x'>").z_no, None);
    assert_eq!(
        parse_doc_summary(b"<MAC ID=''>").mac_id.as_deref(),
        Some("")
    );
    assert_eq!(
        parse_doc_summary("<DAT ПН='1' FN='2'>".as_bytes())
            .fiscal_number
            .as_deref(),
        Some("2")
    );
}
