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
    /// The next document of this kind fails once with `-3 ERROR_SAVE` (a server-side
    /// transient: the gateway holds it in SENDING), before anything is recorded.
    hold_next: Mutex<Option<Kind>>,
    /// The kind of the last accepted document, and whether the next `lastChk` after an
    /// accepted END fails once (the END's confirmation does not arrive).
    last_kind: Mutex<Option<Kind>>,
    fail_end_confirmation_once: Mutex<bool>,
}

impl TaxService {
    fn new() -> Self {
        Self {
            offline_session_open: Mutex::new(false),
            received: Mutex::new(Vec::new()),
            last_accepted_id: Mutex::new(None),
            accepted: AtomicUsize::new(0),
            hold_next: Mutex::new(None),
            last_kind: Mutex::new(None),
            fail_end_confirmation_once: Mutex::new(false),
        }
    }
    fn hold_next(&self, kind: Kind) {
        *self.hold_next.lock().unwrap() = Some(kind);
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
        {
            let mut hold = self.hold_next.lock().unwrap();
            if *hold == Some(kind) {
                *hold = None;
                return Err(DpsError::Server {
                    code: -3,
                    message: "ERROR_SAVE".into(),
                });
            }
        }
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
        // Like the real one (the 2026-12-09 rehearsal's rows: `server_fiscal_no` ==
        // `offline_dps_code` for every accepted offline document): an offline document keeps
        // the offline fiscal number it was issued with; an online one gets a fresh number.
        let id = if offline {
            envelope.id_offline.clone()
        } else {
            format!("SFN-{n}")
        };
        *self.last_accepted_id.lock().unwrap() = Some(id.clone());
        *self.last_kind.lock().unwrap() = Some(kind);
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
        {
            let mut fail = self.fail_end_confirmation_once.lock().unwrap();
            if *fail && *self.last_kind.lock().unwrap() == Some(Kind::End) {
                *fail = false;
                return Err(DpsError::Transport("confirmation lost".into()));
            }
        }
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

async fn count_docs(pool: &SqlitePool, doc_type: &str, state: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = ? AND state = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .bind(state)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Two outages in ONE shift: each offline session has its own BEGIN (sent first) and its own
/// END; the second session also closes the shift with an offline Z. Drained: ONLINE, all ACK,
/// the ledger oracle clean, the shift closed.
#[tokio::test]
async fn two_offline_sessions_in_one_shift_each_get_their_own_begin_and_end_and_an_offline_z_closes_it(
) {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    go_offline(&app).await;
    let from = tax.received().len();
    sell_offline(&app, &tax, "offline-2").await;
    let z = fiscalize(&app, &tax, "Z_REPORT", "{}", "offline-z", None)
        .await
        .expect("an offline Z in the second session");
    assert_eq!(
        z.document_state,
        DocState::OfflineLocalAck,
        "offline Z issued"
    );
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    let all = sessions(app.db()).await;
    assert_eq!(all.len(), 2, "two offline sessions: {all:?}");
    let docs = session_docs(app.db(), &all[1].0).await;
    assert_eq!(
        docs.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["OFFLINE_SESSION_BEGIN", "SELL", "Z_REPORT"],
        "the second session has its own BEGIN below its documents: {docs:?}"
    );
    assert_begin_first_on_the_wire(&tax, &docs, from);
    assert_eq!(
        count_docs(app.db(), "OFFLINE_SESSION_BEGIN", "ACK").await,
        2
    );
    assert_eq!(count_docs(app.db(), "OFFLINE_SESSION_END", "ACK").await, 2);
    let shift_state: String = sqlx::query_scalar(
        "SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(shift_state, "CLOSED", "the offline Z closed the shift");

    // Each session's END carries the deterministic per-session identity (the idempotency anchor
    // of a re-drive): request_id = sha256("b10-end-<fn>-<session hex>")[..16], inbox key the same
    // string — distinct per session.
    let mut end_ids = Vec::new();
    for (session, _) in &all {
        let hex: String = session.iter().map(|b| format!("{b:02x}")).collect();
        let key = format!("b10-end-{FN}-{hex}");
        let rid: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        let (doc_state, inbox_key): (String, String) = sqlx::query_as(
            "SELECT d.state, i.idempotency_key FROM fiscal_documents d \
             JOIN ingress_inbox i ON i.request_id = d.request_id \
             WHERE d.request_id = ? AND d.doc_type = 'OFFLINE_SESSION_END'",
        )
        .bind(&rid[..16])
        .fetch_one(app.db())
        .await
        .unwrap_or_else(|e| panic!("the END of session {hex} under its per-session id: {e}"));
        assert_eq!(
            (doc_state.as_str(), inbox_key.as_str()),
            ("ACK", key.as_str())
        );
        end_ids.push(rid[..16].to_vec());
    }
    assert_ne!(
        end_ids[0], end_ids[1],
        "distinct END identities per session"
    );
}

/// The BEGIN of the active session, minted by a binary from before per-session ids under the
/// former per-register id `b10-begin-<fn>` (an upgrade while offline). The session's next sale
/// must recognise it — no second BEGIN in the session — and the NEXT session (same shift) must
/// not take it for its own.
#[tokio::test]
async fn a_begin_under_the_former_per_register_id_counts_for_its_own_session_only() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;

    // What the previous binary wrote: the BEGIN's document and inbox row under the old id.
    let legacy_key = format!("b10-begin-{FN}");
    let legacy_rid: [u8; 32] = Sha256::digest(legacy_key.as_bytes()).into();
    let mut tx = app.db().begin().await.unwrap();
    let begin_rid: Vec<u8> = sqlx::query_scalar(
        "SELECT request_id FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE fiscal_documents SET request_id = ? WHERE request_id = ?")
        .bind(&legacy_rid[..16])
        .bind(&begin_rid)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE ingress_inbox SET request_id = ?, idempotency_key = ? WHERE request_id = ?",
    )
    .bind(&legacy_rid[..16])
    .bind(&legacy_key)
    .bind(&begin_rid)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    sell_offline(&app, &tax, "offline-2").await;
    let all = sessions(app.db()).await;
    let docs = session_docs(app.db(), &all[0].0).await;
    assert_eq!(
        docs.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["OFFLINE_SESSION_BEGIN", "SELL", "SELL"],
        "one BEGIN in the session: {docs:?}"
    );
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;

    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-3").await;
    let all = sessions(app.db()).await;
    let docs = session_docs(app.db(), &all[1].0).await;
    assert_eq!(
        docs.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["OFFLINE_SESSION_BEGIN", "SELL"],
        "the next session has its own BEGIN: {docs:?}"
    );
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;
}

/// A client retrying a request whose offline receipt was issued (OFFLINE_LOCAL_ACK) gets the
/// same completed answer while the document is in the drain — here held in SENDING after a
/// restart moved its inbox row to DONE.
#[tokio::test]
async fn a_replay_of_an_issued_offline_sale_during_the_drain_answers_completed() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    let reaped = restart(&app, &tax).await;
    assert_eq!(reaped.accepted_converged_done, 2, "fixture: {reaped:?}");

    return_online_probe::run_tick_for_fn(app.db(), &tax, FN, &fn_sign())
        .await
        .expect("probe tick");
    tax.hold_next(Kind::Other);
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let ran = app
        .drain_offline_backlog_with(
            FN,
            &RuntimeView {
                dps: &tax,
                signing_ctx: &ctx,
                fn_sign: &fn_sign,
            },
        )
        .await;
    assert!(ran.is_ok(), "drain tick: {ran:?}");
    let (sale_state, inbox_status): (String, String) = sqlx::query_as(
        "SELECT d.state, i.status FROM fiscal_documents d \
         JOIN ingress_inbox i ON i.request_id = d.request_id \
         WHERE i.idempotency_key = 'offline-1'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(
        (sale_state.as_str(), inbox_status.as_str()),
        ("SENDING", "DONE"),
        "fixture: the sale is mid-drain, its row reaped to DONE"
    );

    let entry = NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SELL".into(),
        idempotency_key: "offline-1".into(),
        payload_json: SELL_PAYLOAD.into(),
        payload_sha256_canonical: Sha256::digest(SELL_PAYLOAD.as_bytes()).into(),
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some(chrono::Utc::now().to_rfc3339()),
        total_sum_kop: Some(TOTAL_KOP),
    };
    let row = match inbox::insert(app.db(), &entry).await.unwrap() {
        InboxInsertOutcome::Replay(row) => row,
        other => panic!("expected a replay, got {other:?}"),
    };
    let answer = prro::runtime::ingress::replay::resolve_replay(&row, app.db())
        .await
        .unwrap();
    let (number, business_ts) = offline_identity(&app, "offline-1").await;
    match answer {
        prro::runtime::ingress::replay::ReplayResolution::Completed(r) => {
            assert!(r.ok);
            assert_eq!(r.document_state, "OFFLINE_LOCAL_ACK");
            // bd PRRO_GATE-bum: its offline fiscal number and business time.
            assert_eq!(r.fiscal_id.as_deref(), Some(number.as_str()));
            assert_eq!(r.fiscal_ts.as_deref(), Some(business_ts.as_str()));
            assert!(r.issued_offline);
            assert_eq!(r.sale_total_kopecks, TOTAL_KOP as u64);
        }
        other => panic!("a replay mid-drain must answer completed: {other:?}"),
    }
}

/// KNOWN GAP, pinned as it behaves today (2026-12-09 follow-up; not fixed — the fix is not
/// local to the drain's empty-backlog branch). The END is sent (SENT = issued at the tax
/// service, which closes its offline session there) but its confirmation does not arrive, so
/// the tick is partial. The next tick finds no content backlog and its crash-recovery branch
/// (`is_session_drain_completable` counts only the session's OFFLINE documents; the END is an
/// online issuance) closes the session and returns the node ONLINE with the END still SENT.
/// The online-convergence tick then confirms the END to ACK. Making the session "not
/// completable while its END is not ACK" in that branch alone would leave the node GOING_ONLINE
/// forever: nothing there confirms a SENT END, and online convergence runs only for an ONLINE
/// register.
#[tokio::test]
async fn a_lost_end_confirmation_closes_the_session_at_send_and_online_convergence_confirms_the_end(
) {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    return_online_probe::run_tick_for_fn(app.db(), &tax, FN, &fn_sign())
        .await
        .expect("probe tick");
    *tax.fail_end_confirmation_once.lock().unwrap() = true;
    let ctx = signing_ctx();
    let fn_sign = fn_sign();
    let view = RuntimeView {
        dps: &tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    let state = |label: &'static str| {
        let pool = app.db().clone();
        async move {
            let end: String = sqlx::query_scalar(
                "SELECT state FROM fiscal_documents \
                 WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END'",
            )
            .bind(FN)
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|e| panic!("{label}: one END: {e}"));
            let session = sessions(&pool).await[0].1.clone();
            (end, session, node_mode(&pool).await)
        }
    };

    app.drain_offline_backlog_with(FN, &view)
        .await
        .expect("tick 1");
    assert_eq!(
        state("tick 1").await,
        ("SENT".into(), "DRAINING".into(), "GOING_ONLINE".into()),
        "tick 1: END sent, its confirmation lost, the tick partial"
    );
    app.drain_offline_backlog_with(FN, &view)
        .await
        .expect("tick 2");
    assert_eq!(
        state("tick 2").await,
        ("SENT".into(), "CLOSED".into(), "ONLINE".into()),
        "tick 2 (the gap): the empty-backlog branch closes the session before the END's ACK"
    );
    app.converge_online_for_fn(FN, &view)
        .await
        .expect("online convergence tick");
    assert_eq!(
        state("convergence").await.0,
        "ACK",
        "online convergence confirms the END"
    );
    prro::db::invariant_scan::assert_clean(app.db()).await;
}

// ─── The replay matrix around the drain: the cells next to the new one ───

/// The same request again (same idempotency key and payload), resolved as the ingress does.
async fn replay_of(
    app: &App,
    op: &str,
    payload: &str,
    idem: &str,
    total: Option<i64>,
) -> prro::runtime::ingress::replay::ReplayResolution {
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
        InboxInsertOutcome::Replay(row) => row,
        other => panic!("expected a replay, got {other:?}"),
    };
    prro::runtime::ingress::replay::resolve_replay(&row, app.db())
        .await
        .unwrap()
}

/// Puts the document of `idem` into `state` (the replay resolver only reads the ledger), with an
/// optional tax-service id and KVT1 stamp.
async fn set_doc(app: &App, idem: &str, state: &str, sfn: Option<&str>, kvt1_at: Option<&str>) {
    sqlx::query(
        "UPDATE fiscal_documents SET state = ?, \
           server_fiscal_no = COALESCE(?, server_fiscal_no), \
           first_kvt1_at = COALESCE(?, first_kvt1_at) \
         WHERE request_id = (SELECT request_id FROM ingress_inbox WHERE idempotency_key = ?)",
    )
    .bind(state)
    .bind(sfn)
    .bind(kvt1_at)
    .bind(idem)
    .execute(app.db())
    .await
    .unwrap();
}

/// The offline fiscal number (`offline_dps_code`) and business time of the document of `idem`,
/// the time as an answer shows it: `YYYY-MM-DD HH:MM:SS`, UTC (stored RFC 3339).
async fn offline_identity(app: &App, idem: &str) -> (String, String) {
    let (number, business_ts): (String, String) = sqlx::query_as(
        "SELECT d.offline_dps_code, d.business_ts FROM fiscal_documents d \
         JOIN ingress_inbox i ON i.request_id = d.request_id WHERE i.idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(app.db())
    .await
    .unwrap();
    let answered = chrono::DateTime::parse_from_rfc3339(&business_ts)
        .expect("business_ts is RFC 3339")
        .with_timezone(&chrono::Utc)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    (number, answered)
}

async fn inbox_status(app: &App, idem: &str) -> String {
    sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE idempotency_key = ?")
        .bind(idem)
        .fetch_one(app.db())
        .await
        .unwrap()
}

fn sell_replay_of(
    app: &App,
) -> impl std::future::Future<Output = prro::runtime::ingress::replay::ReplayResolution> + '_ {
    replay_of(app, "SELL", SELL_PAYLOAD, "offline-1", Some(TOTAL_KOP))
}

/// An offline sale whose inbox row a restart's reaper sweep moved to DONE.
async fn offline_sale_reaped_to_done(app: &App, tax: &TaxService) {
    go_offline(app).await;
    sell_offline(app, tax, "offline-1").await;
    restart(app, tax).await;
    assert_eq!(inbox_status(app, "offline-1").await, "DONE", "fixture");
}

/// Cell: inbox PROCESSING + offline document SENDING → the first answer again (the customer holds
/// the receipt), no longer IN_PROGRESS. Nothing closes the request at `OFFLINE_LOCAL_ACK`: its row
/// stays PROCESSING until the document's ACK or the reaper (a start, fifteen minutes), so a drain
/// soon after the sale meets it. The name is the old answer's: the inventory counts tests by name.
#[tokio::test]
async fn replay_cell_processing_row_with_an_offline_document_sending_stays_in_progress() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    assert_eq!(
        inbox_status(&app, "offline-1").await,
        "PROCESSING",
        "fixture"
    );
    set_doc(&app, "offline-1", "SENDING", None, None).await;
    let (number, business_ts) = offline_identity(&app, "offline-1").await;
    match sell_replay_of(&app).await {
        prro::runtime::ingress::replay::ReplayResolution::Completed(r) => {
            assert_eq!(r.document_state, "OFFLINE_LOCAL_ACK");
            assert_eq!(r.fiscal_id.as_deref(), Some(number.as_str()));
            assert_eq!(r.fiscal_ts.as_deref(), Some(business_ts.as_str()));
            assert!(r.issued_offline);
        }
        other => panic!("PROCESSING + offline SENDING must answer as issued: {other:?}"),
    }
}

/// Cell: inbox DONE + offline document ACK → the normal ACK answer, WITH the tax service's id —
/// which, for a document issued offline, is the offline fiscal number it was issued with (the
/// tax service keeps it), answered with the receipt's business time, as at `OFFLINE_LOCAL_ACK`
/// (bd PRRO_GATE-bum).
#[tokio::test]
async fn replay_cell_done_row_with_an_offline_document_ack_answers_ack_with_the_tax_service_id() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    // The business time and the tax service's confirmation time are both answered to the
    // second (`YYYY-MM-DD HH:MM:SS`): a second apart, so the answer shows which of them it is.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    link_returns_and_drain(&app, &tax).await;
    let (sfn, kvt1_at): (String, String) = sqlx::query_as(
        "SELECT d.server_fiscal_no, d.first_kvt1_at FROM fiscal_documents d \
         JOIN ingress_inbox i ON i.request_id = d.request_id \
         WHERE i.idempotency_key = 'offline-1' AND d.state = 'ACK'",
    )
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(inbox_status(&app, "offline-1").await, "DONE", "fixture");
    let (number, business_ts) = offline_identity(&app, "offline-1").await;
    assert_eq!(
        sfn, number,
        "fixture: the tax service kept the offline number"
    );
    match sell_replay_of(&app).await {
        prro::runtime::ingress::replay::ReplayResolution::Completed(r) => {
            assert_eq!(r.document_state, "ACK");
            assert_eq!(r.fiscal_id.as_deref(), Some(sfn.as_str()));
            assert_eq!(r.fiscal_ts.as_deref(), Some(business_ts.as_str()));
            assert_ne!(r.fiscal_ts.as_deref(), Some(kvt1_at.as_str()));
            assert!(r.issued_offline);
        }
        other => panic!("DONE + ACK must answer the ACK: {other:?}"),
    }
}

/// Cell: inbox DONE + ONLINE document (no offline number) SENDING → still INBOX_LEDGER_DRIFT.
#[tokio::test]
async fn replay_cell_done_row_with_an_online_document_sending_stays_ledger_drift() {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "offline-1").await, DocState::Ack);
    assert_eq!(inbox_status(&app, "offline-1").await, "DONE", "fixture");
    set_doc(&app, "offline-1", "SENDING", None, None).await;
    match sell_replay_of(&app).await {
        prro::runtime::ingress::replay::ReplayResolution::Failed(e) => {
            assert_eq!(e.error_code, "INBOX_LEDGER_DRIFT");
        }
        other => panic!("DONE + online SENDING must stay drift: {other:?}"),
    }
}

/// Cell: inbox DONE + offline document in manual reconciliation nobody ruled on → the first answer
/// again (the receipt was issued and printed; its delivery waits for a person), no longer
/// INBOX_LEDGER_DRIFT. The name is the old answer's: the inventory counts tests by name.
#[tokio::test]
async fn replay_cell_done_row_with_an_offline_document_in_manual_reconciliation_stays_ledger_drift()
{
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    offline_sale_reaped_to_done(&app, &tax).await;
    set_doc(
        &app,
        "offline-1",
        "REQUIRES_MANUAL_RECONCILIATION",
        None,
        None,
    )
    .await;
    let (number, business_ts) = offline_identity(&app, "offline-1").await;
    match sell_replay_of(&app).await {
        prro::runtime::ingress::replay::ReplayResolution::Completed(r) => {
            assert_eq!(r.document_state, "OFFLINE_LOCAL_ACK");
            assert_eq!(r.fiscal_id.as_deref(), Some(number.as_str()));
            assert_eq!(r.fiscal_ts.as_deref(), Some(business_ts.as_str()));
            assert!(r.issued_offline);
        }
        other => panic!("DONE + undecided offline RMR must answer as issued: {other:?}"),
    }
}

/// Cell: inbox DONE + offline document at KVT1 (the tax service's id and the KVT1 time already
/// stamped) → the OFFLINE_LOCAL_ACK completion exactly: not that id, not that time — the
/// receipt's offline fiscal number and business time (bd PRRO_GATE-bum).
#[tokio::test]
async fn replay_cell_done_row_with_an_offline_document_at_kvt1_answers_offline_local_ack_without_id_or_time(
) {
    let (_dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    offline_sale_reaped_to_done(&app, &tax).await;
    set_doc(
        &app,
        "offline-1",
        "KVT1",
        Some("SFN-K"),
        Some("2026-12-09T12:00:00Z"),
    )
    .await;
    let (number, business_ts) = offline_identity(&app, "offline-1").await;
    match sell_replay_of(&app).await {
        prro::runtime::ingress::replay::ReplayResolution::Completed(r) => {
            assert_eq!(r.document_state, "OFFLINE_LOCAL_ACK");
            assert_eq!(r.fiscal_id.as_deref(), Some(number.as_str()));
            assert_eq!(r.fiscal_ts.as_deref(), Some(business_ts.as_str()));
            assert!(r.issued_offline);
        }
        other => panic!("DONE + offline KVT1 must answer completed: {other:?}"),
    }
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

// ─── Self-update (review S3): an urgent update while offline ───

/// An URGENT update goes in while the register is offline with an open offline session and an
/// undrained backlog — a fix for a stuck drain must be able to go in; for the register the
/// install is the ordinary graceful stop and start. After it the session goes on, a further
/// offline sale chains on the last one in the same session, and the drain completes when the
/// link returns. (The "new" program is this build's own gateway; its pre-flight is real.)
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_urgent_update_while_offline_leaves_the_session_and_its_backlog_whole() {
    use prro::update::apply::{self, InstallOptions, InstallOutcome, Layout, Staged, StartAction};
    use prro::update::manifest::{sha256_file, Release, Urgency};

    let (dir, app) = boot_app().await;
    seed_online_register(app.db()).await;
    let tax = TaxService::new();
    assert_eq!(sell(&app, &tax, "online-1").await, DocState::Ack);
    go_offline(&app).await;
    sell_offline(&app, &tax, "offline-1").await;
    sell_offline(&app, &tax, "offline-2").await;
    assert_eq!(sessions(app.db()).await.len(), 1);

    // The service stops (its graceful stop): the app goes.
    let cfg = app.config().clone();
    app.db().close().await;
    app.db_secure().close().await;
    drop(app);
    let db = cfg.database.db_path.display().to_string();
    let config = dir.path().join("prro.toml");
    std::fs::write(
        &config,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ),
    )
    .unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("prro");
    std::fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let layout = Layout::for_program(&cfg, exe.clone());
    std::fs::create_dir_all(&layout.staging_dir).unwrap();
    let package = layout.staging_dir.join("prro-new.pkg");
    std::fs::copy(env!("CARGO_BIN_EXE_prro"), &package).unwrap();
    let staged = Staged {
        release: Release {
            version: prro::update::RUNNING_VERSION.parse().unwrap(),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            package_size: std::fs::metadata(&package).unwrap().len(),
            package_sha256: sha256_file(&package).unwrap(),
            min_from_version: None,
            issued_at: "2026-12-12T00:00:00Z".into(),
            notes: String::new(),
            target: prro::update::BUILD_TARGET.into(),
        },
        package,
        second_signature: prro::update::second_signature::SecondSignature::Enough {
            keys: 2,
            needed: 2,
        },
    };
    let outcome = apply::install(
        &layout,
        &staged,
        &InstallOptions {
            config_path: config,
            preflight_timeout: std::time::Duration::from_secs(120),
            from_version: "0.0.1".parse().unwrap(),
            interrupt_after: None,
        },
    )
    .await;
    assert_eq!(
        outcome,
        InstallOutcome::Swapped,
        "urgent: installable while offline"
    );

    // The new program's start: under the process lock, confirmed before it serves, then the
    // supervisor's boot work.
    let lock = prro::runtime::singleton::acquire(&cfg.database.db_path).unwrap();
    assert_eq!(
        apply::on_start(&layout, &lock).await,
        Ok(StartAction::ConfirmAfterBoot)
    );
    let app = App::boot_locked(cfg.clone(), lock).await.unwrap();
    assert_eq!(apply::confirm(&layout, app.db()).await, Ok(true));
    restart(&app, &tax).await;

    // The session goes on: a further offline sale chains on the last one, same session.
    sell_offline(&app, &tax, "offline-3").await;
    type Link = (i64, Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);
    let chain: Vec<Link> = sqlx::query_as(
        "SELECT lnd, unsigned_xml_sha256, previous_hash, offline_session_id \
         FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(app.db())
    .await
    .unwrap();
    let n = chain.len();
    assert_eq!(
        chain[n - 1].2,
        chain[n - 2].1,
        "chained on the sale before the update"
    );
    assert!(chain[n - 1].3.is_some());
    assert_eq!(chain[n - 1].3, chain[n - 2].3, "the same offline session");
    assert_eq!(sessions(app.db()).await.len(), 1);

    // The link returns: the whole backlog — before and after the update — drains clean.
    link_returns_and_drain(&app, &tax).await;
    assert_drained_clean(&app, &tax).await;
}
