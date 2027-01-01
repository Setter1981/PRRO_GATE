//! P1 (operator decision 2026-12-13) — a definite tax-service refusal of a register's
//! online `Z_REPORT` / `SHIFT_CLOSE`, driven through the REAL ingress core
//! (`handle_command` → inbox → live binding → staged pipeline) with only the tax
//! service simulated.
//!
//! Before: the refused Z's document went `SENDING → REJECTED` (pre-SENT: lnd consumed,
//! chain seed not advanced — D2) and the shift went `CLOSING →
//! REQUIRES_MANUAL_RECONCILIATION` (edge 12), the caller got 500 `SHIFT_MANUAL_RECON`
//! and no path left that state — the register died at the end of the day (e.g. the
//! answer to an offline session's END was lost, the server still held the session and
//! refused the Z with `-16`).
//!
//! Now: the shift goes back `CLOSING → OPENED` (edge 11), the caller gets 422
//! `FISCAL_REJECTED` with the server's code and text, the cashier sells on and retries
//! the Z; a register the pre-fix path already left stuck (and the crash window between
//! the refusal and the reopen) is recovered at boot; an ambiguous Z keeps today's hold.
//!
//! The Z number is given back (operator decision 2026-12-13, option B — no gap): the refused
//! document keeps its N, the counter goes back from N+1 to N in the reopen's transaction
//! (guarded: only from exactly N+1), and the retried Z carries the SAME N, which migration 050
//! allows beside a `REJECTED` document.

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
/// Invented refusal text in the shape of an offline session the server still holds.
const REFUSAL_TEXT: &str = "test: the offline session is not closed";

// ── the simulated tax service ────────────────────────────────────────────────

/// Accepts every send (fresh server number) and answers `last_chk` with KVT1
/// evidence — except that `fail_next(fn, err)` makes that register's NEXT `send_chk`
/// fail with `err`. Counts wire sends, so a test can prove a replay reached nothing.
struct RefusingDps {
    fail_next: Mutex<HashMap<String, DpsError>>,
    sends: AtomicUsize,
    accepted: AtomicUsize,
}

impl RefusingDps {
    fn new() -> Self {
        Self {
            fail_next: Mutex::new(HashMap::new()),
            sends: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
        }
    }
    fn refuse_next(&self, code: i32) {
        self.fail_next(DpsError::Server {
            code,
            message: REFUSAL_TEXT.to_string(),
        });
    }
    fn fail_next(&self, err: DpsError) {
        self.fail_next.lock().unwrap().insert(FN.to_string(), err);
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
        if let Some(err) = self.fail_next.lock().unwrap().remove(e.rro_fn.as_str()) {
            return Err(err);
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
    let db_path = dir.path().join("zreject.db");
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

async fn drive_payload(
    app: &App,
    wp: &dyn WritePathEntry,
    command_type: &str,
    idem: &str,
    payload: &str,
) -> Answer {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}","idempotency_key":"{idem}","cashier_id":"test-cashier","department":null,"return_check_number":null,"payload":{payload}}}"#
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

/// A shift-class command (`SHIFT_OPEN` / `Z_REPORT` / `SHIFT_CLOSE`).
async fn drive(app: &App, wp: &dyn WritePathEntry, command_type: &str, idem: &str) -> Answer {
    drive_payload(
        app,
        wp,
        command_type,
        idem,
        r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#,
    )
    .await
}

/// A cash sale of one item for `kop` kopecks; asserts it was accepted.
async fn sell(app: &App, wp: &dyn WritePathEntry, idem: &str, kop: i64) {
    let payload = format!(
        r#"{{"direction":"SALE","goods":[{{"name":"Item","quantity_milli":1000,"price_kopecks":{kop},"tax_group_1":1,"tax_group_2":0,"article_code":1}}],"payments":[{{"type":"CASH","amount_kopecks":{kop}}}],"totals":{{"sale_kopecks":{kop},"return_kopecks":0}}}}"#
    );
    let a = drive_payload(app, wp, "SELL", idem, &payload).await;
    assert_eq!((a.status, a.code.as_str()), (200, "ACK"), "sale {idem}");
}

async fn node(pool: &SqlitePool) -> (String, Option<Vec<u8>>, i64, Option<Vec<u8>>, i64) {
    sqlx::query_as(
        "SELECT shift_state, current_shift_id, next_lnd, last_known_unsigned_xml_sha256, \
         next_z_report_number FROM node_state WHERE fiscal_number = ?",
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

/// `(z_report_number, previous_hash, payload_json)` of the document at `lnd`.
async fn doc_at(pool: &SqlitePool, lnd: i64) -> (Option<i64>, Option<Vec<u8>>, String) {
    sqlx::query_as(
        "SELECT z_report_number, previous_hash, payload_json FROM fiscal_documents \
         WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn shift_row_state(pool: &SqlitePool, shift_id: &[u8]) -> String {
    sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
        .bind(shift_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(severity, payload)` of every audit row of `event_type`.
async fn audit(pool: &SqlitePool, event_type: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT severity, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY rowid",
    )
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn exec(pool: &SqlitePool, sql: &str) {
    sqlx::query(sql).bind(FN).execute(pool).await.unwrap();
}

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

// ── the refusal through the real path ────────────────────────────────────────

/// A register whose online Z / close the tax service definitively refused.
struct Refused {
    app: App,
    dps: Arc<RefusingDps>,
    wp: Arc<dyn WritePathEntry>,
    shift_id: Vec<u8>,
    /// lnd of the refused Z / close.
    lnd: i64,
    /// The Z number the refused document carries.
    z_no: i64,
    /// The chain seed before the refusal (the refusal must not have moved it).
    seed_before: Option<Vec<u8>>,
}

/// History (one accepted shift, so the register has a seed and a Z number 1), then a
/// shift with one sale of 15.00, then `close` (`Z_REPORT` / `SHIFT_CLOSE`) refused with
/// `code`.  Asserts every effect of the refusal under the operator decision.
async fn refused(close: &str, code: i32) -> Refused {
    let (app, dps, wp) = fresh_harness().await;
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "h-open").await.status, 200);
    assert_eq!(drive(&app, &*wp, "Z_REPORT", "h-z").await.status, 200);
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    sell(&app, &*wp, "sell-1", 1500).await;
    let pool = app.db();
    let (_, shift_before, _, seed_before, z_next_before) = node(pool).await;
    assert_eq!(z_next_before, 2);
    let sends = dps.sends();
    dps.refuse_next(code);
    let answer = drive(&app, &*wp, close, "z-1").await;
    assert_eq!(
        dps.sends(),
        sends + 1,
        "the close reached the tax service once"
    );
    // Item 4: the refused-SELL answer, carrying the server's code and text.
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (422, "FISCAL_REJECTED")
    );
    assert_eq!(
        answer.message,
        format!("DPS rejected the receipt (tax service code {code}: {REFUSAL_TEXT})")
    );
    // Items 1 + 2: the document rests REJECTED without a server number, the seed is
    // unmoved (D2), the shift is back OPENED (row and projection), same shift.
    let (node_shift, current, next_lnd, seed, z_next) = node(pool).await;
    assert_eq!(node_shift, "OPENED");
    assert_eq!(current, shift_before);
    assert_eq!(
        seed, seed_before,
        "a pre-SENT refusal does not move the seed"
    );
    let lnd = next_lnd - 1;
    assert_eq!(
        docs(pool).await.last().cloned(),
        Some((lnd, close.to_string(), "REJECTED".into(), None))
    );
    let shift_id = current.expect("the shift is still the register's");
    assert_eq!(shift_row_state(pool, &shift_id).await, "OPENED");
    // The refused document keeps its Z number N; the counter is given back to N (item 3).
    let z_no = doc_at(pool, lnd)
        .await
        .0
        .expect("a Z / close carries a Z number");
    assert_eq!((z_no, z_next), (2, 2));
    let reopened = audit(pool, "INLINE_Z_REFUSED_SHIFT_REOPENED").await;
    assert_eq!(reopened.len(), 1);
    assert_eq!(reopened[0].0, "WARNING");
    assert!(reopened[0].1.contains(&format!("\"lnd\":{lnd}")));
    assert!(reopened[0].1.contains("\"z_number_given_back\":true"));
    assert!(reopened[0]
        .1
        .contains(&format!("tax service code {code}: {REFUSAL_TEXT}")));
    assert!(reopened[0]
        .1
        .contains("\"observed_shift_state_pre\":\"CLOSING\""));
    assert_eq!(audit(pool, "INLINE_Z_CLOSE_REJECT").await.len(), 1);
    assert!(audit(pool, "INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL")
        .await
        .is_empty());
    prro::db::invariant_scan::assert_clean(pool).await;
    Refused {
        app,
        dps,
        wp,
        shift_id,
        lnd,
        z_no,
        seed_before,
    }
}

/// After the refusal the cashier sells on (chained from the unmoved seed) and the
/// retried Z closes the shift: accepted, its totals include the sale made after the
/// refusal, and it carries the refused document's SAME Z number.  Boot then finds
/// nothing to recover.
async fn assert_sells_on_and_closes(s: &Refused, close: &str) {
    let pool = s.app.db();
    sell(&s.app, &*s.wp, "sell-2", 2500).await;
    assert_eq!(doc_at(pool, s.lnd + 1).await.1, s.seed_before);
    let retried = drive(&s.app, &*s.wp, close, "z-2").await;
    assert_eq!((retried.status, retried.code.as_str()), (200, "ACK"));
    let (node_shift, _, _, _, z_next) = node(pool).await;
    assert_eq!(node_shift, "CLOSED");
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "CLOSED");
    let (z_no, _, payload) = doc_at(pool, s.lnd + 2).await;
    assert_eq!(
        docs(pool)
            .await
            .last()
            .map(|d| (d.0, d.1.clone(), d.2.clone())),
        Some((s.lnd + 2, close.to_string(), "ACK".to_string()))
    );
    let refused_payload = doc_at(pool, s.lnd).await.2;
    assert!(
        refused_payload.contains("\"sell_count\":1"),
        "{refused_payload}"
    );
    assert!(
        refused_payload.contains("\"sum_in_kop\":1500"),
        "{refused_payload}"
    );
    assert!(payload.contains("\"sell_count\":2"), "{payload}");
    assert!(payload.contains("\"sum_in_kop\":4000"), "{payload}");
    // Item 3: the retry carries the refused document's N (which keeps it), no gap.
    assert_eq!((z_no, z_next), (Some(s.z_no), s.z_no + 1));
    assert_eq!(doc_at(pool, s.lnd).await.0, Some(s.z_no));
    assert!(!matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved { .. }
    ));
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED")
        .await
        .is_empty());
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The end-of-day case: the server still holds an offline session and refuses the Z
/// with `-16`.
#[tokio::test]
async fn refused_z_minus_16_reopens_the_shift_and_the_retried_z_closes_it() {
    let s = refused("Z_REPORT", -16).await;
    assert_sells_on_and_closes(&s, "Z_REPORT").await;
}

/// Another terminal code (`-10`, the Z's XML refused).
#[tokio::test]
async fn refused_z_with_another_terminal_code_reopens_the_shift() {
    let s = refused("Z_REPORT", -10).await;
    assert_sells_on_and_closes(&s, "Z_REPORT").await;
}

#[tokio::test]
async fn refused_shift_close_reopens_the_shift() {
    let s = refused("SHIFT_CLOSE", -16).await;
    assert_sells_on_and_closes(&s, "SHIFT_CLOSE").await;
}

/// A replay of the refused Z request (same idempotency key, same body) answers from the
/// inbox and issues nothing: no document, no lnd, no Z number, no wire call.
#[tokio::test]
async fn replay_of_refused_z_issues_nothing() {
    let s = refused("Z_REPORT", -16).await;
    let pool = s.app.db();
    let (docs_before, node_before, sends_before) =
        (docs(pool).await, node(pool).await, s.dps.sends());
    let replay = drive(&s.app, &*s.wp, "Z_REPORT", "z-1").await;
    assert_ne!(replay.status, 200);
    assert_eq!(replay.code, "INBOX_REJECTED");
    assert_eq!(docs(pool).await, docs_before);
    assert_eq!(node(pool).await, node_before);
    assert_eq!(s.dps.sends(), sends_before);
}

/// The ambiguous Z keeps today's behaviour exactly: an answer that does not settle the
/// outcome (`-3`, or no answer at all) holds the document `SENDING`, the node goes
/// STOP_MODE, the shift stays `CLOSING` — and boot does not touch it.
async fn assert_ambiguous_z_held(err: DpsError) {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db();
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    dps.fail_next(err);
    let held = drive(&app, &*wp, "Z_REPORT", "z-held").await;
    assert_eq!(held.status, 202);
    assert_eq!(docs(pool).await[1].2, "SENDING");
    assert_eq!(node(pool).await.0, "CLOSING");
    assert!(matches!(boot(pool).await, BranchOutcome::PreservedStopMode));
    assert_eq!(node(pool).await.0, "CLOSING");
    assert_eq!(docs(pool).await[1].2, "SENDING");
    assert!(audit(pool, "INLINE_Z_REFUSED_SHIFT_REOPENED")
        .await
        .is_empty());
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED")
        .await
        .is_empty());
}

#[tokio::test]
async fn ambiguous_z_minus_3_is_held_and_not_reopened() {
    assert_ambiguous_z_held(DpsError::Server {
        code: -3,
        message: "test: save error".into(),
    })
    .await;
}

#[tokio::test]
async fn lost_answer_to_z_is_held_and_not_reopened() {
    assert_ambiguous_z_held(DpsError::Transport("test: the answer was lost".into())).await;
}

// ── a failed / missed reopen keeps the old escalation ─────────────────────────

/// The reopen's transaction fails (its audit row cannot be written): the envelope rolls
/// back and the pre-fix escalation follows — manual reconciliation, 500
/// `SHIFT_MANUAL_RECON` — the exact database the pre-fix path left (boot input below).
async fn stuck(close: &str) -> Refused {
    let (app, dps, wp) = fresh_harness().await;
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "h-open").await.status, 200);
    assert_eq!(drive(&app, &*wp, "Z_REPORT", "h-z").await.status, 200);
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    sell(&app, &*wp, "sell-1", 1500).await;
    let pool = app.db();
    let seed_before = node(pool).await.3;
    sqlx::query(
        "CREATE TRIGGER test_reopen_fails BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'INLINE_Z_REFUSED_SHIFT_REOPENED' \
         BEGIN SELECT RAISE(ABORT, 'test: the reopen fails'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    dps.refuse_next(-16);
    let answer = drive(&app, &*wp, close, "z-1").await;
    sqlx::query("DROP TRIGGER test_reopen_fails")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (500, "SHIFT_MANUAL_RECON")
    );
    let (node_shift, current, next_lnd, seed, _) = node(pool).await;
    assert_eq!(node_shift, "REQUIRES_MANUAL_RECONCILIATION");
    assert_eq!(seed, seed_before);
    let shift_id = current.unwrap();
    assert_eq!(
        shift_row_state(pool, &shift_id).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    let lnd = next_lnd - 1;
    let escalated = audit(pool, "INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL").await;
    assert_eq!(escalated.len(), 1);
    assert!(escalated[0]
        .1
        .contains("\"current_shift_state\":\"CLOSING\""));
    assert!(audit(pool, "INLINE_Z_REFUSED_SHIFT_REOPENED")
        .await
        .is_empty());
    let z_no = doc_at(pool, lnd).await.0.unwrap();
    assert_eq!(
        node(pool).await.4,
        z_no + 1,
        "the rolled-back reopen gave nothing back"
    );
    Refused {
        app,
        dps,
        wp,
        shift_id,
        lnd,
        z_no,
        seed_before,
    }
}

/// The reopen's precondition misses (here the refused document is no longer that bare
/// refusal by the time the reopen reads it): the old escalation stays.
#[tokio::test]
async fn reopen_precondition_missed_keeps_the_escalation() {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db();
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    sqlx::query(
        "CREATE TRIGGER test_refusal_stamped AFTER UPDATE OF state ON fiscal_documents \
         WHEN NEW.state = 'REJECTED' AND NEW.doc_type = 'Z_REPORT' \
         BEGIN UPDATE fiscal_documents SET server_fiscal_no = 'TEST-SFN' \
           WHERE document_id = NEW.document_id; END",
    )
    .execute(pool)
    .await
    .unwrap();
    dps.refuse_next(-16);
    let answer = drive(&app, &*wp, "Z_REPORT", "z-1").await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (500, "SHIFT_MANUAL_RECON")
    );
    assert_eq!(node(pool).await.0, "REQUIRES_MANUAL_RECONCILIATION");
    assert!(audit(pool, "INLINE_Z_REFUSED_SHIFT_REOPENED")
        .await
        .is_empty());
    assert_eq!(
        audit(pool, "INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL")
            .await
            .len(),
        1
    );
}

// ── item 5: boot recovers an already-stuck register ───────────────────────────

/// Boot recovers `s` back to `OPENED`; the cashier then sells on and the retried close
/// is accepted; a second boot is idempotent.
async fn assert_recovered(s: &Refused, close: &str, pre: &str) {
    let pool = s.app.db();
    let outcome = boot(pool).await;
    assert!(matches!(
        outcome,
        BranchOutcome::OrphanShiftResolved {
            orphans_resolved: 1
        }
    ));
    let (node_shift, current, next_lnd, seed, z_next) = node(pool).await;
    assert_eq!(node_shift, "OPENED");
    assert_eq!(current.as_deref(), Some(s.shift_id.as_slice()));
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "OPENED");
    assert_eq!((next_lnd, seed), (s.lnd + 1, s.seed_before.clone()));
    assert_eq!(z_next, s.z_no, "boot gives the refused Z number back");
    let recovered = audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED").await;
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].0, "CRITICAL");
    assert!(recovered[0].1.contains(&format!("\"lnd\":{}", s.lnd)));
    assert!(recovered[0].1.contains("\"z_number_given_back\":true"));
    assert!(recovered[0]
        .1
        .contains(&format!("\"observed_shift_state_pre\":\"{pre}\"")));
    assert!(audit(pool, "NODE_STATE_BOOT_MANUAL_RECON_PRESERVED")
        .await
        .is_empty());
    assert!(audit(pool, "SHIFT_BOOT_ORPHAN_ERROR").await.is_empty());
    assert_eq!(docs(pool).await[(s.lnd - 1) as usize].2, "REJECTED");
    prro::db::invariant_scan::assert_clean(pool).await;

    sell(&s.app, &*s.wp, "sell-2", 2500).await;
    let retried = drive(&s.app, &*s.wp, close, "z-2").await;
    assert_eq!((retried.status, retried.code.as_str()), (200, "ACK"));
    assert_eq!(node(pool).await.0, "CLOSED");
    let (retried_z_no, _, retried_payload) = doc_at(pool, s.lnd + 2).await;
    assert!(retried_payload.contains("\"sum_in_kop\":4000"));
    assert_eq!(
        retried_z_no,
        Some(s.z_no),
        "the retry carries the same Z number"
    );

    assert!(!matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved { .. }
    ));
    assert_eq!(
        audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED").await.len(),
        1
    );
    prro::db::invariant_scan::assert_clean(pool).await;
}

#[tokio::test]
async fn boot_recovers_a_register_stuck_on_a_refused_z() {
    let s = stuck("Z_REPORT").await;
    assert_recovered(&s, "Z_REPORT", "REQUIRES_MANUAL_RECONCILIATION").await;
}

#[tokio::test]
async fn boot_recovers_a_register_stuck_on_a_refused_shift_close() {
    let s = stuck("SHIFT_CLOSE").await;
    assert_recovered(&s, "SHIFT_CLOSE", "REQUIRES_MANUAL_RECONCILIATION").await;
}

/// The crash window between the refusal's commit and the inline reopen: the shift rests
/// `CLOSING` with nothing pending and no escalation.  The orphan branch (e2) would
/// quarantine it although the tax service still holds it open; boot reopens it instead.
#[tokio::test]
async fn crash_between_refusal_and_reopen_is_reopened_at_boot() {
    let s = refused("Z_REPORT", -16).await;
    let pool = s.app.db();
    exec(
        pool,
        "UPDATE shifts SET state = 'CLOSING' WHERE fiscal_number = ? AND state = 'OPENED'",
    )
    .await;
    exec(
        pool,
        "UPDATE node_state SET shift_state = 'CLOSING' WHERE fiscal_number = ?",
    )
    .await;
    exec(
        pool,
        "DELETE FROM audit_log WHERE event_type = 'INLINE_Z_REFUSED_SHIFT_REOPENED' \
         AND ? IS NOT NULL",
    )
    .await;
    // Before the reopen the counter still stood at N+1.
    exec(
        pool,
        "UPDATE node_state SET next_z_report_number = next_z_report_number + 1 \
         WHERE fiscal_number = ?",
    )
    .await;
    assert_recovered(&s, "Z_REPORT", "CLOSING").await;
}

// ── item 3: the Z number given back, and its guard ────────────────────────────

/// Two refusals in a row, then success: every refused document and the accepted Z carry
/// the same N.
#[tokio::test]
async fn two_refusals_in_a_row_then_success_keep_the_number() {
    let s = refused("Z_REPORT", -16).await;
    let pool = s.app.db();
    s.dps.refuse_next(-10);
    let again = drive(&s.app, &*s.wp, "Z_REPORT", "z-1b").await;
    assert_eq!(
        (again.status, again.code.as_str()),
        (422, "FISCAL_REJECTED")
    );
    assert_eq!(doc_at(pool, s.lnd + 1).await.0, Some(s.z_no));
    assert_eq!(node(pool).await.4, s.z_no);
    let retried = drive(&s.app, &*s.wp, "Z_REPORT", "z-2").await;
    assert_eq!((retried.status, retried.code.as_str()), (200, "ACK"));
    let zs: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT state, z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND lnd >= ? ORDER BY lnd",
    )
    .bind(FN)
    .bind(s.lnd)
    .fetch_all(pool)
    .await
    .unwrap();
    let n = Some(s.z_no);
    assert_eq!(
        zs,
        vec![
            ("REJECTED".to_string(), n),
            ("REJECTED".to_string(), n),
            ("ACK".to_string(), n)
        ]
    );
    assert_eq!(node(pool).await.4, s.z_no + 1);
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The guard, inline: the counter moved past N+1 before the reopen read it — nothing is
/// given back (`z_number_given_back: false`), the retry takes the counter's number.
#[tokio::test]
async fn reopen_gives_nothing_back_when_the_counter_is_not_n_plus_1() {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db();
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    sqlx::query(
        "CREATE TRIGGER test_counter_moved AFTER UPDATE OF state ON fiscal_documents \
         WHEN NEW.state = 'REJECTED' AND NEW.doc_type = 'Z_REPORT' \
         BEGIN UPDATE node_state SET next_z_report_number = next_z_report_number + 5 \
           WHERE fiscal_number = NEW.fiscal_number; END",
    )
    .execute(pool)
    .await
    .unwrap();
    dps.refuse_next(-16);
    let answer = drive(&app, &*wp, "Z_REPORT", "z-1").await;
    sqlx::query("DROP TRIGGER test_counter_moved")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (422, "FISCAL_REJECTED")
    );
    assert_eq!(node(pool).await.0, "OPENED");
    assert_eq!(doc_at(pool, 2).await.0, Some(1));
    assert_eq!(node(pool).await.4, 7, "the counter is left where it was");
    let reopened = audit(pool, "INLINE_Z_REFUSED_SHIFT_REOPENED").await;
    assert!(reopened[0].1.contains("\"z_number_given_back\":false"));
    let retried = drive(&app, &*wp, "Z_REPORT", "z-2").await;
    assert_eq!((retried.status, retried.code.as_str()), (200, "ACK"));
    assert_eq!(doc_at(pool, 3).await.0, Some(7));
}

/// The guard, at boot: a stuck register whose counter is not N+1 (here N+2) is reopened
/// without a give-back; the retry takes the counter's number.
#[tokio::test]
async fn boot_gives_nothing_back_when_the_counter_is_not_n_plus_1() {
    let s = stuck("Z_REPORT").await;
    let pool = s.app.db();
    exec(
        pool,
        "UPDATE node_state SET next_z_report_number = next_z_report_number + 1 \
         WHERE fiscal_number = ?",
    )
    .await;
    assert!(matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved {
            orphans_resolved: 1
        }
    ));
    assert_eq!(node(pool).await.0, "OPENED");
    assert_eq!(node(pool).await.4, s.z_no + 2);
    let recovered = audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED").await;
    assert!(recovered[0].1.contains("\"z_number_given_back\":false"));
    let retried = drive(&s.app, &*s.wp, "Z_REPORT", "z-2").await;
    assert_eq!((retried.status, retried.code.as_str()), (200, "ACK"));
    assert_eq!(doc_at(pool, s.lnd + 1).await.0, Some(s.z_no + 2));
}

/// The guard, at boot: a refused document without a Z number gives nothing back.
#[tokio::test]
async fn boot_gives_nothing_back_when_the_refused_document_has_no_number() {
    let s = stuck("Z_REPORT").await;
    let pool = s.app.db();
    sqlx::query(
        "UPDATE fiscal_documents SET z_report_number = NULL WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(s.lnd)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved {
            orphans_resolved: 1
        }
    ));
    assert_eq!(node(pool).await.0, "OPENED");
    assert_eq!(node(pool).await.4, s.z_no + 1);
    let recovered = audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED").await;
    assert!(recovered[0].1.contains("\"z_number_given_back\":false"));
}

/// A `CLOSING` orphan whose newest document is NOT a refused Z (here the Z was cancelled) keeps the
/// orphan branch exactly as before. (A Z aborted before the wire is undone too:
/// `shift_document_never_issued.rs`.)
#[tokio::test]
async fn closing_orphan_without_a_refused_z_is_quarantined_as_before() {
    let s = refused("Z_REPORT", -16).await;
    let pool = s.app.db();
    exec(
        pool,
        "UPDATE shifts SET state = 'CLOSING' WHERE fiscal_number = ? AND state = 'OPENED'",
    )
    .await;
    exec(
        pool,
        "UPDATE node_state SET shift_state = 'CLOSING' WHERE fiscal_number = ?",
    )
    .await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'CANCELLED' WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(s.lnd)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        boot(pool).await,
        BranchOutcome::OrphanShiftResolved {
            orphans_resolved: 1
        }
    ));
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "ERROR");
    assert_eq!(node(pool).await.0, "CLOSED");
    assert_eq!(audit(pool, "SHIFT_BOOT_ORPHAN_ERROR").await.len(), 1);
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED")
        .await
        .is_empty());
}

/// Boot leaves `s` exactly as before the fix: manual reconciliation preserved.
async fn assert_preserved(s: &Refused) {
    let pool = s.app.db();
    let outcome = boot(pool).await;
    assert!(
        matches!(outcome, BranchOutcome::PreservedManualRecon),
        "expected the manual-reconciliation state preserved, got {outcome:?}"
    );
    assert_eq!(node(pool).await.0, "REQUIRES_MANUAL_RECONCILIATION");
    assert!(audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED")
        .await
        .is_empty());
    assert_eq!(
        audit(pool, "NODE_STATE_BOOT_MANUAL_RECON_PRESERVED")
            .await
            .len(),
        1
    );
}

/// One stuck register with exactly ONE recovery condition broken by `sql` (bound: FN).
async fn preserved_when(sql: &str) {
    let s = stuck("Z_REPORT").await;
    exec(s.app.db(), sql).await;
    assert_preserved(&s).await;
}

/// `sql` (bound: FN) changes something of the register that is NOT part of the undo's condition
/// (`transition::undo_refused_shift_document` — the ONE condition the write path is judged by
/// too): the refused Z of the stuck register is undone all the same.
async fn undone_whatever(sql: &str) -> Refused {
    let s = stuck("Z_REPORT").await;
    let pool = s.app.db();
    exec(pool, sql).await;
    boot(pool).await;
    assert_eq!(node(pool).await.0, "OPENED");
    assert_eq!(shift_row_state(pool, &s.shift_id).await, "OPENED");
    assert_eq!(node(pool).await.4, s.z_no, "the Z number is given back");
    assert_eq!(
        audit(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED").await.len(),
        1
    );
    s
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The node's mode is not part of the condition (the name states the start's own old one): the
/// refusal is undone in any mode, and the mode — a stop included — stays as it was.
#[tokio::test]
async fn boot_preserves_refused_z_when_node_not_online() {
    for mode in ["OFFLINE", "STOP_MODE", "BLOCKED"] {
        let s = undone_whatever(&format!(
            "UPDATE node_state SET mode = '{mode}' WHERE fiscal_number = ?"
        ))
        .await;
        assert_eq!(node_mode(s.app.db()).await, mode, "the mode is not touched");
    }
}

#[tokio::test]
async fn boot_preserves_refused_z_when_shift_row_not_in_manual_recon() {
    preserved_when(
        "UPDATE shifts SET state = 'OPENED' WHERE fiscal_number = ? \
         AND state = 'REQUIRES_MANUAL_RECONCILIATION'",
    )
    .await;
}

/// "A shift whose last document is not that Z": a later document of the shift (here
/// its SHIFT_OPEN moved past the Z).
#[tokio::test]
async fn boot_preserves_refused_z_when_it_is_not_the_newest_document() {
    preserved_when(
        "UPDATE fiscal_documents SET lnd = 1000 WHERE fiscal_number = ? \
         AND doc_type = 'SHIFT_OPEN' AND lnd = 3",
    )
    .await;
}

#[tokio::test]
async fn boot_preserves_refused_z_when_newest_document_is_not_a_z_or_close() {
    preserved_when(
        "UPDATE fiscal_documents SET doc_type = 'SELL' WHERE fiscal_number = ? \
         AND state = 'REJECTED'",
    )
    .await;
}

#[tokio::test]
async fn boot_preserves_refused_z_when_z_is_not_rejected() {
    preserved_when(
        "UPDATE fiscal_documents SET state = 'CANCELLED' WHERE fiscal_number = ? \
         AND state = 'REJECTED'",
    )
    .await;
}

#[tokio::test]
async fn boot_preserves_refused_z_when_z_has_server_number() {
    preserved_when(
        "UPDATE fiscal_documents SET server_fiscal_no = 'DPS-SFN-X' WHERE fiscal_number = ? \
         AND state = 'REJECTED'",
    )
    .await;
}

/// "A drain reject": the escalation is the offline drain's, not the inline reject arm's.
#[tokio::test]
async fn boot_preserves_refused_z_when_escalation_is_a_drain_reject() {
    preserved_when(
        "UPDATE audit_log SET event_type = 'OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL' \
         WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' AND ? IS NOT NULL",
    )
    .await;
}

#[tokio::test]
async fn boot_preserves_refused_z_when_escalation_names_another_document() {
    preserved_when(
        "UPDATE audit_log SET event_payload_json = json_set(event_payload_json, \
         '$.document_id', 'ffffffffffffffffffffffffffffffff') \
         WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' AND ? IS NOT NULL",
    )
    .await;
}

/// A refused SHIFT_OPEN escalates from OPENING (edge 4) — never recovered here.
#[tokio::test]
async fn boot_preserves_refused_z_when_escalation_is_not_from_closing() {
    preserved_when(
        "UPDATE audit_log SET event_payload_json = json_set(event_payload_json, \
         '$.current_shift_state', 'OPENING') \
         WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' AND ? IS NOT NULL",
    )
    .await;
}

/// Another document of the register, in flight or undecided, is another matter (the name states the
/// start's own old condition): the refusal of the Z is undone beside it.
#[tokio::test]
async fn boot_preserves_refused_z_when_a_document_is_in_flight() {
    for state in ["SENDING", "REQUIRES_MANUAL_RECONCILIATION"] {
        undone_whatever(&format!(
            "UPDATE fiscal_documents SET state = '{state}' WHERE fiscal_number = ? \
             AND doc_type = 'SELL'"
        ))
        .await;
    }
}

const LIVE_SESSION: &str =
    "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
     VALUES (x'0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F', ?, 'OPEN', '2026-12-13T00:00:00Z')";

/// What the start's old condition "no live offline session" protected, expressed for the
/// document itself: a Z that is a DOCUMENT OF an offline session was issued here before the tax
/// service saw it — its refusal is the drain's, never undone here. A live session beside an
/// online Z is not that: undone.
#[tokio::test]
async fn boot_preserves_refused_z_when_an_offline_session_is_live() {
    undone_whatever(LIVE_SESSION).await;

    let s = stuck("Z_REPORT").await;
    let pool = s.app.db();
    exec(pool, LIVE_SESSION).await;
    exec(
        pool,
        "UPDATE fiscal_documents SET offline_session_id = x'0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F0F' \
         WHERE fiscal_number = ? AND state = 'REJECTED'",
    )
    .await;
    assert_preserved(&s).await;
}

/// The LATEST escalation decides: a shift released since the refusal and escalated again for
/// another cause waits for that cause, whatever the older row says.
#[tokio::test]
async fn boot_preserves_a_refused_z_escalated_again_for_another_cause() {
    let s = stuck("Z_REPORT").await;
    let pool = s.app.db();
    exec(
        pool,
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         SELECT entity_type, entity_id, 'CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL', \
           severity, json_set(event_payload_json, '$.current_shift_state', 'OPENED') \
         FROM audit_log WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL' \
           AND ? IS NOT NULL",
    )
    .await;
    assert_preserved(&s).await;
}

// ── one definition: the write path and the start ──────────────────────────────

/// `(projected shift state, a current shift, the shift row, the next Z number)`.
async fn shift_as_it_is(pool: &SqlitePool, shift_id: &[u8]) -> (String, bool, String, i64) {
    let (state, current, _, _, z_next) = node(pool).await;
    (
        state,
        current.is_some(),
        shift_row_state(pool, shift_id).await,
        z_next,
    )
}

/// A register with a refused `doc` (`SHIFT_OPEN` / `Z_REPORT` / `SHIFT_CLOSE`), the shift as the
/// write path left it. `beside` (bound: FN) runs before the refused command; `on_refusal` is a
/// change of the refused document in the refusal's own transaction (SET clause; empty = none).
/// `undo_fails`: the write path's undo is rolled back and so is its escalation — the ledger of a
/// process that died right after the refusal.
async fn refused_ledger(
    doc: &str,
    beside: &str,
    on_refusal: &str,
    undo_fails: bool,
) -> (App, Vec<u8>) {
    let (app, dps, wp) = fresh_harness().await;
    let pool = app.db().clone();
    assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "h-open").await.status, 200);
    sell(&app, &*wp, "h-sell", 1500).await;
    assert_eq!(drive(&app, &*wp, "Z_REPORT", "h-z").await.status, 200);
    if doc != "SHIFT_OPEN" {
        assert_eq!(drive(&app, &*wp, "SHIFT_OPEN", "open").await.status, 200);
    }
    if !beside.is_empty() {
        exec(&pool, beside).await;
    }
    if !on_refusal.is_empty() {
        sqlx::query(&format!(
            "CREATE TRIGGER test_refusal AFTER UPDATE OF state ON fiscal_documents \
             WHEN NEW.state = 'REJECTED' BEGIN UPDATE fiscal_documents SET {on_refusal} \
               WHERE document_id = NEW.document_id; END"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    if undo_fails {
        sqlx::query(
            "CREATE TRIGGER test_died BEFORE INSERT ON audit_log WHEN NEW.event_type IN \
             ('INLINE_Z_REFUSED_SHIFT_REOPENED', 'INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED', \
              'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL') \
             BEGIN SELECT RAISE(ABORT, 'test: the process died here'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    dps.refuse_next(-16);
    drive(&app, &*wp, doc, "refused").await;
    for trigger in ["test_refusal", "test_died"] {
        sqlx::query(&format!("DROP TRIGGER IF EXISTS {trigger}"))
            .execute(&pool)
            .await
            .unwrap();
    }
    let shift_id: Vec<u8> = sqlx::query_scalar(
        "SELECT shift_id FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(&pool)
    .await
    .unwrap();
    (app, shift_id)
}

/// The gate of "one question — one definition": for the same ledger the write path (at once) and
/// the start (after a process that died right after the refusal) leave the SAME shift state.
#[tokio::test]
async fn the_write_path_and_the_start_undo_a_refusal_to_the_same_shift_state() {
    let undecided = "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION' \
                     WHERE fiscal_number = ? AND doc_type = 'SELL'";
    let ruled_out = "UPDATE fiscal_documents SET state = 'REQUIRES_MANUAL_RECONCILIATION', \
                     chain_superseded_at = '2026-12-13T00:00:00Z' \
                     WHERE fiscal_number = ? AND doc_type = 'SELL'";
    for doc in ["Z_REPORT", "SHIFT_CLOSE", "SHIFT_OPEN"] {
        for (what, beside) in [
            ("nothing beside", ""),
            ("an undecided sale", undecided),
            ("a ruled-out sale", ruled_out),
            ("a live offline session", LIVE_SESSION),
        ] {
            let (app, shift) = refused_ledger(doc, beside, "", false).await;
            let at_once = shift_as_it_is(app.db(), &shift).await;
            let expected = if doc == "SHIFT_OPEN" {
                ("CLOSED".to_string(), false, "ERROR".to_string(), 2)
            } else {
                ("OPENED".to_string(), true, "OPENED".to_string(), 2)
            };
            assert_eq!(at_once, expected, "the write path: {doc}, {what}");

            let (app, shift) = refused_ledger(doc, beside, "", true).await;
            let pool = app.db();
            let moving = if doc == "SHIFT_OPEN" {
                "OPENING"
            } else {
                "CLOSING"
            };
            assert_eq!(node(pool).await.0, moving, "died after the refusal: {doc}");
            boot(pool).await;
            assert_eq!(
                shift_as_it_is(pool, &shift).await,
                at_once,
                "the start: {doc}, {what}"
            );
            assert!(
                audit(pool, "SHIFT_BOOT_ORPHAN_ERROR").await.is_empty(),
                "{doc}, {what}"
            );
        }
    }
}

/// The other half of the gate: a document that is not a definite refusal without a number — the
/// tax service numbered it, or it is no longer `REJECTED` (aborted, cancelled, ruled out) — is
/// undone by NEITHER.
#[tokio::test]
async fn what_is_not_a_bare_refusal_is_undone_by_neither() {
    for on_refusal in [
        "server_fiscal_no = 'TEST-SFN'",
        "state = 'ABORTED'",
        "state = 'CANCELLED'",
        "state = 'REQUIRES_MANUAL_RECONCILIATION', chain_superseded_at = '2026-12-13T00:00:00Z'",
    ] {
        for doc in ["Z_REPORT", "SHIFT_OPEN"] {
            let (app, _) = refused_ledger(doc, "", on_refusal, false).await;
            let pool = app.db();
            assert_eq!(
                node(pool).await.0,
                "REQUIRES_MANUAL_RECONCILIATION",
                "the write path escalates: {doc}, {on_refusal}"
            );
            let (app, _) = refused_ledger(doc, "", on_refusal, true).await;
            boot(app.db()).await;
            for pool in [pool, app.db()] {
                for event in [
                    "INLINE_Z_REFUSED_SHIFT_REOPENED",
                    "INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED",
                    "SHIFT_BOOT_REFUSED_CLOSE_REOPENED",
                    "SHIFT_BOOT_REFUSED_OPEN_RECOVERED",
                ] {
                    assert!(
                        audit(pool, event).await.is_empty(),
                        "{doc}, {on_refusal}: {event}"
                    );
                }
            }
        }
    }
}
