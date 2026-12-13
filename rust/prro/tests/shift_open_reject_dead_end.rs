//! P1 (rehearsal 2026-12-13) — a definite tax-service refusal of a register's
//! online `SHIFT_OPEN`, driven through the REAL ingress core (`handle_command` →
//! inbox → live binding → staged pipeline) with only the tax service simulated.
//!
//! What the rehearsal saw: a register with no documents anywhere sent its first
//! `SHIFT_OPEN`; the tax service refused it definitively (`-2`, "this key opens a
//! shift on another device"). The document went `SENDING → REJECTED` (pre-SENT
//! reject: lnd consumed, chain seed not advanced — the D2 pin), but the SHIFT went
//! `OPENING → REQUIRES_MANUAL_RECONCILIATION` and the caller got HTTP 500
//! `SHIFT_MANUAL_RECON` without the server's code or text. No path leaves that
//! state: a new `SHIFT_OPEN` is refused and boot preserves it.
//!
//! The tests here PIN that behaviour as it is on `main` today, so the fix flips them
//! visibly (each is edited in place when its pinned behaviour legitimately changes).

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::reconciliation::boot_phase::{self, BranchOutcome};
use prro::services::reconciliation::ReconcileGuard;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

/// Invented register number (the one the neighbouring full-stack matrix uses).
const FN: &str = "4000000042";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
/// Invented refusal text in the shape of the one the rehearsal saw.
const REFUSAL_TEXT: &str = "test: this key opens a shift on another device";

// ── the simulated tax service ────────────────────────────────────────────────

/// Accepts every send (fresh server number) and answers `last_chk` with KVT1
/// evidence — except that `refuse_next(fn, code)` makes that register's NEXT
/// `send_chk` a definite `Server { code }` refusal. Counts wire sends, so a test
/// can prove a replay reached nothing.
struct RefusingDps {
    refuse_next: Mutex<HashMap<String, i32>>,
    sends: AtomicUsize,
    accepted: AtomicUsize,
}

impl RefusingDps {
    fn new() -> Self {
        Self {
            refuse_next: Mutex::new(HashMap::new()),
            sends: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
        }
    }
    fn refuse_next(&self, fiscal_number: &str, code: i32) {
        self.refuse_next
            .lock()
            .unwrap()
            .insert(fiscal_number.to_string(), code);
    }
    fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for RefusingDps {
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }

    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.sends.fetch_add(1, Ordering::SeqCst);
        if let Some(code) = self.refuse_next.lock().unwrap().remove(e.rro_fn.as_str()) {
            return Err(DpsError::Server {
                code,
                message: REFUSAL_TEXT.into(),
            });
        }
        let n = self.accepted.fetch_add(1, Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("DPS-SFN-{n}"),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn last_chk(&self, _f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let n = self.accepted.load(Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("DPS-SFN-{}", n.saturating_sub(1)),
            id_sign: vec![],
            data_sign: vec![0xA0u8.wrapping_add(n as u8); 64],
        })
    }

    async fn ping(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn status_rro(&self, _f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: "test".into(),
        })
    }

    async fn info_rro(&self, _f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("test: info_rro not scripted".into()))
    }

    async fn ask_offline_codes(&self, _e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal("test: ask_offline_codes not scripted".into()))
    }
}

// ── app + registry (the full-stack matrix scaffolding, trimmed) ──────────────

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("reject.db");
    std::mem::forget(dir);
    let db_path = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8444\"\n"
    );
    App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap()
}

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

async fn fresh_harness() -> (App, Arc<RefusingDps>, Arc<dyn WritePathEntry>) {
    let app = boot_app().await;
    let dps = Arc::new(RefusingDps::new());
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
            operator_id: "test-cashier".to_string(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: format!("/tmp/k-{FN}.dat"),
            key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
        },
    )
    .await
    .expect("seed operator");
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("bootstrap FN defaults");
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        dps.clone() as Arc<dyn DpsChannel>,
        &FixtureLoader,
    )
    .await
    .expect("build_from_db");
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
    let wp = production_write_path(app.clone(), Arc::new(registry));
    (app, dps, wp)
}

// ── driver + probes ──────────────────────────────────────────────────────────

/// What the caller got back: HTTP status, then either the document state (success)
/// or the error code, then the message.
struct Answer {
    status: u16,
    code: String,
    message: String,
}

async fn drive(app: &App, wp: &dyn WritePathEntry, command_type: &str, idem: &str) -> Answer {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}","idempotency_key":"{idem}","cashier_id":"test-cashier","department":null,"return_check_number":null,"payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
    );
    let cmd: CanonicalCommand = serde_json::from_str(&body).expect("parse wire command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        app.db(),
        app.db_secure(),
        wp,
    )
    .await;
    let answer = match resp.body {
        IngressBody::Success(cr) => Answer {
            status: resp.http_status,
            code: cr.document_state,
            message: String::new(),
        },
        IngressBody::Error(er) => Answer {
            status: resp.http_status,
            code: er.error_code,
            message: er.error_message,
        },
        IngressBody::XReport(_) => unreachable!("no X-report is driven here"),
    };
    eprintln!(
        "TRACE {command_type} {idem} -> {} {} ({})",
        answer.status, answer.code, answer.message
    );
    answer
}

async fn node(pool: &SqlitePool) -> (String, Option<Vec<u8>>, i64, Option<Vec<u8>>) {
    sqlx::query_as(
        "SELECT shift_state, current_shift_id, next_lnd, last_known_unsigned_xml_sha256 \
         FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(lnd, doc_type, state, server_fiscal_no)` of every document of the register.
async fn docs(pool: &SqlitePool) -> Vec<(i64, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT lnd, doc_type, state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `state` of every shift of the register, oldest first.
async fn shifts(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY rowid")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The payloads of every audit row of `event_type`.
async fn audit(pool: &SqlitePool, event_type: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY rowid",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

// ── the pin ──────────────────────────────────────────────────────────────────

/// PIN (behaviour on `main` before the fix) — tonight's run, reproduced: the very
/// first document of a register, an online `SHIFT_OPEN`, is refused with `-2`.
/// The document rests `REJECTED` (lnd 1, no server number, seed still absent), the
/// shift is escalated to manual reconciliation, the caller gets 500
/// `SHIFT_MANUAL_RECON`, a new `SHIFT_OPEN` is refused without reaching the tax
/// service, and boot preserves the state — the register is dead in this database.
#[tokio::test]
async fn pin_first_shift_open_refused_dead_ends_the_register() {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db();
    assert_eq!(node(pool).await.3, None, "a fresh register has no chain seed");

    dps.refuse_next(FN, -2);
    let first = drive(&app, &*wp, "SHIFT_OPEN", "open-1").await;
    assert_eq!(dps.sends(), 1, "the SHIFT_OPEN reached the tax service once");

    // The answer: 500 SHIFT_MANUAL_RECON, nothing of the server's refusal in it.
    assert_eq!(first.status, 500);
    assert_eq!(first.code, "SHIFT_MANUAL_RECON");
    assert!(!first.message.contains(REFUSAL_TEXT));

    // The document: lnd 1, REJECTED, no server number; the seed is still absent.
    assert_eq!(
        docs(pool).await,
        vec![(1, "SHIFT_OPEN".into(), "REJECTED".into(), None)]
    );
    let (node_shift, current, next_lnd, seed) = node(pool).await;
    assert_eq!(seed, None, "a pre-SENT refusal does not advance the seed (D2)");
    assert_eq!(next_lnd, 2, "the refused document consumed lnd 1");

    // The shift: escalated to manual reconciliation, projection pointing at it.
    assert_eq!(shifts(pool).await, vec!["REQUIRES_MANUAL_RECONCILIATION"]);
    assert_eq!(node_shift, "REQUIRES_MANUAL_RECONCILIATION");
    assert!(current.is_some());

    // The audit trail the rehearsal showed.
    let rejected = audit(pool, "STAGE_SEND_REJECTED").await;
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].contains("\"retry_class\":\"TerminalReject\""));
    let escalated = audit(pool, "INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL").await;
    assert_eq!(escalated.len(), 1);
    assert!(escalated[0].contains("\"failure_class\":\"z_shift_dps_reject\""));
    assert!(escalated[0].contains("\"current_shift_state\":\"OPENING\""));
    assert_eq!(audit(pool, "INLINE_Z_SHIFT_REJECT").await.len(), 1);

    // A new SHIFT_OPEN cannot leave the state: refused, nothing minted, nothing sent.
    let again = drive(&app, &*wp, "SHIFT_OPEN", "open-2").await;
    assert_ne!(again.status, 200);
    assert_eq!(docs(pool).await.len(), 1);
    assert_eq!(dps.sends(), 1);

    // Boot preserves it.
    let outcome = boot_phase::run_boot_reconciliation(
        &ReconcileGuard::for_integration_test_only(),
        pool,
        FN,
        None,
    )
    .await
    .expect("boot reconciliation");
    eprintln!("TRACE boot -> {outcome:?}");
    assert!(matches!(outcome, BranchOutcome::PreservedManualRecon));
    assert_eq!(node(pool).await.0, "REQUIRES_MANUAL_RECONCILIATION");
    assert_eq!(audit(pool, "NODE_STATE_BOOT_MANUAL_RECON_PRESERVED").await.len(), 1);

    prro::db::invariant_scan::assert_clean(pool).await;
}
