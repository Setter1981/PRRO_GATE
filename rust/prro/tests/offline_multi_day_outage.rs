//! CHARACTERISATION (2026-12-16, for the owner's decision — no production change): what a
//! register does through an outage of several days with the offline time limits lifted (the
//! emergency regime) and offline codes plentiful.
//!
//! Timeline through the REAL write path (`production_write_path_with_clock`) with a fixed clock,
//! the unconditional auto-Z, and the supervisor's own return loops against a stub tax service
//! that behaves like the real one where it matters (`offline_session_month_budget_and_empty_return.rs`:
//! it opens an offline session on a BEGIN, closes it on an END, refuses an offline document sent
//! outside one):
//!   day 1 — shift opened online, an online sale, the link is lost, offline sales;
//!   day 2 — the 24 h auto-Z closes the shift OFFLINE; the cashier opens the next shift and sells;
//!   day 3 — the link returns: probe, drain, convergence; the shift closes and one opens online.
//!
//! What it pins: after the offline Z the register opens a new shift beside the closing one and
//! sells on (until slice 6 of "a new shift during a long outage" it was refused
//! `SHIFT_CLOSING_IN_FLIGHT` until the link returned — the test's name still says so: the test
//! inventory counts tests by name). Nothing goes to manual reconciliation; on day 3 everything
//! drains in order, the first shift closed, the second open.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro_crypto::cms::signed_data::extract_econtent;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

const FN: &str = "4000000051";
const CASHIER: &str = "test-cashier";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── An attached CMS, so the stub tax service can read what it is sent ───

struct StubRawSigner;
impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

struct AttachedCmsCrypto;

#[async_trait]
impl CryptoProvider for AttachedCmsCrypto {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let signer = StubRawSigner;
        let cms = CmsSigner {
            cert_der: FIXTURE_CERT_DER,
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

fn signing_ctx(operator_id: &str) -> SigningContext {
    SigningContext {
        provider: Arc::new(AttachedCmsCrypto) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        ),
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
}

struct Loader;
#[async_trait]
impl OperatorKeyLoader for Loader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx(operator_id))
    }
}

// ─── The tax service, stubbed (as in offline_session_month_budget_and_empty_return.rs) ───

/// What one `send_chk` was: `B` BEGIN, `E` END, `D` any other document; `o` / `n` offline or
/// online; `!` refused.
struct TaxService {
    offline_session_open: Mutex<bool>,
    received: Mutex<Vec<String>>,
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
    fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let content = extract_econtent(&envelope.check_sign).unwrap_or_default();
        let xml = String::from_utf8_lossy(&content).to_string();
        let kind = if xml.contains(r#"<C T="109">"#) || xml.contains("<C T='109'>") {
            "B"
        } else if xml.contains(r#"<C T="110">"#) || xml.contains("<C T='110'>") {
            "E"
        } else {
            "D"
        };
        let offline = !envelope.id_offline.is_empty();
        let refused = {
            let mut open = self.offline_session_open.lock().unwrap();
            match kind {
                "B" => {
                    *open = true;
                    false
                }
                "E" => {
                    *open = false;
                    false
                }
                _ => offline && !*open,
            }
        };
        self.received.lock().unwrap().push(format!(
            "{kind}{}{}",
            if offline { "o" } else { "n" },
            if refused { "!" } else { "" }
        ));
        if refused {
            return Err(DpsError::Server {
                code: -5,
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

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("multi_day.db");
    std::mem::forget(dir);
    let db = db_path.display().to_string().replace('\\', "/");
    let toml = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
         secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8445\"\n\n[offline]\nemergency_regime = true\n"
    );
    App::boot(AppConfig::from_toml(&toml).unwrap())
        .await
        .unwrap()
}

async fn seed_register(app: &App) {
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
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
    .expect("seed FN config");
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
    let codes: Vec<String> = (0..50).map(|i| format!("MD-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed codes");
}

fn entry(op: &str, payload: &str, idem: &str, at: &str, total: Option<i64>) -> NewInboxEntry {
    NewInboxEntry {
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
        business_ts: Some(at.into()),
        total_sum_kop: total,
    }
}

/// One request at `at` through the production write path whose clock reads `at`.
async fn at(
    app: &App,
    registry: &Arc<BindingsRegistry>,
    at: &str,
    e: NewInboxEntry,
) -> Result<FiscalOutcome, FiscalError> {
    let wp = production_write_path_with_clock(
        app.clone(),
        registry.clone(),
        Arc::new(FixedClock::from_rfc3339(at)),
    );
    let row = match inbox::insert(app.db(), &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await
}

async fn sell(app: &App, registry: &Arc<BindingsRegistry>, when: &str, idem: &str) -> String {
    let e = entry("SELL", SELL_PAYLOAD, idem, when, Some(15000));
    describe(at(app, registry, when, e).await)
}

/// An answer as the caller sees it: the document state, or the refusal's code and the text the
/// HTTP answer carries (`runtime::ingress::handler`).
fn describe(result: Result<FiscalOutcome, FiscalError>) -> String {
    match result {
        Ok(o) => format!("{:?}", o.document_state),
        Err(FiscalError::ShiftGuardRefused { code, .. }) => {
            format!("422 {code}: shift guard refused ({code})")
        }
        Err(FiscalError::OfflineRefused { code, .. }) => {
            format!("503 {code}: node refused fiscalization ({code})")
        }
        Err(other) => format!("{other:?}"),
    }
}

async fn register_state(pool: &SqlitePool) -> (String, String) {
    sqlx::query_as("SELECT mode, shift_state FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn sessions(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY opened_at",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `doc_type state` of every document, in local-number order.
async fn documents(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT doc_type || ' ' || state FROM fiscal_documents WHERE fiscal_number = ? \
         ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn shift_states(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY serial")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_three_day_outage_with_the_limits_lifted_stops_selling_at_the_offline_z_until_the_link_returns(
) {
    let app = boot_app().await;
    seed_register(&app).await;
    let tax = Arc::new(TaxService::new());
    let registry = Arc::new(
        BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            tax.clone() as Arc<dyn DpsChannel>,
            &Loader,
        )
        .await
        .expect("registry"),
    );

    // ── Day 1: online, then the link is lost ──
    let open = entry(
        "SHIFT_OPEN",
        SHIFT_OPEN_PAYLOAD,
        "md-open-1",
        "2026-07-06T08:00:00Z",
        None,
    );
    assert_eq!(
        describe(at(&app, &registry, "2026-07-06T08:00:00Z", open).await),
        "Ack"
    );
    assert_eq!(
        sell(&app, &registry, "2026-07-06T09:00:00Z", "md-sell-online").await,
        "Ack"
    );
    prro::admin::go_offline(app.db(), FN, "the link is lost")
        .await
        .expect("GO_OFFLINE");
    sqlx::query("UPDATE offline_sessions SET opened_at = ? WHERE fiscal_number = ?")
        .bind("2026-07-06T10:00:00Z")
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    for (when, idem) in [
        ("2026-07-06T11:00:00Z", "md-sell-off-1"),
        ("2026-07-06T20:00:00Z", "md-sell-off-2"),
    ] {
        assert_eq!(sell(&app, &registry, when, idem).await, "OfflineLocalAck");
    }

    // ── Day 2: the 24 h auto-Z, then the cashier tries to work ──
    let ctx = signing_ctx(CASHIER);
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let view = RuntimeView {
        dps: tax.as_ref(),
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    let auto_z = app
        .auto_z_close_over_limit_for_fn(
            FN,
            &FixedClock::from_rfc3339("2026-07-07T08:01:00Z"),
            &view,
        )
        .await
        .expect("auto-Z tick");
    eprintln!("TRACE day 2 08:01 auto-Z: {auto_z:?}");
    eprintln!(
        "TRACE day 2 after the auto-Z: register {:?}, shifts {:?}, sessions {:?}",
        register_state(app.db()).await,
        shift_states(app.db()).await,
        sessions(app.db()).await
    );
    assert_eq!(
        register_state(app.db()).await,
        (
            "OFFLINE".to_string(),
            "CLOSING_LOCAL_PENDING_DRAIN".to_string()
        )
    );

    let open2 = entry(
        "SHIFT_OPEN",
        SHIFT_OPEN_PAYLOAD,
        "md-open-2",
        "2026-07-07T09:00:00Z",
        None,
    );
    let open2 = describe(at(&app, &registry, "2026-07-07T09:00:00Z", open2).await);
    eprintln!("TRACE day 2 09:00 shift open: {open2}");
    assert_eq!(open2, "OfflineLocalAck");
    let sale2 = sell(&app, &registry, "2026-07-07T09:05:00Z", "md-sell-day2").await;
    eprintln!("TRACE day 2 09:05 sale: {sale2}");
    assert_eq!(sale2, "OfflineLocalAck");
    let day2_docs = documents(app.db()).await;
    eprintln!("TRACE day 2 documents: {day2_docs:?}");
    assert_eq!(
        day2_docs,
        vec![
            "SHIFT_OPEN ACK",
            "SELL ACK",
            "OFFLINE_SESSION_BEGIN OFFLINE_LOCAL_ACK",
            "SELL OFFLINE_LOCAL_ACK",
            "SELL OFFLINE_LOCAL_ACK",
            "Z_REPORT OFFLINE_LOCAL_ACK",
            "SHIFT_OPEN OFFLINE_LOCAL_ACK",
            "SELL OFFLINE_LOCAL_ACK",
        ],
        "day 2: the next shift and its sale, behind the Z"
    );
    assert_eq!(sessions(app.db()).await, vec!["OPEN"]);
    let sent_before = tax.received().len();

    // ── Day 3: the link returns — the supervisor's own loops ──
    let probe = return_online_probe::run_tick_for_fn(app.db(), tax.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    eprintln!("TRACE day 3 probe: {probe:?}");
    for tick in 0..3 {
        let drained = app.drain_offline_backlog_scheduled(FN, &view).await;
        let converged = app.converge_online_for_fn(FN, &view).await;
        eprintln!("TRACE day 3 tick {tick}: drain {drained:?}; convergence {converged:?}");
        if register_state(app.db()).await.0 == "ONLINE" {
            break;
        }
    }
    let wire = tax.received()[sent_before..].to_vec();
    eprintln!("TRACE day 3 drain on the wire: {wire:?}");
    let after = register_state(app.db()).await;
    let docs = documents(app.db()).await;
    eprintln!(
        "TRACE day 3 after the drain: register {after:?}, shifts {:?}, sessions {:?}, documents {docs:?}",
        shift_states(app.db()).await,
        sessions(app.db()).await
    );
    assert_eq!(
        wire,
        vec!["Bo", "Do", "Do", "Do", "Do", "Do", "En"],
        "BEGIN, both shifts' documents in order, then the END — nothing refused"
    );
    assert_eq!(after, ("ONLINE".to_string(), "OPENED".to_string()));
    assert_eq!(shift_states(app.db()).await, vec!["CLOSED", "OPENED"]);
    assert!(
        !docs
            .iter()
            .any(|d| d.contains("REQUIRES_MANUAL_RECONCILIATION")),
        "{docs:?}"
    );
    assert_eq!(sessions(app.db()).await, vec!["CLOSED"]);

    // The register works online: day 2's shift closes and day 3's opens.
    let z2 = entry("Z_REPORT", "{}", "md-z-2", "2026-07-08T08:30:00Z", None);
    assert_eq!(
        describe(at(&app, &registry, "2026-07-08T08:30:00Z", z2).await),
        "Ack"
    );
    let open3 = entry(
        "SHIFT_OPEN",
        SHIFT_OPEN_PAYLOAD,
        "md-open-3",
        "2026-07-08T09:00:00Z",
        None,
    );
    let open3 = describe(at(&app, &registry, "2026-07-08T09:00:00Z", open3).await);
    eprintln!("TRACE day 3 09:00 shift open: {open3}");
    assert_eq!(open3, "Ack");
}
