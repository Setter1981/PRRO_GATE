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
//! The pin below reproduces that run (edited in place: decisions 1 + 2 — the refused
//! open's shift is quarantined and the caller gets the server's refusal); the other
//! tests cover the register reopening at once, the boot recovery of a register the
//! pre-fix path already left stuck (decision 3) and every shape it must NOT touch.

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
    refuse_next: Mutex<HashMap<String, (i32, String)>>,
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
        self.refuse_next_with(fiscal_number, code, REFUSAL_TEXT);
    }
    fn refuse_next_with(&self, fiscal_number: &str, code: i32, text: &str) {
        self.refuse_next
            .lock()
            .unwrap()
            .insert(fiscal_number.to_string(), (code, text.to_string()));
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
        if let Some((code, message)) = self.refuse_next.lock().unwrap().remove(e.rro_fn.as_str()) {
            return Err(DpsError::Server { code, message });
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
        Err(DpsError::Internal(
            "test: ask_offline_codes not scripted".into(),
        ))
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
    /// The error answer's `other_fiscal_number` field.
    other: Option<String>,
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
            other: None,
        },
        IngressBody::Error(er) => Answer {
            status: resp.http_status,
            code: er.error_code,
            message: er.error_message,
            other: er.other_fiscal_number,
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

/// PIN — tonight's run: the very first document of a register, an online `SHIFT_OPEN`,
/// is refused with `-2`.  EDITED IN PLACE for decisions 1 + 2 — on `main` the shift was
/// escalated to manual reconciliation, the caller got 500 `SHIFT_MANUAL_RECON`, a new
/// `SHIFT_OPEN` was refused and boot preserved the state (the register was dead).  Now:
/// the document rests `REJECTED` (lnd 1, no server number, seed still absent — D2), the
/// never-opened shift is quarantined (`ERROR`, no active shift), the caller gets the
/// refused-SELL answer (422 `FISCAL_REJECTED`) carrying the server's code and text, and
/// the register opens a shift at once.
#[tokio::test]
async fn pin_first_shift_open_refused_dead_ends_the_register() {
    let s = refused(false, -2).await;
    assert_eq!(s.lnd, 1);
    assert_eq!(
        s.dps.sends(),
        1,
        "the SHIFT_OPEN reached the tax service once"
    );
    let rejected = audit(s.app.db(), "STAGE_SEND_REJECTED").await;
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].contains("\"retry_class\":\"TerminalReject\""));
    assert_reopens_at_once(&s).await;
}

/// Decisions 1 + 2 on a register with history and another terminal code (`-5`).
#[tokio::test]
async fn refused_open_with_history_reopens_chained_from_the_unmoved_seed() {
    let s = refused(true, -5).await;
    assert_eq!(s.lnd, 3);
    assert_reopens_at_once(&s).await;
}

/// The register opens a shift right after the refusal: the next lnd, chained from the
/// seed the refused document left untouched; boot finds nothing to recover.
async fn assert_reopens_at_once(s: &Stuck) {
    let pool = s.app.db();
    let sends = s.dps.sends();
    let reopened = drive(&s.app, &*s.wp, "SHIFT_OPEN", "reopen").await;
    assert_eq!((reopened.status, reopened.code.as_str()), (200, "ACK"));
    assert_eq!(s.dps.sends(), sends + 1);
    assert_eq!(
        docs(pool).await.last().cloned().map(|d| (d.0, d.1, d.2)),
        Some((s.lnd + 1, "SHIFT_OPEN".into(), "ACK".into()))
    );
    assert_eq!(previous_hash(pool, s.lnd + 1).await, s.seed_before);
    assert_eq!(node(pool).await.0, "OPENED");
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "ERROR");
    assert!(!matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved { .. }
    ));
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED")
        .await
        .is_empty());
    prro::db::invariant_scan::assert_clean(pool).await;
}

// ── decision 3: boot recovers an already-stuck register ──────────────────────

async fn boot(pool: &SqlitePool) -> BranchOutcome {
    let outcome = boot_phase::run_boot_reconciliation(
        &ReconcileGuard::for_integration_test_only(),
        pool,
        FN,
        None,
    )
    .await
    .expect("boot reconciliation");
    eprintln!("TRACE boot -> {outcome:?}");
    outcome
}

/// A register whose online `SHIFT_OPEN` the tax service definitively refused.
struct Stuck {
    app: App,
    dps: Arc<RefusingDps>,
    wp: Arc<dyn WritePathEntry>,
    shift_id: Vec<u8>,
    /// lnd of the refused SHIFT_OPEN.
    lnd: i64,
    /// The chain seed before the refusal (the refusal must not have moved it).
    seed_before: Option<Vec<u8>>,
}

/// Decisions 1 + 2: the refusal through the real path, and every effect of it.
/// `history`: first a full shift (open + Z, both accepted), so the register has a
/// chain seed and earlier documents; otherwise the refused open is its first document.
async fn refused(history: bool, code: i32) -> Stuck {
    let (app, dps, wp) = fresh_harness().await;
    if history {
        assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "h-open").await.status, 200);
        assert_eq!(drive(&app, &*wp, "Z_REPORT", "h-z").await.status, 200);
    }
    let pool = app.db();
    let seed_before = node(pool).await.3;
    assert_eq!(seed_before.is_some(), history);
    dps.refuse_next(FN, code);
    let answer = drive(&app, &*wp, "SHIFT_OPEN", "open-1").await;
    // Decision 2: the refused-SELL answer, carrying the server's code and text.
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (422, "FISCAL_REJECTED")
    );
    assert_eq!(
        answer.message,
        format!("DPS rejected the receipt (tax service code {code}: {REFUSAL_TEXT})")
    );
    assert_eq!(answer.other, None);
    // Decision 1: the document rests REJECTED, the seed unmoved (D2), the shift
    // quarantined, the register without an active shift.
    let (node_shift, current, next_lnd, seed) = node(pool).await;
    assert_eq!((node_shift.as_str(), current), ("CLOSED", None));
    assert_eq!(
        seed, seed_before,
        "a pre-SENT refusal does not move the seed"
    );
    let lnd = next_lnd - 1;
    assert_eq!(
        docs(pool).await.last().cloned(),
        Some((lnd, "SHIFT_OPEN".into(), "REJECTED".into(), None))
    );
    let shift_id: Vec<u8> = sqlx::query_scalar(
        "SELECT shift_id FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(shift_row_state(pool, &shift_id).await, "ERROR");
    let quarantined = audit(pool, "INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED").await;
    assert_eq!(quarantined.len(), 1);
    assert!(quarantined[0].contains(&format!("\"lnd\":{lnd}")));
    assert!(quarantined[0].contains(REFUSAL_TEXT));
    assert_eq!(audit(pool, "INLINE_SHIFT_OPEN_REJECT").await.len(), 1);
    assert!(audit(pool, "INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL")
        .await
        .is_empty());
    prro::db::invariant_scan::assert_clean(pool).await;
    Stuck {
        shift_id,
        app,
        dps,
        wp,
        lnd,
        seed_before,
    }
}

/// Decision 3's input: a database the PRE-fix inline path left (the rehearsal's) — the
/// refused open's shift escalated to manual reconciliation with its escalation audit
/// row, exactly as `escalate_fn_to_manual_recon` wrote them, and no quarantine.
async fn stuck(history: bool, code: i32) -> Stuck {
    let s = refused(history, code).await;
    let pool = s.app.db();
    sqlx::query("UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION' WHERE shift_id = ?")
        .bind(&s.shift_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE node_state SET shift_state = 'REQUIRES_MANUAL_RECONCILIATION', \
         current_shift_id = ? WHERE fiscal_number = ?",
    )
    .bind(&s.shift_id)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    exec(
        pool,
        "DELETE FROM audit_log WHERE event_type = 'INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED' \
         AND ? IS NOT NULL",
    )
    .await;
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         SELECT 'shift', lower(hex(?1)), 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL', 'CRITICAL', \
           json_object('fiscal_number', ?2, 'shift_id', lower(hex(?1)), \
             'document_id', lower(hex(document_id)), 'failure_class', 'z_shift_dps_reject', \
             'current_shift_state', 'OPENING', 'halt_position', 0) \
         FROM fiscal_documents WHERE fiscal_number = ?2 AND lnd = ?3",
    )
    .bind(&s.shift_id)
    .bind(FN)
    .bind(s.lnd)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(node(pool).await.0, "REQUIRES_MANUAL_RECONCILIATION");
    s
}

async fn shift_row_state(pool: &SqlitePool, shift_id: &[u8]) -> String {
    sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
        .bind(shift_id)
        .fetch_one(pool)
        .await
        .unwrap()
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

/// Boot recovers `s`; the register then opens a shift at once — the next lnd, chained
/// from the seed the refused document left untouched — and a second boot is idempotent.
async fn assert_recovered_and_reopens(s: &Stuck) {
    let pool = s.app.db();
    let outcome = boot(pool).await;
    assert!(matches!(
        outcome,
        BranchOutcome::OrphanShiftResolved {
            orphans_resolved: 1
        }
    ));
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "ERROR");
    let (node_shift, current, next_lnd, seed) = node(pool).await;
    assert_eq!((node_shift.as_str(), current), ("CLOSED", None));
    assert_eq!(next_lnd, s.lnd + 1);
    assert_eq!(seed, s.seed_before);
    let recovered = audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED").await;
    assert_eq!(recovered.len(), 1);
    assert!(recovered[0].contains(&format!("\"lnd\":{}", s.lnd)));
    assert!(audit(pool, "NODE_STATE_BOOT_MANUAL_RECON_PRESERVED")
        .await
        .is_empty());
    assert_eq!(docs(pool).await[(s.lnd - 1) as usize].2, "REJECTED");
    prro::db::invariant_scan::assert_clean(pool).await;

    let sends = s.dps.sends();
    let reopened = drive(&s.app, &*s.wp, "SHIFT_OPEN", "reopen").await;
    assert_eq!((reopened.status, reopened.code.as_str()), (200, "ACK"));
    assert_eq!(s.dps.sends(), sends + 1);
    assert_eq!(
        docs(pool).await.last().cloned().map(|d| (d.0, d.1, d.2)),
        Some((s.lnd + 1, "SHIFT_OPEN".into(), "ACK".into()))
    );
    assert_eq!(previous_hash(pool, s.lnd + 1).await, s.seed_before);
    assert_eq!(node(pool).await.0, "OPENED");
    assert_eq!(
        shifts(pool).await.last().map(String::as_str),
        Some("OPENED")
    );

    assert!(!matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved { .. }
    ));
    assert_eq!(
        audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED").await.len(),
        1
    );
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Decision 3 — the rehearsal's register (refusal `-2` of its very first document).
#[tokio::test]
async fn boot_recovers_first_document_refused_open_and_register_reopens() {
    let s = stuck(false, -2).await;
    assert_recovered_and_reopens(&s).await;
}

/// Decision 3 — a register with history, another terminal code (`-5`).
#[tokio::test]
async fn boot_recovers_refused_open_with_history_and_chain_seed_unmoved() {
    let s = stuck(true, -5).await;
    assert_recovered_and_reopens(&s).await;
}

/// Boot leaves `s` exactly as `main` did: manual reconciliation preserved, nothing
/// quarantined.
async fn assert_preserved(s: &Stuck) {
    let pool = s.app.db();
    let outcome = boot(pool).await;
    assert!(
        matches!(outcome, BranchOutcome::PreservedManualRecon),
        "expected the manual-reconciliation state preserved, got {outcome:?}"
    );
    assert_eq!(node(pool).await.0, "REQUIRES_MANUAL_RECONCILIATION");
    assert_eq!(
        shift_row_state(pool, &s.shift_id).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED")
        .await
        .is_empty());
    assert_eq!(
        audit(pool, "NODE_STATE_BOOT_MANUAL_RECON_PRESERVED")
            .await
            .len(),
        1
    );
}

async fn exec(pool: &SqlitePool, sql: &str) {
    sqlx::query(sql).bind(FN).execute(pool).await.unwrap();
}

/// `sql` (bound: FN) changes something of the register that is NOT part of the undo's condition
/// (`transition::undo_refused_shift_document` — the ONE condition the write path is judged by
/// too): the refused open of the stuck register is undone all the same.
async fn undone_whatever(sql: &str) -> Stuck {
    let s = stuck(true, -2).await;
    let pool = s.app.db();
    exec(pool, sql).await;
    boot(pool).await;
    let (node_shift, current, _, _) = node(pool).await;
    assert_eq!((node_shift.as_str(), current), ("CLOSED", None));
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "ERROR");
    assert_eq!(
        audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED").await.len(),
        1
    );
    s
}

// Each test below breaks exactly ONE condition of the recovery predicate — or, where its comment
// says so, one of the start's own OLD conditions, which the one definition does not ask.

/// The node's mode is not part of the condition (the name states the start's own old one): the
/// refusal is undone in any mode, and the mode — a stop included — stays as it was.
#[tokio::test]
async fn boot_preserves_refused_open_when_node_not_online() {
    for mode in ["OFFLINE", "STOP_MODE", "BLOCKED"] {
        let s = undone_whatever(&format!(
            "UPDATE node_state SET mode = '{mode}' WHERE fiscal_number = ?"
        ))
        .await;
        let now: String = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(s.app.db())
            .await
            .unwrap();
        assert_eq!(now, mode, "the mode is not touched");
    }
}

#[tokio::test]
async fn boot_preserves_refused_open_when_shift_row_not_in_manual_recon() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE shifts SET state = 'OPENED' WHERE fiscal_number = ?",
    )
    .await;
    let pool = s.app.db();
    assert!(matches!(
        boot(pool).await,
        BranchOutcome::PreservedManualRecon
    ));
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "OPENED");
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED")
        .await
        .is_empty());
}

/// "One with any other document": an earlier document joined to the stuck shift.
#[tokio::test]
async fn boot_preserves_refused_open_when_shift_has_another_document() {
    let s = stuck(true, -2).await;
    sqlx::query("UPDATE fiscal_documents SET shift_id = ? WHERE fiscal_number = ? AND lnd = 1")
        .bind(&s.shift_id)
        .bind(FN)
        .execute(s.app.db())
        .await
        .unwrap();
    assert_preserved(&s).await;
}

#[tokio::test]
async fn boot_preserves_refused_open_when_only_document_is_not_shift_open() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE fiscal_documents SET doc_type = 'SHIFT_CLOSE' WHERE fiscal_number = ?",
    )
    .await;
    assert_preserved(&s).await;
}

#[tokio::test]
async fn boot_preserves_refused_open_when_open_is_not_rejected() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE fiscal_documents SET state = 'CANCELLED' WHERE fiscal_number = ?",
    )
    .await;
    assert_preserved(&s).await;
}

#[tokio::test]
async fn boot_preserves_refused_open_when_open_has_server_number() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE fiscal_documents SET server_fiscal_no = 'DPS-SFN-X' WHERE fiscal_number = ?",
    )
    .await;
    assert_preserved(&s).await;
}

/// "A drain reject": the escalation came from another path (here the boot / drain
/// pending-drain escalation event), not the inline SHIFT_OPEN reject arm.
#[tokio::test]
async fn boot_preserves_refused_open_when_escalation_is_not_the_inline_reject() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE audit_log SET event_type = 'BOOT_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL' \
         WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' AND ? IS NOT NULL",
    )
    .await;
    assert_preserved(&s).await;
}

#[tokio::test]
async fn boot_preserves_refused_open_when_escalation_names_another_document() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE audit_log SET event_payload_json = json_set(event_payload_json, \
         '$.document_id', 'ffffffffffffffffffffffffffffffff') \
         WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' AND ? IS NOT NULL",
    )
    .await;
    assert_preserved(&s).await;
}

/// A refused Z / SHIFT_CLOSE escalates from CLOSING (edge 12) — never recovered here.
#[tokio::test]
async fn boot_preserves_refused_open_when_escalation_is_not_from_opening() {
    let s = stuck(false, -2).await;
    exec(
        s.app.db(),
        "UPDATE audit_log SET event_payload_json = json_set(event_payload_json, \
         '$.current_shift_state', 'CLOSING') \
         WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' AND ? IS NOT NULL",
    )
    .await;
    assert_preserved(&s).await;
}

/// Another document of the register, in flight or undecided, is another matter (the name states the
/// start's own old condition): the refusal of the open is undone beside it.
#[tokio::test]
async fn boot_preserves_refused_open_when_a_document_is_in_flight() {
    for state in ["SENDING", "REQUIRES_MANUAL_RECONCILIATION"] {
        undone_whatever(&format!(
            "UPDATE fiscal_documents SET state = '{state}' WHERE fiscal_number = ? AND lnd = 1"
        ))
        .await;
    }
}

const LIVE_SESSION: &str =
    "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
     VALUES (x'0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F', ?, 'OPEN', '2026-12-13T00:00:00Z')";

/// What the start's old condition "no live offline session" protected, expressed for the
/// document itself: an open that is a DOCUMENT OF an offline session was issued here before the
/// tax service saw it — never undone here. A live session beside an online open is not that:
/// undone.
#[tokio::test]
async fn boot_preserves_refused_open_when_an_offline_session_is_live() {
    undone_whatever(LIVE_SESSION).await;

    let s = stuck(false, -2).await;
    exec(s.app.db(), LIVE_SESSION).await;
    exec(
        s.app.db(),
        "UPDATE fiscal_documents SET offline_session_id = x'0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F' \
         WHERE fiscal_number = ?",
    )
    .await;
    assert_preserved(&s).await;
}

/// Restart in the middle (today's inline path): a crash after the document's
/// `Sending → Rejected` commit and BEFORE the undo leaves the shift `OPENING`. The start undoes
/// the refusal by the write path's own definition (the name states the former route, the orphan
/// branch e2, which ended in the same state), and the register reopens.
#[tokio::test]
async fn restart_between_refusal_and_escalation_is_quarantined_by_the_orphan_path() {
    let s = stuck(false, -2).await;
    let pool = s.app.db();
    exec(
        pool,
        "UPDATE shifts SET state = 'OPENING' WHERE fiscal_number = ?",
    )
    .await;
    exec(
        pool,
        "UPDATE node_state SET shift_state = 'OPENING' WHERE fiscal_number = ?",
    )
    .await;
    exec(
        pool,
        "DELETE FROM audit_log WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' \
         AND ? IS NOT NULL",
    )
    .await;
    assert!(matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved {
            orphans_resolved: 1
        }
    ));
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "ERROR");
    assert_eq!(node(pool).await.0, "CLOSED");
    assert!(audit(pool, "SHIFT_BOOT_ORPHAN_ERROR").await.is_empty());
    assert_eq!(
        audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED").await.len(),
        1
    );
    let reopened = drive(&s.app, &*s.wp, "SHIFT_OPEN", "reopen").await;
    assert_eq!((reopened.status, reopened.code.as_str()), (200, "ACK"));
}

/// The ambiguous open keeps today's behaviour exactly: a transient answer after the
/// call started (`-3`) holds the document `SENDING`, the node goes STOP_MODE, the shift
/// stays `OPENING` — and boot does not touch it.
#[tokio::test]
async fn ambiguous_shift_open_is_held_and_boot_does_not_touch_it() {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db();
    dps.refuse_next(FN, -3);
    let held = drive(&app, &*wp, "SHIFT_OPEN", "open-held").await;
    assert_eq!(held.status, 202);
    assert_eq!(docs(pool).await[0].2, "SENDING");
    assert_eq!(node(pool).await.0, "OPENING");
    assert!(matches!(boot(pool).await, BranchOutcome::PreservedStopMode));
    assert_eq!(node(pool).await.0, "OPENING");
    assert_eq!(docs(pool).await[0].2, "SENDING");
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED")
        .await
        .is_empty());
}

/// A replay of the refused request (same idempotency key, same body) answers from the
/// inbox and issues nothing: no document, no lnd, no wire call.
#[tokio::test]
async fn replay_of_refused_shift_open_issues_nothing() {
    let s = refused(false, -2).await;
    let pool = s.app.db();
    let (docs_before, lnd_before, sends_before) =
        (docs(pool).await, node(pool).await.2, s.dps.sends());
    let replay = drive(&s.app, &*s.wp, "SHIFT_OPEN", "open-1").await;
    assert_ne!(replay.status, 200);
    assert_eq!(replay.code, "INBOX_REJECTED");
    assert_eq!(docs(pool).await, docs_before);
    assert_eq!(node(pool).await.2, lnd_before);
    assert_eq!(s.dps.sends(), sends_before);
}

/// A refused SELL is unchanged: 422 FISCAL_REJECTED, the shift stays OPENED, and boot
/// leaves it alone.
#[tokio::test]
async fn refused_sell_is_unchanged_and_boot_leaves_the_shift_open() {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db();
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    dps.refuse_next(FN, -2);
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SELL","idempotency_key":"sell-1","cashier_id":"test-cashier","department":null,"return_check_number":null,"payload":{{"direction":"SALE","goods":[{{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}}],"payments":[{{"type":"CASH","amount_kopecks":1500}}],"totals":{{"sale_kopecks":1500,"return_kopecks":0}}}}}}"#
    );
    let cmd: CanonicalCommand = serde_json::from_str(&body).expect("parse SELL");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        pool,
        app.db_secure(),
        &*wp,
    )
    .await;
    assert_eq!(resp.http_status, 422);
    match resp.body {
        IngressBody::Error(er) => {
            assert_eq!(er.error_code, "FISCAL_REJECTED");
            assert_eq!(er.error_message, "DPS rejected the receipt");
            assert_eq!(er.other_fiscal_number, None);
        }
        _ => panic!("a refused SELL answers an error"),
    }
    assert_eq!(docs(pool).await[1].2, "REJECTED");
    assert_eq!(node(pool).await.0, "OPENED");
    boot(pool).await;
    assert_eq!(node(pool).await.0, "OPENED");
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED")
        .await
        .is_empty());
}

// ── 5a: the cashier's shift is open on another register (the server's -2) ────

/// Refuse the first SHIFT_OPEN with `-2` and `text`; return the answer and the refusal's
/// audit row (its severity, its payload).  The shift is quarantined either way (decision 1).
async fn refuse_open_with(text: &str) -> (Answer, String, String) {
    let (app, dps, wp) = fresh_harness().await;
    dps.refuse_next_with(FN, -2, text);
    let answer = drive(&app, &*wp, "SHIFT_OPEN", "open-1").await;
    let pool = app.db();
    assert_eq!(node(pool).await.0, "CLOSED");
    let (severity, payload): (String, String) = sqlx::query_as(
        "SELECT severity, event_payload_json FROM audit_log \
         WHERE event_type = 'INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let reopened = drive(&app, &*wp, "SHIFT_OPEN", "reopen").await;
    assert_eq!((reopened.status, reopened.code.as_str()), (200, "ACK"));
    (answer, severity, payload)
}

#[tokio::test]
async fn shift_open_elsewhere_names_the_other_register() {
    let text = "this key opens a shift on another device fn 4000000099";
    let (answer, severity, payload) = refuse_open_with(text).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE")
    );
    assert_eq!(answer.other.as_deref(), Some("4000000099"));
    assert!(answer.message.contains("register 4000000099"));
    assert!(answer
        .message
        .contains(&format!("tax service code -2: {text}")));
    assert_eq!(severity, "WARNING");
    assert!(payload.contains("\"other_fiscal_number\":\"4000000099\""));
    assert!(payload.contains("\"cashier_shift_open_elsewhere\":true"));
}

#[tokio::test]
async fn shift_open_elsewhere_without_a_number_keeps_the_code() {
    let text = "this key opens a shift on another device fn";
    let (answer, severity, payload) = refuse_open_with(text).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE")
    );
    assert_eq!(answer.other, None);
    assert!(answer.message.contains("another register"));
    assert!(answer
        .message
        .contains(&format!("tax service code -2: {text}")));
    assert_eq!(severity, "WARNING");
    assert!(payload.contains("\"other_fiscal_number\":null"));
    assert!(payload.contains("\"cashier_shift_open_elsewhere\":true"));
}

/// Another `-2` text is the generic refusal, not this warning.
#[tokio::test]
async fn another_minus_2_refusal_is_not_shift_open_elsewhere() {
    let text = "there can be only one signatory within a shift";
    let (answer, _severity, payload) = refuse_open_with(text).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (422, "FISCAL_REJECTED")
    );
    assert_eq!(answer.other, None);
    assert_eq!(
        answer.message,
        format!("DPS rejected the receipt (tax service code -2: {text})")
    );
    assert!(payload.contains("\"cashier_shift_open_elsewhere\":false"));
}
