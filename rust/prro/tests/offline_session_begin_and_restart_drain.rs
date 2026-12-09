//! Two defects of the 2026-12-09 rehearsal on the tax service's demo server.
//!
//! 1. A register's SECOND offline session got no "start of offline session" document (BEGIN,
//!    `<C T="109">`): the BEGIN's identity was one per register forever, so the existence probe
//!    found the first session's BEGIN (ACK) and minted none. The session's offline sales went to
//!    the tax service without a BEGIN → `-5 "offline id in online mode"` → the drain escalated to
//!    manual reconciliation (node `STOP_MODE`).
//! 2. A restart while offline: the boot inbox-reaper sweep moved the inbox rows of the offline
//!    documents (`OFFLINE_LOCAL_ACK`) to `DONE`; the drain's finalize then found no `PROCESSING`
//!    row (`stage 5 mark_done returned 0 … inbox row missing`) and every drain tick failed.
//!
//! The tax service is a stub that behaves like the real one where it matters here: it opens an
//! offline session on a BEGIN, closes it on an END (`<C T="110">`), and REJECTS an offline
//! document (non-empty `id_offline`) while no offline session is open with `-5 "offline id in
//! online mode"`. Nothing here contacts the real tax service.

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
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::types::DbShiftId;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::{inbox_reaper, ReconciliationRuntime, RuntimeView};
use prro::services::write_path::inline;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::App;
use prro_crypto::cms::signed_data::extract_econtent;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000001";
const TN: &str = "12345678";
const CASHIER: &str = "test-cashier";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;

// ─── A real ATTACHED CMS around the signed content (no key: the signature value is stubbed) ───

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

/// A signer whose output is an attached CMS, so the stub tax service can read what it is sent
/// (`<C T="109">` = BEGIN, `<C T="110">` = END).
struct AttachedCmsCrypto;

#[async_trait]
impl CryptoProvider for AttachedCmsCrypto {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let signer = StubRawSigner;
        let cms = CmsSigner {
            cert_der: TEST_CERT_DER,
            signer: &signer,
            profile: CmsProfile::Dstu4145WithGost34311Pb,
        }
        .sign_with(
            request.canonical_xml,
            CmsBuildOptions {
                attached: true,
                signing_time: Some(std::time::SystemTime::now()),
            },
        )
        .expect("attached CMS over the committed test cert")
        .cms_der;
        Ok(SignedCmsBytes(cms))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Begin,
    End,
    Other,
}

/// One `send_chk` the tax service received.
#[derive(Debug, Clone)]
struct Received {
    local_number: i32,
    kind: Kind,
    offline: bool,
    /// `None` = accepted; `Some(code)` = rejected with that code.
    rejected: Option<i32>,
}

/// Remembers, like the real tax service, whether the register has an offline session open
/// (opened by a BEGIN, closed by an END) and rejects an offline document sent outside one.
struct TaxService {
    offline_session_open: Mutex<bool>,
    received: Mutex<Vec<Received>>,
    last_accepted_id: Mutex<Option<String>>,
    accepted: AtomicUsize,
}

impl TaxService {
    fn new() -> Self {
        Self {
            offline_session_open: Mutex::new(false),
            received: Mutex::new(Vec::new()),
            last_accepted_id: Mutex::new(None),
            accepted: AtomicUsize::new(0),
        }
    }
    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
    fn rejections(&self) -> Vec<Received> {
        self.received()
            .into_iter()
            .filter(|r| r.rejected.is_some())
            .collect()
    }
}

fn kind_of(envelope: &CheckEnvelope) -> Kind {
    let content = extract_econtent(&envelope.check_sign).unwrap_or_default();
    let xml = String::from_utf8_lossy(&content);
    if xml.contains(r#"<C T="109">"#) || xml.contains("<C T='109'>") {
        Kind::Begin
    } else if xml.contains(r#"<C T="110">"#) || xml.contains("<C T='110'>") {
        Kind::End
    } else {
        Kind::Other
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let kind = kind_of(&envelope);
        let offline = !envelope.id_offline.is_empty();
        let rejected = {
            let mut open = self.offline_session_open.lock().unwrap();
            match kind {
                Kind::Begin => {
                    *open = true;
                    None
                }
                Kind::End => {
                    *open = false;
                    None
                }
                Kind::Other if offline && !*open => Some(-5),
                Kind::Other => None,
            }
        };
        self.received.lock().unwrap().push(Received {
            local_number: envelope.local_number,
            kind,
            offline,
            rejected,
        });
        if let Some(code) = rejected {
            return Err(DpsError::Server {
                code,
                message: "offline id in online mode".into(),
            });
        }
        let n = self.accepted.fetch_add(1, Ordering::SeqCst);
        let id = format!("SFN-{n}");
        *self.last_accepted_id.lock().unwrap() = Some(id.clone());
        Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![],
        })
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
        match self.last_accepted_id.lock().unwrap().clone() {
            Some(id) => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: vec![0xDE; 64],
            }),
            None => Err(DpsError::Transport("nothing accepted yet".into())),
        }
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
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("codes are seeded here, not requested")
    }
}

// ─── The register ───

async fn boot_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("begin.db")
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

/// A register trading online (config, an open shift, `node_state` ONLINE) with 20 offline codes.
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
    let codes: Vec<String> = (0..20).map(|i| format!("code-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed offline codes");
}

/// One operation through the real write path against `tax`.
async fn fiscalize(
    app: &App,
    tax: &TaxService,
    op: &str,
    payload: &str,
    idem: &str,
    total: Option<i64>,
) -> Result<FiscalOutcome, FiscalError> {
    let entry = NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some(chrono::Utc::now().to_rfc3339()),
        total_sum_kop: total,
    };
    let row = match inbox::insert(app.db(), &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh inbox row, got {other:?}"),
    };
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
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

async fn sell(app: &App, tax: &TaxService, idem: &str) -> DocState {
    fiscalize(app, tax, "SELL", SELL_PAYLOAD, idem, Some(TOTAL_KOP))
        .await
        .unwrap_or_else(|e| panic!("sale {idem} must complete: {e:?}"))
        .document_state
}

async fn sell_offline(app: &App, tax: &TaxService, idem: &str) {
    let before = tax.received().len();
    assert_eq!(
        sell(app, tax, idem).await,
        DocState::OfflineLocalAck,
        "offline sale {idem} → OFFLINE_LOCAL_ACK"
    );
    assert_eq!(
        tax.received().len(),
        before,
        "an offline sale sends nothing"
    );
}

/// Z (online) closes the shift, SHIFT_OPEN (online) opens the next one — a later shift.
async fn next_shift_online(app: &App, tax: &TaxService, n: u32) {
    let z = fiscalize(app, tax, "Z_REPORT", "{}", &format!("z-{n}"), None)
        .await
        .expect("online Z");
    assert_eq!(z.document_state, DocState::Ack, "Z {n} → ACK");
    let open = fiscalize(
        app,
        tax,
        "SHIFT_OPEN",
        SHIFT_OPEN_PAYLOAD,
        &format!("open-{n}"),
        None,
    )
    .await
    .expect("online SHIFT_OPEN");
    assert_eq!(open.document_state, DocState::Ack, "SHIFT_OPEN {n} → ACK");
}

async fn go_offline(app: &App) {
    prro::admin::go_offline(app.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// The supervisor's start: boot reconciliation, then the boot inbox-reaper sweep
/// (`runtime/supervisor.rs`, before the listeners bind). Returns the sweep's summary.
async fn restart(app: &App, tax: &TaxService) -> inbox_reaper::ReaperSummary {
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    }))
    .await
    .expect("boot reconciliation");
    inbox_reaper::sweep(app.db(), None)
        .await
        .expect("boot inbox-reaper sweep")
}

/// The link is back: the return-online probe (→ `GOING_ONLINE`), then the supervisor's drain
/// ticks until the register is `ONLINE` (at most 3). Every tick must succeed.
async fn link_returns_and_drain(app: &App, tax: &TaxService) {
    return_online_probe::run_tick_for_fn(app.db(), tax, FN, &fn_sign())
        .await
        .expect("probe tick");
    assert_eq!(
        node_mode(app.db()).await,
        "GOING_ONLINE",
        "probe → GOING_ONLINE"
    );
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    for tick in 0..3 {
        let ran = app.drain_offline_backlog_scheduled(FN, &view).await;
        assert!(ran.is_ok(), "drain tick {tick} must succeed: {ran:?}");
        if node_mode(app.db()).await == "ONLINE" {
            return;
        }
    }
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn not_ack(pool: &SqlitePool) -> Vec<(i64, String, String)> {
    sqlx::query_as(
        "SELECT lnd, doc_type, state FROM fiscal_documents \
         WHERE fiscal_number = ? AND state <> 'ACK' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `(session id, state)` of every offline session, oldest first.
async fn sessions(pool: &SqlitePool) -> Vec<(Vec<u8>, String)> {
    sqlx::query_as(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `(lnd, doc_type)` of the offline documents of `session`, by lnd.
async fn session_docs(pool: &SqlitePool, session: &[u8]) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT lnd, doc_type FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_session_id = ? ORDER BY lnd",
    )
    .bind(FN)
    .bind(session)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The register drained cleanly: `ONLINE`, nothing rejected, every document `ACK`, every
/// session `CLOSED`, every inbox row `DONE`, and the ledger oracle clean.
async fn assert_drained_clean(app: &App, tax: &TaxService) {
    assert!(
        tax.rejections().is_empty(),
        "the tax service rejected: {:?}",
        tax.rejections()
    );
    assert_eq!(node_mode(app.db()).await, "ONLINE");
    assert!(
        not_ack(app.db()).await.is_empty(),
        "every document ACK: {:?}",
        not_ack(app.db()).await
    );
    for (_, state) in sessions(app.db()).await {
        assert_eq!(state, "CLOSED", "every offline session closed");
    }
    let not_done: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? AND status <> 'DONE'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(not_done, 0, "every inbox row DONE");
    prro::db::invariant_scan::assert_clean(app.db()).await;
}

/// The offline session `session` opened with its OWN BEGIN: the BEGIN is the session's
/// lowest-lnd document, and the tax service received it first of the session's documents.
fn assert_begin_first_on_the_wire(tax: &TaxService, docs: &[(i64, String)], from: usize) {
    let begin_lnd = docs[0].0;
    let wire: Vec<Received> = tax.received()[from..]
        .iter()
        .filter(|r| r.offline)
        .cloned()
        .collect();
    assert!(!wire.is_empty(), "the session's documents were sent");
    assert_eq!(
        wire[0].kind,
        Kind::Begin,
        "the BEGIN is sent first: {wire:?}"
    );
    assert_eq!(i64::from(wire[0].local_number), begin_lnd);
}

// ─── Defect 1 ───

/// The rehearsal's register 4001601370: an offline session, drained; the next day (a later
/// shift) a second offline session. Its sales must be bracketed by the second session's OWN
/// BEGIN, which the drain sends first; the tax service then accepts the whole session.
#[tokio::test]
async fn a_second_offline_session_in_a_later_shift_gets_its_own_begin_sent_first() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "online-1").await, DocState::Ack);

    // Session 1.
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    // A later shift; session 2.
    next_shift_online(&app, &tax, 1).await;
    go_offline(&app).await;
    let from = tax.received().len();
    sell_offline(&app, &tax, "offline-2").await;
    sell_offline(&app, &tax, "offline-3").await;
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    let all = sessions(app.db()).await;
    assert_eq!(all.len(), 2, "two offline sessions: {all:?}");
    let docs = session_docs(app.db(), &all[1].0).await;
    assert_eq!(
        docs.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["OFFLINE_SESSION_BEGIN", "SELL", "SELL"],
        "the second session has its own BEGIN below its sales: {docs:?}"
    );
    assert_begin_first_on_the_wire(&tax, &docs, from);
    let begins: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(begins, 2, "one BEGIN per session");
    let ends: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END' AND state = 'ACK'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(ends, 2, "one END per session, both accepted");
}

/// A second offline session in the SAME shift. The partial unique index
/// `ux_fd_active_offline_boundary` (migration 031: one active BEGIN per `(fn, shift)`) does
/// not allow a second BEGIN in one shift, so the session cannot be opened at the tax service:
/// the offline sale is refused (retryable) and NO receipt is issued — never a receipt that the
/// tax service will reject at the drain (the rehearsal's `-5` → manual reconciliation).
#[tokio::test]
async fn a_second_offline_session_in_the_same_shift_refuses_offline_sales_instead_of_issuing_them_without_a_begin(
) {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    go_offline(&app).await;
    let refused = fiscalize(
        &app,
        &tax,
        "SELL",
        SELL_PAYLOAD,
        "offline-2",
        Some(TOTAL_KOP),
    )
    .await;
    let err = refused.expect_err("no offline receipt without the session's BEGIN");
    assert!(
        format!("{err:?}").contains("OFFLINE_SESSION_BEGIN_PENDING"),
        "refused as BEGIN-pending (retryable): {err:?}"
    );
    let issued_offline_sells: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL' \
           AND state = 'OFFLINE_LOCAL_ACK'",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(
        issued_offline_sells, 0,
        "no receipt issued in the second session"
    );
}

// ─── Defect 2 ───

/// The rehearsal's register 4001602958: offline sales, then a restart while offline (boot
/// reconciliation + the boot inbox-reaper sweep, which converges the offline documents' inbox
/// rows to DONE); the link returns — the drain must complete and the register come back ONLINE.
#[tokio::test]
async fn a_restart_while_offline_does_not_break_the_later_drain() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "online-1").await, DocState::Ack);
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    sell_offline(&app, &tax, "offline-2").await;

    let reaped = restart(&app, &tax).await;
    assert_eq!(
        reaped.accepted_converged_done, 3,
        "fixture: the boot sweep converged the BEGIN's and both sales' rows to DONE: {reaped:?}"
    );

    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;
}

/// The finalize tolerates only a row ALREADY `DONE`; a row in any other status (here
/// `REJECTED`) is still the loud `stage 5 mark_done returned 0 … inbox row missing` breach.
#[tokio::test]
async fn an_offline_document_whose_inbox_row_is_not_processing_or_done_still_fails_the_drain_loudly(
) {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    sqlx::query(
        "UPDATE ingress_inbox SET status = 'REJECTED' \
         WHERE fiscal_number = ? AND idempotency_key = 'offline-1'",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();

    return_online_probe::run_tick_for_fn(app.db(), &tax, FN, &fn_sign())
        .await
        .expect("probe tick");
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let ran = app
        .drain_offline_backlog_scheduled(
            FN,
            &RuntimeView {
                dps: &tax,
                signing_ctx: &ctx,
                fn_sign: &fn_sign,
            },
        )
        .await;
    let err = ran.expect_err("the drain must fail on the sale's inbox row");
    assert!(
        format!("{err:?}").contains("mark_done returned 0"),
        "the loud finalize breach: {err:?}"
    );
    assert_ne!(node_mode(app.db()).await, "ONLINE");
}

// ─── Both ───

/// A second offline session (a later shift), a restart while it is offline, then the drain:
/// ONLINE, every document ACK, the ledger oracle clean.
#[tokio::test]
async fn a_second_offline_session_with_a_restart_while_offline_drains_clean() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "online-1").await, DocState::Ack);
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    next_shift_online(&app, &tax, 1).await;
    go_offline(&app).await;
    let from = tax.received().len();
    sell_offline(&app, &tax, "offline-2").await;
    sell_offline(&app, &tax, "offline-3").await;
    let reaped = restart(&app, &tax).await;
    assert_eq!(
        reaped.accepted_converged_done, 3,
        "fixture: the boot sweep converged the second session's rows: {reaped:?}"
    );
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    let all = sessions(app.db()).await;
    assert_eq!(all.len(), 2, "two offline sessions: {all:?}");
    let docs = session_docs(app.db(), &all[1].0).await;
    assert_eq!(docs[0].1, "OFFLINE_SESSION_BEGIN", "own BEGIN: {docs:?}");
    assert_begin_first_on_the_wire(&tax, &docs, from);
}
