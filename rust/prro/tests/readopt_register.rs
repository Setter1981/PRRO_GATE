//! `prro admin adopt-register --resume-after-other-program` — re-adoption of a register WITH
//! history here (rehearsal 2, 2026-12-14): the register worked through the gateway, then another
//! program moved its chain on the tax service (or the database was restored from an older copy),
//! the start's tip guard blocks it (`TIP_GUARD_STALE_LEDGER`), and the operator takes it back.
//!
//! The tax service is the scripted double (`common::scripted_dps`) with a peer ledger that
//! derives `-12` for a document that does not chain onto its tip, so "the next shift open chains
//! from the tax service's tip" is decided by the double. The other program's documents are real
//! attached CMS around chosen XML (the committed public test certificate, stubbed signature).
//! Every register and tax number here is invented.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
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
use prro::db::repositories::delivery_reservation::{self, NewReservation};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::tx::with_immediate;
use prro::operator_actions::{self, ActionOutcome, ActionReport};
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome};
use prro::services::reconciliation::adopt::{
    AdoptOptions, Adopted, CheckOutcome, DroppedCodes, DryRun, DryRunVerdict, History, TaxService,
};
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::inline;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;
use prro::transports::dps::GrpcDpsChannel;
use prro::App;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000031";
const TN: &str = "12345670";
const CASHIER: &str = "test-cashier";
/// The id the tax service gave the other program's latest document.
const FOREIGN_ID: &str = "OTHER-Z-3";
/// The address the tests' tax service is recorded under.
const ENDPOINT: &str = "https://tax.test.invalid:9443";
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

/// The other program's Z report No. `z_no`, as it writes it.
fn other_z(z_no: u32) -> Vec<u8> {
    let mut xml =
        format!("<?xml version='1.0' encoding='windows-1251'?><RQ V ='1'><DAT FN='{FN}' TN='")
            .into_bytes();
    xml.extend_from_slice(&[0xCF, 0xCD, b' ']);
    xml.extend_from_slice(
        format!(
            "{TN}' DI='77' ZN='{z_no}' V='1'><Z NO='{z_no}'><M T='0' NM='x' SMI='0' SMO='0'/></Z>\
             <TS>20261214120000</TS></DAT><MAC>ab</MAC></RQ>"
        )
        .as_bytes(),
    );
    xml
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

// ─── The stand ───

struct Stand {
    _dir: tempfile::TempDir,
    app: App,
    dps: Arc<ScriptedDps>,
    peer: Arc<PeerLedger>,
    sends: Arc<AtomicUsize>,
    idem: AtomicUsize,
}

/// A fresh database with the register configured, started once.
async fn fresh_register() -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("readopt.db")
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
    let stand = Stand {
        _dir: dir,
        app,
        dps,
        peer,
        sends,
        idem: AtomicUsize::new(0),
    };
    stand.start().await;
    stand
}

/// A register WITH history here: shift open, sale, Z report No. 1 — all accepted; the tax
/// service's latest check is our Z (`SFN-H3`).
async fn register_with_history_here() -> Stand {
    let stand = fresh_register().await;
    stand.accepted("SHIFT_OPEN", "SFN-H1").await;
    stand.accepted("SELL", "SFN-H2").await;
    stand.accepted("Z_REPORT", "SFN-H3").await;
    let (mode, shift_state, next_lnd, next_z) = stand.node().await;
    assert_eq!(
        (mode.as_str(), shift_state.as_str(), next_lnd, next_z),
        ("ONLINE", "CLOSED", 4, 2),
        "fixture: history here"
    );
    stand.scan_clean("fixture: history here").await;
    stand
}

/// The rehearsal up to the block: history here, then another program moved the chain on the
/// tax service — its latest document is its Z report No. `z_no` — and the gateway starts again:
/// the tip guard blocks the register. `(stand, the other program's Z)`.
async fn blocked_after_another_program(z_no: u32) -> (Stand, Vec<u8>) {
    let stand = register_with_history_here().await;
    let foreign = other_z(z_no);
    stand.history(FOREIGN_ID, &foreign);
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "BLOCKED", "fixture: the start blocks");
    (stand, foreign)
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

    /// The tax service now holds `xml` as the register's latest document, under `id` — written
    /// by another program, our side knows nothing of it.
    fn history(&self, id: &str, xml: &[u8]) {
        self.peer
            .history_from_elsewhere(id, attached_cms(xml), sha(xml).to_vec());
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

    fn opts(consent: bool, next_z: Option<u32>) -> AdoptOptions {
        AdoptOptions {
            next_z_number: next_z,
            resume_after_other_program: consent,
        }
    }

    /// `adopt-register` as the runner runs it: under the register's write lease; `consent` —
    /// `--resume-after-other-program`.
    async fn adopt(
        &self,
        consent: bool,
        next_z: Option<u32>,
    ) -> Result<AdoptRegisterOutcome, AdminError> {
        let _lease = self.app.acquire_fn_gate(FN).await;
        let fs = fn_sign();
        let tax = TaxService {
            dps: self.dps.as_ref(),
            fn_sign: &fs,
            endpoint: Some(ENDPOINT),
        };
        admin::adopt_register_with(self.pool(), FN, tax, None, Self::opts(consent, next_z)).await
    }

    async fn adopted(&self, next_z: Option<u32>) -> (Adopted, AdoptRegisterOutcome) {
        match self.adopt(true, next_z).await {
            Ok(outcome @ AdoptRegisterOutcome::Adopted { .. }) => {
                let AdoptRegisterOutcome::Adopted { adopted, .. } = &outcome else {
                    unreachable!()
                };
                (adopted.clone(), outcome)
            }
            other => panic!("expected Adopted, got {other:?}"),
        }
    }

    /// `adopt-register --dry-run`: its report.
    async fn dry_run(&self, consent: bool) -> DryRun {
        let fs = fn_sign();
        let tax = TaxService {
            dps: self.dps.as_ref(),
            fn_sign: &fs,
            endpoint: Some(ENDPOINT),
        };
        match admin::dry_run_adopt_register_with(self.pool(), FN, tax, Self::opts(consent, None))
            .await
        {
            Ok(AdoptRegisterOutcome::DryRun { report, .. }) => report,
            other => panic!("expected a dry-run report, got {other:?}"),
        }
    }

    /// One document through the real write path, the tax service answering `sfn` (the peer
    /// may override with a derived `-12`), its `lastChk` confirming it.
    async fn accepted(&self, operation: &str, sfn: &str) {
        let row = self.request(operation).await;
        self.dps.push_send(Ok(ack(sfn, vec![])));
        self.dps.push_last(Ok(ack(sfn, vec![0xDE; 64])));
        let outcome = self
            .run_on(self.dps.as_ref(), &row)
            .await
            .unwrap_or_else(|e| panic!("{operation} must be accepted: {e:?}"));
        assert_eq!(outcome.document_state, DocState::Ack, "{operation} → ACK");
    }

    /// `row` through the real write path on `dps`, under the register's write lease.
    async fn run_on(
        &self,
        dps: &dyn DpsChannel,
        row: &InboxRow,
    ) -> Result<FiscalOutcome, FiscalError> {
        let guard = self.app.acquire_fn_gate(FN).await;
        inline::run(
            self.pool(),
            self.app.db_secure(),
            dps,
            &signing_ctx(),
            &fn_sign(),
            &guard,
            row,
            prro::services::time_budget::system_gate(),
        )
        .await
    }

    /// A request of `operation` in the inbox, as the ingress puts it there: its row.
    async fn request(&self, operation: &str) -> InboxRow {
        let (payload, total) = match operation {
            "SHIFT_OPEN" => (r#"{"opening_sum_kop":0}"#, None),
            "SELL" => (SELL_PAYLOAD, Some(15000)),
            "Z_REPORT" => ("{}", None),
            other => panic!("no payload for {other}"),
        };
        let n = self.idem.fetch_add(1, Ordering::SeqCst);
        let request_id: [u8; 16] = *RequestId::new().as_bytes();
        let payload_sha256_canonical: [u8; 32] = sha(payload.as_bytes());
        let idempotency_key = format!("idem-readopt-{n}");
        let ts = "2026-12-14T09:00:00Z";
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
        InboxRow {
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
        }
    }

    // ── reads ──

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

    /// `(mode, shift_state, next_lnd, next_z_report_number)`.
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

    /// Every question asked so far: (`statusRro` count, `lastChk` count, every call).
    fn asked(&self) -> (usize, usize, usize) {
        let last = self
            .dps
            .calls()
            .iter()
            .filter(|c| matches!(c, DpsCall::LastChk(_)))
            .count();
        (self.dps.status_calls(), last, self.dps.calls().len())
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
             VALUES (?, ?, ?, ?, ?, ?, 'b', 't', ?, '2026-12-14T10:00:00Z', '{}', ?, ?, ?, ?)",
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

    async fn open_offline_session_by_hand(&self) {
        sqlx::query(
            "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
             VALUES (?, ?, 'OPEN', '2026-12-14T10:00:00Z')",
        )
        .bind(&[0x5Au8; 16][..])
        .bind(FN)
        .execute(self.pool())
        .await
        .unwrap();
    }
}

/// What the command line prints for an outcome.
fn printed(outcome: AdoptRegisterOutcome) -> ActionReport {
    operator_actions::report(
        "adopt-register",
        &Ok(ActionOutcome::RegisterAdopted(outcome)),
    )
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

/// A refusal on a register with history: its code, exit 64, its one WARNING row, and nothing
/// else written — the seed, the witnesses and the mode as they were.
async fn assert_refused(
    stand: &Stand,
    result: Result<AdoptRegisterOutcome, AdminError>,
    code: &str,
    seed_before: &Option<Vec<u8>>,
    mode_before: &str,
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
    assert_eq!(&stand.seed().await, seed_before, "the seed untouched");
    assert!(stand.witnesses().await.is_empty(), "no witness");
    assert!(stand
        .rows("REGISTER_ADOPTED_FROM_TAX_SERVICE")
        .await
        .is_empty());
    assert_eq!(stand.node().await.0, mode_before, "the mode untouched");
}

// ═══════════════════════════ the rehearsal ═══════════════════════════

/// Rehearsal 2, end to end: a register with history here (open, sale, Z No. 1 — delivered); the
/// other program's Z No. 3 is the tax service's latest → the start BLOCKS → the dry run says
/// "would adopt (a register WITH history …)" → adopted with consent: ONLINE, the seed the
/// tax service's tip, the Z counter its Z + 1, the history here untouched → a restart right after
/// stays ONLINE (the guard takes the adopted tip by content) → the next shift open chains from
/// the tax service's tip, its Z carries No. 4 → a restart stays ONLINE → the oracle is clean at
/// every step.
#[tokio::test]
async fn the_rehearsal_a_register_worked_elsewhere_is_taken_back() {
    let (stand, foreign) = blocked_after_another_program(3).await;
    let ours_before = stand.docs().await;
    let our_z_hash = ours_before[2].3.clone().expect("our Z's content hash");
    assert_eq!(stand.seed().await.as_deref(), Some(&our_z_hash[..]));
    let block = stand.rows("TIP_GUARD_STALE_LEDGER").await;
    assert_eq!(block.len(), 1, "{block:?}");
    assert_eq!(block[0].2["divergence"], "MISMATCH");
    assert_eq!(block[0].2["dps_last_chk_id"], FOREIGN_ID);
    assert_eq!(block[0].2["expected_server_fiscal_no"], "SFN-H3");
    stand.scan_clean("blocked").await;

    // The dry run: a register WITH history, would adopt; nothing written.
    stand.answers(false, true);
    let report = stand.dry_run(true).await;
    assert_eq!(report.verdict, DryRunVerdict::WouldAdopt, "{report:#?}");
    let history = History {
        issued: 3,
        our_last_delivered: Some("SFN-H3".into()),
        tax_service_last: Some(FOREIGN_ID.into()),
    };
    assert_eq!(report.history.as_ref(), Some(&history));
    ok_with(
        &report,
        "mode",
        "BLOCKED by the start's tip check (the tax service's latest document OTHER-Z-3, ours \
         SFN-H3) — the adoption lifts the block",
    );
    ok_with(
        &report,
        "history (here)",
        "issued 3 documents here; our last delivered: SFN-H3 — --resume-after-other-program \
         given",
    );
    ok_with(&report, "documents", "3 here, 3 issued, none in flight");
    ok_with(&report, "offline backlog (here)", "none");
    ok_with(&report, "manual reconciliation (here)", "none");
    ok_with(
        &report,
        "seed",
        &format!(
            "would become {} (now {})",
            hex(&sha(&foreign)),
            hex(&our_z_hash)
        ),
    );
    ok_with(
        &report,
        "Z counter",
        "would become 4 (now 2, from the tip_document)",
    );
    let lines = printed(AdoptRegisterOutcome::DryRun {
        fiscal_number: FN.into(),
        endpoint: Some(ENDPOINT.into()),
        report: report.clone(),
    });
    assert_eq!(lines.exit_code, 0);
    assert_eq!(
        lines.stdout.last().unwrap(),
        "ADMIN_ADOPT_REGISTER DRY_RUN VERDICT would adopt (a register WITH history: issued 3 \
         documents here; our last delivered: SFN-H3; the tax service's last: OTHER-Z-3)"
    );
    assert_eq!(stand.node().await.0, "BLOCKED", "the dry run wrote nothing");
    assert!(stand.witnesses().await.is_empty());

    // Adopted, with the consent.
    stand.answers(false, true);
    let (adopted, outcome) = stand.adopted(None).await;
    assert_eq!(adopted.dps_last_chk_id, FOREIGN_ID);
    assert_eq!(adopted.adopted_seed, sha(&foreign));
    assert_eq!(
        adopted.previous_seed.map(|s| s.to_vec()),
        Some(our_z_hash.clone())
    );
    assert!(adopted.witness_written);
    assert!(adopted.block_lifted);
    assert_eq!(
        (adopted.z_before, adopted.z_after, adopted.z_source),
        (2, 4, "tip_document"),
        "the Z counter raised to the tax service's Z + 1"
    );
    assert_eq!(adopted.history.as_ref(), Some(&history));
    let (mode, shift_state, next_lnd, next_z) = stand.node().await;
    assert_eq!(
        (mode.as_str(), shift_state.as_str(), next_lnd, next_z),
        ("ONLINE", "CLOSED", 4, 4),
        "ONLINE; the local numbering continues"
    );
    assert_eq!(stand.seed().await.as_deref(), Some(&sha(&foreign)[..]));
    assert_eq!(
        stand.witnesses().await,
        vec![(4, sha(&foreign).to_vec(), "ADOPTED".to_string())],
        "the witness above every document here"
    );
    assert_eq!(
        stand.docs().await,
        ours_before,
        "the history here untouched"
    );
    let rows = stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (severity, actor, p) = &rows[0];
    assert_eq!(severity, "CRITICAL");
    assert_eq!(actor, &None);
    assert_eq!(p["with_history"], true);
    assert_eq!(p["history"]["issued_here"], 3);
    assert_eq!(p["history"]["our_last_delivered"], "SFN-H3");
    assert_eq!(p["history"]["tax_service_last"], FOREIGN_ID);
    assert_eq!(p["history"]["consent"], "resume_after_other_program");
    assert_eq!(p["dps_last_chk_id"], FOREIGN_ID);
    assert_eq!(p["previous_seed"], hex(&our_z_hash));
    assert_eq!(p["adopted_seed"], hex(&sha(&foreign)));
    assert_eq!(p["mode_before"], "BLOCKED");
    assert_eq!(p["mode_after"], "ONLINE");
    assert_eq!(p["tip_block_cleared"], true);
    assert_eq!(p["z_counter"]["before"], 2);
    assert_eq!(p["z_counter"]["after"], 4);
    assert_eq!(p["ledger"]["lnd_at_write"], 4);
    let lines = printed(outcome);
    assert_eq!(
        lines.stdout[1],
        "ADMIN_ADOPT_REGISTER NOTE a register WITH history: issued 3 documents here; our last \
         delivered: SFN-H3; the tax service's last: OTHER-Z-3; the history here is kept as it \
         is; the start's tip-check block is lifted: BLOCKED → ONLINE"
    );
    stand.scan_clean("after the re-adoption").await;

    // A restart right after: our newest document is still our old Z, but the tax service's
    // latest IS the adopted tip — the guard takes it by content.
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "ONLINE", "not blocked again");
    let ok = stand.rows("TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 1, "{ok:?}");
    assert_eq!(ok[0].2["matched_by"], "CHAIN_TIP_CONTENT");
    assert_eq!(ok[0].2["dps_last_chk_id"], FOREIGN_ID);
    assert_eq!(stand.rows("TIP_GUARD_STALE_LEDGER").await.len(), 1);
    stand.scan_clean("after the restart").await;

    // The next shift chains from the tax service's tip, and its Z continues the numbering.
    stand.accepted("SHIFT_OPEN", "SFN-N1").await;
    let docs = stand.docs().await;
    assert_eq!(docs[3].0, "SHIFT_OPEN");
    assert_eq!(
        docs[3].2.as_deref(),
        Some(&sha(&foreign)[..]),
        "the shift open is signed with the tax service's tip as its previous hash"
    );
    stand.scan_clean("after the shift open").await;
    stand.accepted("SELL", "SFN-N2").await;
    stand.accepted("Z_REPORT", "SFN-N3").await;
    let z_numbers: Vec<i64> = sqlx::query_scalar(
        "SELECT z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(stand.pool())
    .await
    .unwrap();
    assert_eq!(
        z_numbers,
        vec![1, 4],
        "our Z No. 1, then No. 4 after the other's No. 3"
    );
    assert_eq!(stand.sends.load(Ordering::SeqCst), 6, "nothing refused");
    stand.scan_clean("after the Z").await;

    // A restart: our Z is the tax service's latest — still ONLINE.
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "ONLINE");
    let ok = stand.rows("TIP_GUARD_OK").await;
    assert_eq!(ok.len(), 2, "{ok:?}");
    assert_eq!(ok[1].2["matched_by"], "SERVER_FISCAL_NO");
    stand.scan_clean("after the last restart").await;
}

/// The register still ONLINE (the gateway was not restarted after the other program worked, or
/// the tip guard is switched off): the same re-adoption, no block to lift; a restart after it
/// stays ONLINE.
#[tokio::test]
async fn an_online_register_with_history_is_taken_back_too() {
    let stand = register_with_history_here().await;
    let foreign = other_z(3);
    stand.history(FOREIGN_ID, &foreign);
    stand.answers(false, true);

    let (adopted, outcome) = stand.adopted(None).await;

    assert!(!adopted.block_lifted);
    assert_eq!(adopted.adopted_seed, sha(&foreign));
    assert_eq!(stand.node().await.0, "ONLINE");
    assert_eq!(
        printed(outcome).stdout[1],
        "ADMIN_ADOPT_REGISTER NOTE a register WITH history: issued 3 documents here; our last \
         delivered: SFN-H3; the tax service's last: OTHER-Z-3; the history here is kept as it is",
        "no block to lift, none said"
    );
    let p = &stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert_eq!(p["mode_before"], "ONLINE");
    assert_eq!(p["tip_block_cleared"], false);
    stand.scan_clean("after the re-adoption").await;

    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "ONLINE");
    assert!(stand.rows("TIP_GUARD_STALE_LEDGER").await.is_empty());
    assert_eq!(stand.rows("TIP_GUARD_OK").await.len(), 1);
}

/// The tax service's latest document IS ours: nothing to adopt — "already in step", exit 0, one
/// INFO row, nothing else written; the dry run says so.
#[tokio::test]
async fn nothing_to_adopt_when_the_tax_services_last_is_ours() {
    let stand = register_with_history_here().await;
    let seed = stand.seed().await;
    stand.answers(false, true);
    let report = stand.dry_run(true).await;
    assert_eq!(report.verdict, DryRunVerdict::AlreadyInStep, "{report:#?}");
    ok_with(&report, "seed", "in step");
    let lines = printed(AdoptRegisterOutcome::DryRun {
        fiscal_number: FN.into(),
        endpoint: Some(ENDPOINT.into()),
        report,
    });
    assert_eq!(lines.exit_code, 0);
    assert_eq!(
        lines.stdout.last().unwrap(),
        "ADMIN_ADOPT_REGISTER DRY_RUN VERDICT already in step — the tax service's latest \
         document (SFN-H3) is ours; nothing to adopt"
    );

    stand.answers(false, true);
    let outcome = stand.adopt(true, None).await.expect("in step");

    assert_eq!(
        outcome,
        AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number: FN.into(),
            dps_last_chk_id: "SFN-H3".into(),
            z_raised: None,
        }
    );
    assert_eq!(stand.rows("REGISTER_ADOPT_NOTHING_TO_DO").await.len(), 1);
    assert!(stand.witnesses().await.is_empty());
    assert_eq!(stand.seed().await, seed);
    assert_eq!(stand.node().await.3, 2, "our Z No. 1: the counter stays");
}

// ═══════════════════════════ the refusals, each its own code ═══════════════════════════

/// Without `--resume-after-other-program` a register with history is refused before anything is
/// asked; the sentence names the flag. The dry run without it gives the same verdict.
#[tokio::test]
async fn without_the_consent_a_register_with_history_is_refused() {
    let (stand, _) = blocked_after_another_program(3).await;
    let seed = stand.seed().await;
    let asked = stand.asked();

    let result = stand.adopt(false, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    let text = result.as_ref().unwrap_err().to_string();
    assert!(
        text.contains("issued 3 documents here (our last delivered: SFN-H3)")
            && text.contains("--resume-after-other-program"),
        "{text}"
    );
    assert_refused(
        &stand,
        result,
        "ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS",
        &seed,
        "BLOCKED",
    )
    .await;

    stand.answers(false, true);
    let report = stand.dry_run(false).await;
    refuses(
        &report,
        "history (here)",
        "ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS",
    );
    assert_eq!(
        report.verdict,
        DryRunVerdict::WouldRefuse(vec!["ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS"])
    );
    assert_eq!(report.exit_code(), 64);
}

/// The shift open here (a database restored from a copy taken mid-shift): refused, nothing asked.
#[tokio::test]
async fn refused_while_the_shift_is_open_here() {
    let stand = register_with_history_here().await;
    stand.accepted("SHIFT_OPEN", "SFN-H4").await;
    stand.history(FOREIGN_ID, &other_z(3));
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "BLOCKED");
    let (seed, asked) = (stand.seed().await, stand.asked());

    let result = stand.adopt(true, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    assert_refused(&stand, result, "ADOPT_SHIFT_OPEN", &seed, "BLOCKED").await;
}

/// An offline session open here: refused, nothing asked.
#[tokio::test]
async fn refused_while_an_offline_session_is_open_here() {
    let (stand, _) = blocked_after_another_program(3).await;
    stand.open_offline_session_by_hand().await;
    let (seed, asked) = (stand.seed().await, stand.asked());

    let result = stand.adopt(true, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    assert_refused(
        &stand,
        result,
        "ADOPT_OFFLINE_SESSION_OPEN",
        &seed,
        "BLOCKED",
    )
    .await;
}

/// A document issued offline here and not delivered: refused, nothing asked.
#[tokio::test]
async fn refused_while_an_offline_document_is_undelivered() {
    let (stand, _) = blocked_after_another_program(3).await;
    stand
        .hand_doc(4, "SELL", "OFFLINE_LOCAL_ACK", None, Some(1))
        .await;
    stand.set_node("next_lnd = 5").await;
    let (seed, asked) = (stand.seed().await, stand.asked());

    let result = stand.adopt(true, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    let text = result.as_ref().unwrap_err().to_string();
    assert!(text.contains("1 document(s) issued offline"), "{text}");
    assert_refused(&stand, result, "ADOPT_OFFLINE_BACKLOG", &seed, "BLOCKED").await;
}

/// A delivery reservation in flight (a document held at the wire): refused, nothing asked.
#[tokio::test]
async fn refused_while_a_delivery_is_held() {
    let (stand, _) = blocked_after_another_program(3).await;
    let doc = stand.hand_doc(4, "SELL", "SENDING", None, None).await;
    stand.set_node("next_lnd = 5").await;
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
    let (seed, asked) = (stand.seed().await, stand.asked());

    let result = stand.adopt(true, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    assert_refused(&stand, result, "ADOPT_DELIVERY_PENDING", &seed, "BLOCKED").await;
}

/// An issued document held for manual reconciliation: refused, nothing asked.
#[tokio::test]
async fn refused_while_an_issued_document_awaits_manual_reconciliation() {
    let (stand, _) = blocked_after_another_program(3).await;
    stand
        .hand_doc(
            4,
            "SELL",
            "REQUIRES_MANUAL_RECONCILIATION",
            Some("SFN-HELD"),
            None,
        )
        .await;
    stand.set_node("next_lnd = 5").await;
    let (seed, asked) = (stand.seed().await, stand.asked());

    let result = stand.adopt(true, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    let text = result.as_ref().unwrap_err().to_string();
    assert!(
        text.contains("1 issued document(s) here are held for manual reconciliation"),
        "{text}"
    );
    assert_refused(
        &stand,
        result,
        "ADOPT_MANUAL_RECONCILIATION",
        &seed,
        "BLOCKED",
    )
    .await;
}

/// The tax service reports a shift open (the other program did not close it): refused after
/// its two answers.
#[tokio::test]
async fn refused_while_the_tax_service_reports_a_shift_open() {
    let (stand, _) = blocked_after_another_program(3).await;
    let seed = stand.seed().await;
    stand.answers(true, true);

    let result = stand.adopt(true, None).await;

    assert_refused(
        &stand,
        result,
        "ADOPT_SHIFT_OPEN_ON_SERVER",
        &seed,
        "BLOCKED",
    )
    .await;
}

/// The tax service holds no document of a register that issued documents here (the wrong
/// address): refused, never "genesis".
#[tokio::test]
async fn refused_when_the_tax_service_holds_no_document_of_a_register_with_history() {
    let (stand, _) = blocked_after_another_program(3).await;
    let seed = stand.seed().await;
    stand.dps.push_status(Ok(status(false, true)));
    stand.dps.push_last(Err(DpsError::NotFound));

    let result = stand.adopt(true, None).await;

    assert!(stand
        .rows("REGISTER_CHAIN_START_CONFIRMED")
        .await
        .is_empty());
    assert_refused(
        &stand,
        result,
        "ADOPT_NO_DOCUMENT_ON_SERVER",
        &seed,
        "BLOCKED",
    )
    .await;
}

/// A register blocked for another reason (the node state rebuilt from the ledger, NC-03) is not
/// taken by re-adoption: refused with the mode's own sentence, nothing asked. STOP_MODE too.
#[tokio::test]
async fn refused_when_blocked_for_another_reason_or_stopped() {
    let stand = register_with_history_here().await;
    stand.history(FOREIGN_ID, &other_z(3));
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(stand.pool())
        .await
        .unwrap();
    stand.start().await;
    assert_eq!(stand.node().await.0, "BLOCKED");
    assert_eq!(
        stand
            .rows("BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED")
            .await
            .len(),
        1
    );
    let (seed, asked) = (stand.seed().await, stand.asked());

    let result = stand.adopt(true, None).await;

    assert_eq!(stand.asked(), asked, "nothing asked");
    let text = result.as_ref().unwrap_err().to_string();
    assert!(
        text.contains("not by the start's tip check"),
        "the block's own sentence: {text}"
    );
    assert_refused(&stand, result, "ADOPT_NODE_MODE", &seed, "BLOCKED").await;

    let (stopped, _) = blocked_after_another_program(3).await;
    stopped.set_node("mode = 'STOP_MODE'").await;
    let seed = stopped.seed().await;
    let result = stopped.adopt(true, None).await;
    assert_refused(&stopped, result, "ADOPT_NODE_MODE", &seed, "STOP_MODE").await;
}

/// The dry run names EVERY unmet condition on its own line, each with its own code, in the
/// order the real run refuses.
#[tokio::test]
async fn the_dry_run_names_every_unmet_condition_on_its_own_line() {
    let (stand, _) = blocked_after_another_program(3).await;
    stand
        .hand_doc(4, "SELL", "OFFLINE_LOCAL_ACK", None, Some(1))
        .await;
    stand
        .hand_doc(
            5,
            "RETURN",
            "REQUIRES_MANUAL_RECONCILIATION",
            Some("SFN-HELD-1"),
            None,
        )
        .await;
    stand.hand_doc(6, "SELL", "KVT1", None, Some(2)).await;
    stand
        .hand_doc(7, "SELL", "REQUIRES_MANUAL_RECONCILIATION", None, Some(3))
        .await;
    stand.open_offline_session_by_hand().await;
    stand
        .set_node(
            "next_lnd = 8, shift_state = 'OPENED', \
             active_delivery_reservation_id = X'01010101010101010101010101010101'",
        )
        .await;
    stand.answers(true, true);

    let report = stand.dry_run(true).await;

    let said = |check: &str| match outcome_of(&report, check) {
        CheckOutcome::WouldRefuse(refusal) => refusal.message(),
        other => panic!("{check}: {other:?}"),
    };
    assert_eq!(
        said("offline backlog (here)"),
        "2 document(s) issued offline here have not reached the tax service yet (the first: \
         lnd 4) — go-online and let them be delivered first"
    );
    assert_eq!(
        said("manual reconciliation (here)"),
        "2 issued document(s) here are held for manual reconciliation (the first: lnd 5, \
         RETURN) — settle them first"
    );
    ok_with(&report, "documents", "7 here, 7 issued, none in flight");
    refuses(&report, "delivery", "ADOPT_DELIVERY_PENDING");
    refuses(&report, "offline backlog (here)", "ADOPT_OFFLINE_BACKLOG");
    refuses(
        &report,
        "manual reconciliation (here)",
        "ADOPT_MANUAL_RECONCILIATION",
    );
    refuses(
        &report,
        "offline session (here)",
        "ADOPT_OFFLINE_SESSION_OPEN",
    );
    refuses(&report, "shift (here)", "ADOPT_SHIFT_OPEN");
    refuses(&report, "shift (tax service)", "ADOPT_SHIFT_OPEN_ON_SERVER");
    ok_with(&report, "mode", "BLOCKED by the start's tip check");
    assert_eq!(
        report.verdict,
        DryRunVerdict::WouldRefuse(vec![
            "ADOPT_DELIVERY_PENDING",
            "ADOPT_OFFLINE_BACKLOG",
            "ADOPT_MANUAL_RECONCILIATION",
            "ADOPT_OFFLINE_SESSION_OPEN",
            "ADOPT_SHIFT_OPEN",
            "ADOPT_SHIFT_OPEN_ON_SERVER",
        ])
    );
    assert!(stand.rows("REGISTER_ADOPT_REFUSED").await.is_empty());
}

// ═══════════════════════════ the offline-code pool ═══════════════════════════

/// The register's offline codes: `(code_lnd, dps_code, consumed_at, consumed_by_document_id)`,
/// by the pool's order.
type CodeRow = (i64, Option<String>, Option<String>, Option<Vec<u8>>);

impl Stand {
    async fn codes(&self) -> Vec<CodeRow> {
        sqlx::query_as(
            "SELECT code_lnd, dps_code, consumed_at, consumed_by_document_id FROM offline_codes \
             WHERE fiscal_number = ? ORDER BY code_lnd",
        )
        .bind(FN)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    async fn free_codes(&self) -> usize {
        self.codes().await.iter().filter(|c| c.2.is_none()).count()
    }

    /// `codes` as the tax service handed them out — through the pool's own insert.
    async fn store_codes(&self, codes: Vec<String>) {
        with_immediate(self.pool(), move |tx| {
            Box::pin(async move {
                prro::db::repositories::offline_sessions::insert_dps_codes_tx(tx, FN, &codes)
                    .await
                    .map(|_| ())
                    .map_err(Into::into)
            })
        })
        .await
        .unwrap();
    }
}

fn batch(from: u32, to: u32) -> Vec<String> {
    (from..=to).map(|i| format!("B-CODE-{i:03}")).collect()
}

/// The rehearsal's register with a code it used (bound to our sale, by hand — the documents
/// here are online) and 98 unused codes — the very ones the tax service later handed the other
/// program — blocked at the start after the other program's Z No. 3. `(stand, our sale's id,
/// the consumed code's row, the documents before)`.
async fn blocked_with_98_unused_codes() -> (
    Stand,
    Vec<u8>,
    CodeRow,
    Vec<(String, String, Option<Vec<u8>>, Option<Vec<u8>>)>,
) {
    let stand = register_with_history_here().await;
    let sale: Vec<u8> = sqlx::query_scalar(
        "SELECT document_id FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL'",
    )
    .bind(FN)
    .fetch_one(stand.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO offline_codes (fiscal_number, code_lnd, dps_code, consumed_at, \
            consumed_by_document_id) VALUES (?, 1, 'USED-1', '2026-12-13T10:00:00Z', ?)",
    )
    .bind(FN)
    .bind(&sale)
    .execute(stand.pool())
    .await
    .unwrap();
    stand.store_codes(batch(1, 98)).await;
    assert_eq!(stand.free_codes().await, 98, "fixture");
    let consumed = stand.codes().await.remove(0);
    stand.history(FOREIGN_ID, &other_z(3));
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "BLOCKED", "fixture");
    let docs = stand.docs().await;
    (stand, sale, consumed, docs)
}

/// Re-adoption drops the unused offline codes — the other program may have been given the very
/// same ones — and says so in the dry run, the CRITICAL row and the command line; the consumed
/// code and its document stay; no code is asked for.
#[tokio::test]
async fn a_readoption_drops_the_unused_offline_codes() {
    let (stand, sale, consumed, docs) = blocked_with_98_unused_codes().await;
    stand.answers(false, true);
    let report = stand.dry_run(true).await;
    ok_with(
        &report,
        "offline codes (here)",
        "98 unused offline codes here will be dropped; new ones are requested after the adoption",
    );
    assert_eq!(stand.free_codes().await, 98, "the dry run dropped nothing");

    stand.answers(false, true);
    let (adopted, outcome) = stand.adopted(None).await;

    assert_eq!(
        adopted.offline_codes_dropped,
        Some(DroppedCodes {
            count: 98,
            first: Some("B-CODE-001".into()),
            last: Some("B-CODE-098".into()),
        })
    );
    assert_eq!(stand.free_codes().await, 0, "no unused code left");
    assert_eq!(consumed.3.as_deref(), Some(&sale[..]));
    assert_eq!(
        stand.codes().await,
        vec![consumed],
        "the consumed code stays as it was"
    );
    assert_eq!(stand.docs().await, docs, "the documents untouched");
    let p = &stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert_eq!(p["offline_codes_dropped"]["count"], 98);
    assert_eq!(p["offline_codes_dropped"]["first"], "B-CODE-001");
    assert_eq!(p["offline_codes_dropped"]["last"], "B-CODE-098");
    assert_eq!(
        printed(outcome).stdout[2],
        "ADMIN_ADOPT_REGISTER NOTE 98 unused offline codes dropped (first B-CODE-001, last \
         B-CODE-098) — the other program may hold the same ones; request new ones: prro admin \
         request-offline-codes"
    );
    assert!(
        !stand
            .dps
            .calls()
            .iter()
            .any(|c| matches!(c, DpsCall::AskCodes(_))),
        "no code request"
    );
    stand.scan_clean("after the re-adoption").await;
}

/// After it the pool refills from the tax service's list — the dropped codes among it — and not
/// one of them is skipped as already known: the rows are gone, not marked.
#[tokio::test]
async fn after_a_readoption_the_code_request_stores_the_whole_list() {
    use prro::services::offline_sync::offline_code_replenish::{
        OfflineCodeReplenishService, RequestedBy,
    };
    let (stand, _, consumed, _) = blocked_with_98_unused_codes().await;
    stand.answers(false, true);
    stand.adopted(None).await;
    // The tax service hands out the 95 the other program left, and four new ones.
    let list = [batch(4, 98), batch(99, 102)].concat();
    stand.dps.push_ask_codes(Ok(OfflineCodesResponse {
        codes: list.clone(),
    }));

    let summary = OfflineCodeReplenishService::replenish_signed_by(
        &stand.app,
        stand.dps.as_ref(),
        &signing_ctx(),
        FN,
        TN,
        1,
        99,
        RequestedBy::Operator,
    )
    .await
    .expect("the code request is accepted");

    assert_eq!((summary.inserted, summary.deduped), (99, 0), "none deduped");
    let codes = stand.codes().await;
    assert_eq!(codes[0], consumed);
    let stored: Vec<String> = codes[1..].iter().map(|c| c.1.clone().unwrap()).collect();
    assert_eq!(stored, list, "the whole list, in its order");
    assert_eq!(stand.free_codes().await, 99);
    stand.scan_clean("after the code request").await;
}

/// A first adoption (the register never issued a document here) drops nothing.
#[tokio::test]
async fn a_first_adoption_drops_no_offline_code() {
    let stand = fresh_register().await;
    stand.store_codes(batch(1, 5)).await;
    stand.history(FOREIGN_ID, &other_z(3));
    stand.answers(false, true);
    let report = stand.dry_run(false).await;
    ok_with(
        &report,
        "offline codes (here)",
        "5 unused here, kept — no document was issued here",
    );

    stand.answers(false, true);
    let adopted = match stand.adopt(false, None).await {
        Ok(AdoptRegisterOutcome::Adopted { adopted, .. }) => adopted,
        other => panic!("expected Adopted, got {other:?}"),
    };

    assert_eq!(adopted.offline_codes_dropped, None);
    assert_eq!(stand.free_codes().await, 5, "kept");
    let p = &stand.rows("REGISTER_ADOPTED_FROM_TAX_SERVICE").await[0].2;
    assert!(p["offline_codes_dropped"].is_null(), "{p}");
    assert_eq!(p["with_history"], false);
}

// ═══════════════════════════ a send that never left (#525) ═══════════════════════════

/// A port nothing listens on (bound, never listening, held until the process exits).
async fn closed_port() -> std::net::SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    std::mem::forget(socket);
    addr
}

/// The register's link cut: a send goes to a port nothing listens on, through the REAL gRPC
/// channel — the never-left evidence (`NoResponse{LocalHandshakeFailure}`) is the transport's
/// own; every other question is the stand's scripted tax service.
struct CutLink {
    dps: Arc<ScriptedDps>,
    wire: GrpcDpsChannel,
}

#[async_trait]
impl DpsChannel for CutLink {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.wire.send_chk(e).await
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.wire.send_chk_observed(e).await
    }
    async fn last_chk(&self, s: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.dps.last_chk(s).await
    }
    async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.dps.ping(e).await
    }
    async fn status_rro(&self, s: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.dps.status_rro(s).await
    }
    async fn info_rro(&self, s: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.dps.info_rro(s).await
    }
    async fn ask_offline_codes(&self, e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.dps.ask_offline_codes(e).await
    }
}

/// The tax service answering again, for the return online and the drain: every document taken
/// (`SFN-D0`, `SFN-D1`, …) through the stand's scripted tax service — so its peer sees each one
/// — `lastChk` the last one taken, the register online there.
struct Answering {
    dps: Arc<ScriptedDps>,
    taken: AtomicUsize,
    last: std::sync::Mutex<Option<String>>,
}

#[async_trait]
impl DpsChannel for Answering {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let id = format!("SFN-D{}", self.taken.fetch_add(1, Ordering::SeqCst));
        self.dps.push_send(Ok(ack(&id, vec![])));
        let reply = self.dps.send_chk(e).await;
        if let Ok(a) = &reply {
            *self.last.lock().unwrap() = Some(a.id.clone());
        }
        reply
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(e).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        match self.last.lock().unwrap().clone() {
            Some(id) => Ok(ack(&id, vec![0xDE; 64])),
            None => Err(DpsError::NotFound),
        }
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("ping is not exercised here".into()))
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(status(true, true))
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("no operator list here".into()))
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("no code request here".into()))
    }
}

impl Stand {
    async fn cut_link(&self) -> CutLink {
        let closed = closed_port().await;
        CutLink {
            dps: Arc::clone(&self.dps),
            wire: GrpcDpsChannel::connect_lazy(&format!("http://{closed}"), Duration::from_secs(5))
                .unwrap(),
        }
    }

    /// The state of the document of `request_id`.
    async fn doc_state(&self, request_id: &[u8; 16]) -> Option<String> {
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE request_id = ?")
            .bind(&request_id[..])
            .fetch_optional(self.pool())
            .await
            .unwrap()
    }

    /// The tax service answers again: the return-online probe, then the drain and the online
    /// convergence as the supervisor runs them, until the register is `ONLINE`.
    async fn back_online(&self) {
        let answering = Answering {
            dps: Arc::clone(&self.dps),
            taken: AtomicUsize::new(0),
            last: std::sync::Mutex::new(None),
        };
        let (ctx, fs) = (signing_ctx(), fn_sign());
        prro::services::offline_sync::return_online_probe::run_tick_for_fn(
            self.pool(),
            &answering,
            FN,
            &fs,
        )
        .await
        .expect("probe tick");
        let view = RuntimeView {
            dps: &answering,
            signing_ctx: &ctx,
            fn_sign: &fs,
        };
        for tick in 0..3 {
            self.app
                .drain_offline_backlog_scheduled(FN, &view)
                .await
                .unwrap_or_else(|e| panic!("drain tick {tick}: {e:?}"));
            self.app
                .converge_online_for_fn(FN, &view)
                .await
                .unwrap_or_else(|e| panic!("convergence tick {tick}: {e:?}"));
            if self.node().await.0 == "ONLINE" {
                break;
            }
        }
        assert_eq!(self.node().await.0, "ONLINE", "back online");
    }
}

/// #525 and the settled check: a sale whose send never left (`SENDING → ABORTED`, the register
/// not stopped) and its offline re-issue under the derived request id, then delivered and
/// acknowledged, the shift closed — the register is settled: an `ABORTED` document is a terminal
/// non-issued artifact, not "in flight" and not "manual reconciliation". After the other
/// program's Z it is re-adopted like any other; the history here is kept.
#[tokio::test]
async fn an_aborted_never_left_sale_and_its_drained_reissue_are_settled() {
    let stand = fresh_register().await;
    stand.store_codes(batch(1, 5)).await;
    stand.accepted("SHIFT_OPEN", "SFN-H1").await;

    // The link cut: the sale never leaves; aborted, and the same request issued offline.
    let sale = stand.request("SELL").await;
    let outcome = stand
        .run_on(&stand.cut_link().await, &sale)
        .await
        .expect("the same request is issued offline");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(
        stand.doc_state(&sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    assert_eq!(stand.rows("SEND_NEVER_LEFT_REISSUED").await.len(), 1);
    assert_eq!(stand.node().await.0, "OFFLINE");

    // The link back: delivered, acknowledged; the shift closed online.
    stand.back_online().await;
    stand.accepted("Z_REPORT", "SFN-H3").await;
    let docs = stand.docs().await;
    let states: Vec<&str> = docs.iter().map(|d| d.1.as_str()).collect();
    assert_eq!(
        states.iter().filter(|s| **s == "ABORTED").count(),
        1,
        "{states:?}"
    );
    assert!(
        states.iter().all(|s| *s == "ABORTED" || *s == "ACK"),
        "all delivered and acknowledged: {states:?}"
    );
    let reissued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL' \
         AND offline_fiscal_no IS NOT NULL AND state = 'ACK'",
    )
    .bind(FN)
    .fetch_one(stand.pool())
    .await
    .unwrap();
    assert_eq!(reissued, 1, "the re-issue delivered");
    let (mode, shift_state, _, _) = stand.node().await;
    assert_eq!((mode.as_str(), shift_state.as_str()), ("ONLINE", "CLOSED"));
    stand.scan_clean("settled").await;

    // The other program works; the start blocks.
    let foreign = other_z(3);
    stand.history(FOREIGN_ID, &foreign);
    stand.last_chk_answers_latest();
    stand.start().await;
    assert_eq!(stand.node().await.0, "BLOCKED");

    // Settled: the dry run would adopt, every local condition holds.
    stand.answers(false, true);
    let report = stand.dry_run(true).await;
    assert_eq!(report.verdict, DryRunVerdict::WouldAdopt, "{report:#?}");
    let issued = (docs.len() - 1) as i64;
    ok_with(
        &report,
        "documents",
        &format!("{} here, {issued} issued, none in flight", docs.len()),
    );
    ok_with(&report, "offline backlog (here)", "none");
    ok_with(&report, "manual reconciliation (here)", "none");
    ok_with(&report, "delivery", "none");

    stand.answers(false, true);
    let (adopted, _) = stand.adopted(None).await;
    assert_eq!(adopted.adopted_seed, sha(&foreign));
    assert!(adopted.block_lifted);
    assert_eq!(adopted.history.map(|h| h.issued), Some(issued));
    assert_eq!(stand.node().await.0, "ONLINE");
    assert_eq!(stand.docs().await, docs, "the history here untouched");
    stand.scan_clean("after the re-adoption").await;

    // The next shift chains from the tax service's tip.
    stand.accepted("SHIFT_OPEN", "SFN-N1").await;
    assert_eq!(
        stand.docs().await.last().unwrap().2.as_deref(),
        Some(&sha(&foreign)[..])
    );
    stand.scan_clean("after the shift open").await;
}

/// After a re-adoption the register has no unused offline code (they were dropped): it opens a
/// shift online and sells; a send that never leaves cannot take it offline — refused with the
/// existing "no offline codes" reason (`AUTO_GO_OFFLINE_NOT_ENTERED`, `NO_OFFLINE_CODES`), the
/// register stays ONLINE and sells on — until codes are requested: then the same failure takes
/// it offline and the sale is issued offline.
#[tokio::test]
async fn after_a_readoption_it_sells_online_and_goes_offline_only_once_codes_are_requested() {
    use prro::services::offline_sync::offline_code_replenish::{
        OfflineCodeReplenishService, RequestedBy,
    };
    let (stand, _, _, _) = blocked_with_98_unused_codes().await;
    stand.answers(false, true);
    let (adopted, _) = stand.adopted(None).await;
    assert_eq!(adopted.offline_codes_dropped.map(|d| d.count), Some(98));
    assert_eq!(stand.free_codes().await, 0);

    // Online: a shift opens, a sale is accepted.
    stand.accepted("SHIFT_OPEN", "SFN-N1").await;
    stand.accepted("SELL", "SFN-N2").await;

    // The link cut, no offline code: not taken offline.
    let cut = stand.cut_link().await;
    let sale = stand.request("SELL").await;
    let refused = stand.run_on(&cut, &sale).await;
    assert!(
        matches!(&refused, Err(FiscalError::OfflineRefused { code, .. }) if *code == "DPS_UNREACHABLE"),
        "{refused:?}"
    );
    let not_entered = stand.rows("AUTO_GO_OFFLINE_NOT_ENTERED").await;
    assert_eq!(not_entered.len(), 1, "{not_entered:?}");
    assert_eq!(not_entered[0].2["why"], "NO_OFFLINE_CODES");
    assert_eq!(not_entered[0].2["trigger"], "SEND_NEVER_LEFT");
    assert_eq!(
        stand.doc_state(&sale.request_id).await.as_deref(),
        Some("ABORTED")
    );
    assert_eq!(
        stand.node().await.0,
        "ONLINE",
        "neither stopped nor offline"
    );
    stand.accepted("SELL", "SFN-N3").await;
    stand.scan_clean("refused offline, selling on").await;

    // Codes requested: the same failure now takes the register offline.
    stand.dps.push_ask_codes(Ok(OfflineCodesResponse {
        codes: batch(201, 205),
    }));
    OfflineCodeReplenishService::replenish_signed_by(
        &stand.app,
        stand.dps.as_ref(),
        &signing_ctx(),
        FN,
        TN,
        1,
        5,
        RequestedBy::Operator,
    )
    .await
    .expect("the code request is accepted");
    assert_eq!(stand.free_codes().await, 5);
    let sale = stand.request("SELL").await;
    let outcome = stand
        .run_on(&cut, &sale)
        .await
        .expect("the same request is issued offline");
    assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
    assert_eq!(stand.node().await.0, "OFFLINE");
    assert_eq!(stand.rows("SEND_NEVER_LEFT_REISSUED").await.len(), 1);
    assert_eq!(
        stand.rows("AUTO_GO_OFFLINE_NOT_ENTERED").await.len(),
        1,
        "not refused again"
    );
    stand.scan_clean("offline after the code request").await;
}

// ═══════════════════════════ the words, at their boundaries ═══════════════════════════

/// A re-adoption of a register with no unused offline code drops none (`count` 0) — and the
/// command line says nothing about codes: no NOTE line for 0 codes.
#[tokio::test]
async fn a_readoption_without_unused_codes_prints_no_codes_line() {
    let (stand, _) = blocked_after_another_program(3).await;
    assert_eq!(stand.free_codes().await, 0, "fixture: no unused code");
    stand.answers(false, true);

    let (adopted, outcome) = stand.adopted(None).await;

    assert_eq!(
        adopted.offline_codes_dropped,
        Some(DroppedCodes {
            count: 0,
            first: None,
            last: None,
        })
    );
    let lines = printed(outcome);
    assert!(
        lines.stdout.iter().all(|l| !l.contains("offline codes")),
        "{:#?}",
        lines.stdout
    );
    assert_eq!(
        lines.stdout.len(),
        2,
        "OK and the history NOTE: {:#?}",
        lines.stdout
    );
}

/// A register with no document issued here, the consent given anyway: the dry run's documents
/// line says "none issued" (not "0 issued"), its history line "none".
#[tokio::test]
async fn the_dry_run_of_a_register_without_issued_documents_says_none_issued() {
    let stand = fresh_register().await;
    stand.history(FOREIGN_ID, &other_z(3));
    stand.answers(false, true);

    let report = stand.dry_run(true).await;

    assert_eq!(
        outcome_of(&report, "documents"),
        &CheckOutcome::Ok("0 here, none issued, none in flight".to_string())
    );
    assert_eq!(
        outcome_of(&report, "history (here)"),
        &CheckOutcome::Ok("none — no document was issued here".to_string())
    );
    assert_eq!(report.verdict, DryRunVerdict::WouldAdopt, "{report:#?}");
}

/// A register with history whose latest document on the tax service IS ours: nothing to adopt,
/// so its unused offline codes are kept — the dry run says so, and the run keeps them.
#[tokio::test]
async fn in_step_the_unused_codes_are_kept_and_the_dry_run_says_so() {
    let stand = register_with_history_here().await;
    stand.store_codes(batch(1, 3)).await;
    stand.answers(false, true);

    let report = stand.dry_run(true).await;

    assert_eq!(report.verdict, DryRunVerdict::AlreadyInStep, "{report:#?}");
    assert_eq!(
        outcome_of(&report, "offline codes (here)"),
        &CheckOutcome::Ok("3 unused here, kept — nothing to adopt".to_string())
    );
    stand.answers(false, true);
    assert!(matches!(
        stand.adopt(true, None).await,
        Ok(AdoptRegisterOutcome::AlreadyInStep { .. })
    ));
    assert_eq!(stand.free_codes().await, 3, "kept");
}

/// A register neither ONLINE nor BLOCKED (STOP_MODE, OFFLINE) is refused with the sentence that
/// names its mode — never the sentence of a register BLOCKED for another reason; the dry run's
/// mode line says the same.
#[tokio::test]
async fn a_register_in_another_mode_is_refused_naming_that_mode() {
    for mode in ["STOP_MODE", "OFFLINE"] {
        let (stand, _) = blocked_after_another_program(3).await;
        stand.set_node(&format!("mode = '{mode}'")).await;
        let expected = format!(
            "the register is {mode}, not ONLINE — resolve that first (resolve-operator-pending \
             / reset-stop-mode / recheck-tip / go-online)"
        );

        stand.answers(false, true);
        let report = stand.dry_run(true).await;
        match outcome_of(&report, "mode") {
            CheckOutcome::WouldRefuse(refusal) => {
                assert_eq!(refusal.code(), "ADOPT_NODE_MODE", "{mode}");
                assert_eq!(refusal.message(), expected, "{mode}");
            }
            other => panic!("{mode}: {other:?}"),
        }

        let result = stand.adopt(true, None).await;
        match &result {
            Err(AdminError::AdoptRefused { refusal, .. }) => {
                assert_eq!(refusal.message(), expected, "{mode}")
            }
            other => panic!("{mode}: expected the refusal, got {other:?}"),
        }
        let row = &stand.rows("REGISTER_ADOPT_REFUSED").await[0].2;
        assert_eq!(row["message"], expected.as_str(), "{mode}");
    }
}
