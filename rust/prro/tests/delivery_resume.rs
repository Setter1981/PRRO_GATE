//! "Resume delivery" (bd `PRRO_GATE-frt`, operator decision 2026-12-21): after the operator's
//! `Accepted` ruling on the held document of an offline drain's stop, the register's shifts return
//! to the states they had before the stop, in one transaction, and the next drain tick carries on.
//!
//! * One shift — opened online, opened offline, closed offline: back to `OPENED`,
//!   `OPENED_LOCAL_PENDING_DRAIN`, `CLOSING_LOCAL_PENDING_DRAIN`; the drain delivers the rest and
//!   finalizes; nothing is sent twice; the oracle is clean.
//! * Two shifts (one detached), the refused document in either: every
//!   shift back, the drain finishes (this replaces the slice-3 characterisation that such a
//!   register stays stopped after the ruling).
//! * (An `Accepted` number the tax service does not confirm is refused at the ruling since part 2
//!   — `tests/accepted_ruling_checked.rs`.)
//! * Each refusal D2–D7 changes nothing but its Warning row; D1 after a lost answer writes nothing.
//! * The three entrances (the ruling's post-step, `prro admin resume-delivery` through the running
//!   service's control channel, the maintenance page) reach the one implementation; a second call
//!   has nothing to resume; one transaction across the shift boundary; the new seam's one
//!   production caller.
//!
//! Through the REAL ingress core (`handle_command`), the production binding and write path, the
//! real drain and rulings, over a stub tax service. Made-up registers and names. The
//! crafted-ledger tests say so: their state cannot be produced through the write path.

mod admin_ui_common;
mod common;
#[path = "common/not_found_escalation.rs"]
mod not_found_escalation;
mod operator_actions_common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use prro::admin::ResolveOutcome;
use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DocumentId, DriverId, ShiftId};
use prro::db::repositories::delivery_reservation::OperatorResolution;
use prro::db::repositories::shifts;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::operator_actions::{run_command, ActionRequest, ActionRunner};
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_sync::backlog_drain::DrainSummary;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::delivery_resume::{
    self, DeliveryResumeOutcome, ResumeError, ResumeRefused,
};
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::SystemClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use serde_json::Value;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;
use not_found_escalation::escalate_not_found;

/// An invented register number.
const FN: &str = "4000005441";
const CASHIER_A: &str = "cashier-a";
const CASHIER_B: &str = "cashier-b";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const HALTED: &str = "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL";
const RESUMED: &str = "DELIVERY_RESUMED_AFTER_STOP";
const REFUSED: &str = "DELIVERY_RESUME_REFUSED";
const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";
const CLPD: &str = "CLOSING_LOCAL_PENDING_DRAIN";
const OLPD: &str = "OPENED_LOCAL_PENDING_DRAIN";

// ─── the tax service: accepts every document, unless told otherwise ──────────

/// Accepts every send: an offline document keeps the offline number it was issued with, an online
/// one gets a fresh number; `lastChk` answers the last one accepted. Two faults on demand: the
/// send with a given number (0-based, every send counted) is refused `-5`; or its answer is lost
/// after the tax service took it. It remembers every offline number sent, so a test can tell
/// nothing went out twice, and the numbers it refused.
struct TaxService {
    sends: AtomicUsize,
    last_id: Mutex<Option<String>>,
    reject_send: Mutex<Option<(usize, i32)>>,
    lose_answer: Mutex<Option<usize>>,
    offline_sent: Mutex<Vec<String>>,
    refused: Mutex<Vec<String>>,
}

impl TaxService {
    fn new() -> Arc<Self> {
        Arc::new(TaxService {
            sends: AtomicUsize::new(0),
            last_id: Mutex::new(None),
            reject_send: Mutex::new(None),
            lose_answer: Mutex::new(None),
            offline_sent: Mutex::new(Vec::new()),
            refused: Mutex::new(Vec::new()),
        })
    }
    fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
    /// Refuse (`-5`) the send `ahead` sends from now (0 = the next one).
    fn reject_send_in(&self, ahead: usize) {
        self.reject_send_with(ahead, -5);
    }
    /// The same with `code`.
    fn reject_send_with(&self, ahead: usize, code: i32) {
        *self.reject_send.lock().unwrap() = Some((self.sends() + ahead, code));
    }
    /// Take the send `ahead` sends from now, and lose its answer.
    fn lose_answer_in(&self, ahead: usize) {
        *self.lose_answer.lock().unwrap() = Some(self.sends() + ahead);
    }
    /// The offline number of the document refused last.
    fn refused_id(&self) -> String {
        self.refused
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the tax service refused a document")
    }
    /// The tax service holds `id` as its latest check after all: `lastChk` answers it.
    fn confirm(&self, id: &str) {
        *self.last_id.lock().unwrap() = Some(id.to_string());
    }
    /// No offline document went out twice.
    fn assert_nothing_sent_twice(&self) {
        let sent = self.offline_sent.lock().unwrap().clone();
        let distinct: HashSet<&String> = sent.iter().collect();
        assert_eq!(
            distinct.len(),
            sent.len(),
            "an offline document sent twice: {sent:?}"
        );
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
        let id = if envelope.id_offline.is_empty() {
            format!("DPS-SFN-{n}")
        } else {
            self.offline_sent
                .lock()
                .unwrap()
                .push(envelope.id_offline.clone());
            envelope.id_offline.clone()
        };
        let rejected = *self.reject_send.lock().unwrap();
        if let Some((_, code)) = rejected.filter(|(at, _)| *at == n) {
            self.refused.lock().unwrap().push(id);
            return Err(DpsError::Server {
                code,
                message: "stub: refused".into(),
            });
        }
        *self.last_id.lock().unwrap() = Some(id.clone());
        if *self.lose_answer.lock().unwrap() == Some(n) {
            return Err(DpsError::Transport(
                "stub: the answer was lost after the request left".into(),
            ));
        }
        Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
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
        match self.last_id.lock().unwrap().clone() {
            Some(id) => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: vec![0xDE; 64],
            }),
            None => Err(DpsError::Transport("stub: nothing accepted yet".into())),
        }
    }

    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("stub: ping".into()))
    }

    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }

    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("stub: no operator list".into()))
    }

    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("stub: no codes".into()))
    }
}

// ─── the gateway: FN with two cashiers ───────────────────────────────────────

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

/// HISTORY, without effect (`drain_stop_common::Seam`): one write path, the production one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seam {
    Closed,
    Open,
}

struct Gateway {
    app: App,
    wp: Arc<dyn WritePathEntry>,
    tax: Arc<TaxService>,
    registry: Arc<BindingsRegistry>,
    cfg: AppConfig,
    config_path: PathBuf,
    _dir: tempfile::TempDir,
}

async fn gateway(_: Seam) -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir
        .path()
        .join("delivery_resume.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8446\"\n"
    );
    let config_path = dir.path().join("prro.toml");
    std::fs::write(&config_path, &toml_text).unwrap();
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    let app = App::boot(cfg.clone()).await.unwrap();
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
    for cashier in [CASHIER_A, CASHIER_B] {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: cashier.to_string(),
                fiscal_number: FN.into(),
                name: "Cashier".into(),
                key_path: format!("/tmp/k-{FN}-{cashier}.dat"),
                key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
            },
        )
        .await
        .expect("seed operator");
    }
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("bootstrap FN defaults");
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
    let tax = TaxService::new();
    let dps: Arc<dyn DpsChannel> = tax.clone();
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
            .await
            .expect("build_from_db"),
    );
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new(app.clone(), registry.clone()));
    Gateway {
        app,
        wp,
        tax,
        registry,
        cfg,
        config_path,
        _dir: dir,
    }
}

#[derive(Debug)]
struct Answer {
    status: u16,
    code: String,
    message: String,
}

impl Answer {
    fn status_and_code(&self) -> (u16, &str) {
        (self.status, self.code.as_str())
    }
}

const NO_GOODS: &str = r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#;
const CASH_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;

async fn drive(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) -> Answer {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{cashier}","department":null,"return_check_number":null,"payload":{payload}}}"#
    );
    let cmd: CanonicalCommand = serde_json::from_str(&body).expect("parse wire command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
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
        "TRACE {command} {idem} by {cashier} -> {} {} {}",
        answer.status, answer.code, answer.message
    );
    answer
}

/// Drive a document that must be issued offline (a fixture step).
async fn issue(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    let answer = drive(g, cashier, command, idem, payload).await;
    assert_eq!(
        answer.status_and_code(),
        (200, "OFFLINE_LOCAL_ACK"),
        "{command} {idem}: {answer:?}"
    );
}

/// Drive a document that must be accepted online (a fixture step).
async fn issue_online(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    let answer = drive(g, cashier, command, idem, payload).await;
    assert_eq!(
        answer.status_and_code(),
        (200, "ACK"),
        "{command} {idem}: {answer:?}"
    );
}

async fn go_offline(g: &Gateway, codes: usize) {
    prro::admin::go_offline(g.app.db(), FN, "the link is lost")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..codes).map(|i| format!("RESUME-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
}

fn fn_sign() -> CheckSignBlob {
    CheckSignBlob(vec![0xAB, 0xCD])
}

/// The return-online probe: the link is back, the register `GOING_ONLINE`.
async fn link_back(g: &Gateway) {
    let probe = return_online_probe::run_tick_for_fn(g.app.db(), &*g.tax, FN, &fn_sign()).await;
    assert!(probe.is_ok(), "{probe:?}");
    assert_eq!(
        node_mode(g.app.db()).await,
        "GOING_ONLINE",
        "fixture: link back"
    );
}

/// One drain tick, as the supervisor's drain runs it.
async fn drain_tick(g: &Gateway) -> Result<DrainSummary, String> {
    let ctx = det_signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let ran = g.app.drain_offline_backlog_with(FN, &view).await;
    eprintln!("TRACE drain tick: {ran:?}");
    ran.map_err(|e| format!("{e:?}"))
}

/// `(backlog_size_before, advanced_to_ack, finalized)` of one drain tick.
async fn tick(g: &Gateway) -> (usize, usize, bool) {
    let s = drain_tick(g).await.expect("a drain tick");
    (s.backlog_size_before(), s.advanced_to_ack(), s.finalized())
}

/// The drain's tick that meets the refused send: the register stops.
async fn stop(g: &Gateway) {
    let ran = drain_tick(g).await.expect("the drain tick");
    assert!(!ran.finalized());
    assert_eq!(
        node_mode(g.app.db()).await,
        "STOP_MODE",
        "fixture: the refusal stops the register"
    );
}

/// The reservation awaiting the operator's ruling.
async fn pending_reservation(pool: &SqlitePool) -> [u8; 16] {
    let rid: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .expect("a reservation awaits the ruling");
    rid.try_into().unwrap()
}

/// The operator's `Accepted` ruling with `number`, through `admin::resolve_operator_pending` (the
/// command line's and the page's core, with its post-steps).
async fn rule_accepted(g: &Gateway, number: &str) -> ResolveOutcome {
    let rid = pending_reservation(g.app.db()).await;
    let ruled = prro::admin::resolve_operator_pending(
        g.app.db(),
        FN,
        rid,
        OperatorResolution::Accepted {
            fiscal_number: number.into(),
        },
    )
    .await
    .expect("the Accepted ruling is carried out");
    eprintln!("TRACE ruled: {ruled:?}");
    ruled
}

/// The tax service holds the refused document after all (its `lastChk` shows it): the operator
/// rules `Accepted` with its number.
async fn rule_accepted_confirmed(g: &Gateway) -> ResolveOutcome {
    let id = g.tax.refused_id();
    g.tax.confirm(&id);
    rule_accepted(g, &id).await
}

/// The `Accepted` ruling as it stands when its post-step never ran (the service stopped between
/// the ruling's commit and its post-step): the ruling's own transaction only
/// (`operator_completion::complete_operator_resolution_as`, the core every ruling goes through).
async fn rule_accepted_without_the_post_step(g: &Gateway) {
    let id = g.tax.refused_id();
    g.tax.confirm(&id);
    let rid = pending_reservation(g.app.db()).await;
    with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            prro::services::reconciliation::operator_completion::complete_operator_resolution_as(
                tx,
                rid,
                OperatorResolution::Accepted { fiscal_number: id },
                None,
            )
            .await
            .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("the ruling's transaction");
    assert_eq!(
        node_mode(g.app.db()).await,
        "GOING_ONLINE",
        "fixture: ruled"
    );
}

async fn resume(g: &Gateway) -> Result<delivery_resume::Resumed, ResumeError> {
    let r = delivery_resume::resume_delivery(g.app.db(), FN, None, &SystemClock).await;
    eprintln!("TRACE resume: {r:?}");
    r
}

/// The refusal code of a refused resume.
fn refused_code(r: Result<delivery_resume::Resumed, ResumeError>) -> &'static str {
    match r {
        Err(ResumeError::Refused(refusal)) => refusal.code(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The ruling's post-step outcome: resumed (its shifts as `(shift id, detached, to)`).
fn resumed_by_the_ruling(ruled: &ResolveOutcome) -> &delivery_resume::Resumed {
    match &ruled.delivery_resume {
        Some(DeliveryResumeOutcome::Resumed(r)) => r,
        other => panic!("the ruling's post-step did not resume: {other:?}"),
    }
}

// ─── probes ──────────────────────────────────────────────────────────────────

fn shift_id(bytes: Vec<u8>) -> ShiftId {
    ShiftId::from_bytes(bytes.try_into().expect("16-byte shift id"))
}

fn hex(id: ShiftId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The projection: `(shift_state, current_shift_id)`.
async fn projection(pool: &SqlitePool) -> (String, Option<ShiftId>) {
    let (state, current): (String, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT shift_state, current_shift_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    (state, current.map(shift_id))
}

async fn current(pool: &SqlitePool) -> ShiftId {
    projection(pool).await.1.expect("a current shift")
}

async fn row_state(pool: &SqlitePool, id: ShiftId) -> String {
    sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
        .bind(id.as_bytes().to_vec())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every shift row of FN, oldest first: `(id, state)`.
async fn shift_rows(pool: &SqlitePool) -> Vec<(String, String)> {
    let rows: Vec<(Vec<u8>, String)> =
        sqlx::query_as("SELECT shift_id, state FROM shifts WHERE fiscal_number = ? ORDER BY rowid")
            .bind(FN)
            .fetch_all(pool)
            .await
            .unwrap();
    rows.into_iter()
        .map(|(id, state)| (hex(shift_id(id)), state))
        .collect()
}

/// The register's detached shifts (`shifts::detached_for_fn_tx`), oldest first.
async fn detached(pool: &SqlitePool) -> Vec<ShiftId> {
    with_immediate(pool, |tx| {
        Box::pin(async move {
            Ok::<_, anyhow::Error>(
                shifts::detached_for_fn_tx(tx, FN)
                    .await?
                    .into_iter()
                    .map(|r| r.shift_id)
                    .collect(),
            )
        })
    })
    .await
    .unwrap()
}

/// The document of request `idem`.
async fn document_id(pool: &SqlitePool, idem: &str) -> DocumentId {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT fd.document_id FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    DocumentId::from_bytes(id.try_into().expect("16-byte document id"))
}

/// The state of the document of request `idem`.
async fn doc_state(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT fd.state FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `type:state` of every document of FN, by lnd.
async fn docs(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(t, s)| format!("{t}:{s}"))
    .collect()
}

async fn session_states(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY rowid")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// `(entity_id, payload)` of every row of `event`, oldest first.
async fn audit_rows(pool: &SqlitePool, event: &str) -> Vec<(String, Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT entity_id, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(entity, payload)| (entity, serde_json::from_str(&payload).unwrap()))
        .collect()
}

/// `(entity_type, entity_id, severity, actor)` of every row of `event`, oldest first.
async fn audit_heads(
    pool: &SqlitePool,
    event: &str,
) -> Vec<(String, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT entity_type, entity_id, severity, actor FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn audit_total(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Everything but the shifts a resume may not change: the node (mode, current shift, chain
/// seed, next lnd, reservation pointer), the documents, the reservations, the sessions, the codes.
async fn ledger_but_shifts(pool: &SqlitePool) -> String {
    #[allow(clippy::type_complexity)]
    let node: (
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        i64,
        Option<Vec<u8>>,
    ) = sqlx::query_as(
        "SELECT mode, current_shift_id, last_known_unsigned_xml_sha256, next_lnd, \
                active_delivery_reservation_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    #[allow(clippy::type_complexity)]
    let docs: Vec<(i64, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT lnd, doc_type, state, server_fiscal_no, chain_superseded_at \
         FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    let reservations: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT state, apply_state FROM delivery_reservation WHERE fiscal_number = ? \
         ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    let consumed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    format!(
        "{node:?} {docs:?} {reservations:?} {:?} {consumed}",
        session_states(pool).await
    )
}

/// The whole ledger a refusal may not change: [`ledger_but_shifts`], the shift rows and the
/// projection's shift state.
async fn ledger(pool: &SqlitePool) -> String {
    format!(
        "{} {:?} {:?}",
        ledger_but_shifts(pool).await,
        shift_rows(pool).await,
        projection(pool).await.0
    )
}

/// A refusal of `code`: one Warning row with it, and nothing else changed.
async fn assert_refused_changing_nothing(
    g: &Gateway,
    refused: Result<delivery_resume::Resumed, ResumeError>,
    code: &str,
    ledger_before: &str,
    audit_before: i64,
) {
    assert_eq!(refused_code(refused), code);
    let pool = g.app.db();
    assert_eq!(ledger(pool).await, ledger_before, "{code}: nothing changed");
    assert_eq!(audit_total(pool).await, audit_before + 1, "{code}: one row");
    let newest: String =
        sqlx::query_scalar("SELECT event_type FROM audit_log ORDER BY audit_id DESC LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(newest, REFUSED, "{code}: the one row is the refusal");
    let rows = audit_rows(pool, REFUSED).await;
    let last = rows.last().expect("the refusal row");
    assert_eq!(last.0, FN);
    assert_eq!(last.1["code"], code, "{}", last.1);
    assert!(
        last.1["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{}",
        last.1
    );
    let heads = audit_heads(pool, REFUSED).await;
    assert_eq!(heads.last().unwrap().0, "node_state");
    assert_eq!(heads.last().unwrap().2, "WARNING");
}

// ─── fixtures ────────────────────────────────────────────────────────────────

/// A shift opened ONLINE (with an online sale), the link lost, three offline sales; the link
/// back, and the drain's send of the SECOND offline sale is refused `-5`: the register stops, the
/// shift in manual reconciliation (edge 15). Returns the shift.
async fn stopped_online_shift(g: &Gateway) -> ShiftId {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    issue_online(g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    go_offline(g, 10).await;
    for i in 1..=3 {
        issue(
            g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
    }
    link_back(g).await;
    g.tax.reject_send_in(2); // the BEGIN, the first sale, the second ← refused
    stop(g).await;
    assert_eq!(row_state(pool, shift).await, RMR, "fixture: the stop");
    shift
}

/// Day one offline: cashier A opens shift 1, sells for cash, closes it with an offline Z; cashier
/// B opens shift 2 beside it (the detaching open, the test-only seam) and sells for cash. Returns
/// (shift 1, shift 2): shift 1 detached (`CLOSING_LOCAL_PENDING_DRAIN`), shift 2 current
/// (`OPENED_LOCAL_PENDING_DRAIN`). Six offline documents: BEGIN, open, sale, Z, open, sale.
async fn two_shifts(g: &Gateway) -> (ShiftId, ShiftId) {
    let pool = g.app.db();
    go_offline(g, 16).await;
    issue(g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue(g, CASHIER_A, "SELL", "a-sell-1", CASH_SALE).await;
    issue(g, CASHIER_A, "Z_REPORT", "a-z-1", NO_GOODS).await;
    issue(g, CASHIER_B, "SHIFT_OPEN", "b-open-2", NO_GOODS).await;
    let second = current(pool).await;
    issue(g, CASHIER_B, "SELL", "b-sell-2", CASH_SALE).await;
    assert_eq!(
        detached(pool).await,
        vec![first],
        "fixture: shift 1 detached"
    );
    (first, second)
}

/// [`two_shifts`], the link back, and the drain's send `reject_at` (2 = shift 1's sale, 5 = shift
/// 2's sale) refused `-5`: the register stops with both shifts in manual reconciliation.
async fn stopped_across_shifts(g: &Gateway, reject_at: usize) -> (ShiftId, ShiftId) {
    let shifts = two_shifts(g).await;
    link_back(g).await;
    g.tax.reject_send_in(reject_at);
    stop(g).await;
    let pool = g.app.db();
    assert_eq!(row_state(pool, shifts.0).await, RMR, "fixture");
    assert_eq!(row_state(pool, shifts.1).await, RMR, "fixture");
    shifts
}

// ─── 1–3. one shift: back to its state before the stop ───────────────────────

/// Case 1. One shift opened ONLINE before the outage; the drain's send of the second of three offline
/// sales is definitely refused: the register stops (edge 15, the stop recording `OPENED`). The
/// operator rules `Accepted` (the tax service's `lastChk` shows the document): the ruling's own
/// post-step resumes delivery — the shift `OPENED` again, row and projection, one Critical row on
/// the register naming it, no refusal row; the mode and the session are the ruling's
/// (`GOING_ONLINE`, `DRAINING`). The next drain tick confirms the held document by its replay (no
/// send), sends the third sale and the END, and finalizes: the session `CLOSED`, the register
/// `ONLINE`, the shift `OPENED`. Nothing was sent twice; the oracle is clean.
#[tokio::test]
async fn one_shift_opened_online_is_opened_again_and_the_drain_finishes() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    let halted = audit_rows(pool, HALTED).await;
    assert_eq!(halted.len(), 1);
    assert_eq!(
        halted[0].1["current_shift_state"], "OPENED",
        "{}",
        halted[0].1
    );

    let ruled = rule_accepted_confirmed(&g).await;
    let resumed = resumed_by_the_ruling(&ruled);
    assert_eq!(resumed.shifts.len(), 1, "{resumed:?}");
    assert_eq!(resumed.shifts[0].shift_id, hex(shift));
    assert!(!resumed.shifts[0].detached);
    assert_eq!(resumed.shifts[0].to, "OPENED");
    assert_eq!(
        resumed.documents_to_deliver, 2,
        "the held document and the third sale"
    );
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert_eq!(row_state(pool, shift).await, "OPENED");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENT");
    assert_eq!(doc_state(pool, "offline-sell-3").await, "OFFLINE_LOCAL_ACK");
    let heads = audit_heads(pool, RESUMED).await;
    assert_eq!(
        heads,
        vec![(
            "node_state".to_string(),
            FN.to_string(),
            "CRITICAL".to_string(),
            None
        )]
    );
    let row = &audit_rows(pool, RESUMED).await[0].1;
    assert_eq!(
        row["shifts"],
        serde_json::json!([{"shift_id": hex(shift), "detached": false, "to": "OPENED"}]),
        "{row}"
    );
    assert_eq!(row["documents_to_deliver"], 2, "{row}");
    assert!(row["offline_session_id"].as_str().is_some(), "{row}");
    assert!(audit_rows(pool, REFUSED).await.is_empty());

    let sends = g.tax.sends();
    assert_eq!(tick(&g).await, (2, 2, true), "the next tick finishes");
    assert_eq!(
        g.tax.sends(),
        sends + 2,
        "the third sale and the END are sent; the held document is confirmed by its replay"
    );
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert!(
        docs(pool).await.iter().all(|d| d.ends_with(":ACK")),
        "{:?}",
        docs(pool).await
    );
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Case 2. One shift opened OFFLINE in this session; the drain's send of its first sale is refused:
/// the stop records `OPENED_LOCAL_PENDING_DRAIN` (edge 6). After `Accepted` the shift is back in
/// `OPENED_LOCAL_PENDING_DRAIN`, and the drain's finalize opens it (edge 5).
#[tokio::test]
async fn one_shift_opened_offline_returns_to_pending_drain_and_the_finalize_opens_it() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    let shift = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(2); // the BEGIN, the open, the first sale ← refused
    stop(&g).await;
    assert_eq!(
        audit_rows(pool, HALTED).await[0].1["current_shift_state"],
        OLPD
    );

    let ruled = rule_accepted_confirmed(&g).await;
    let resumed = resumed_by_the_ruling(&ruled);
    assert_eq!(resumed.shifts[0].to, OLPD, "{resumed:?}");
    assert_eq!(projection(pool).await, (OLPD.to_string(), Some(shift)));

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the next tick finishes");
    assert_eq!(
        projection(pool).await,
        ("OPENED".to_string(), Some(shift)),
        "the finalize opens the shift: edge 5"
    );
    assert_eq!(row_state(pool, shift).await, "OPENED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// One shift opened offline in an EARLIER outage: that session delivered and closed (its finalize
/// opened the shift), then a second outage, whose drain's send of a sale is refused — the stop
/// records `OPENED` (edge 15). Its opening document belongs to an offline session, but not to the
/// one being delivered: after `Accepted` the shift is `OPENED` again and the drain finishes.
#[tokio::test]
async fn one_shift_opened_in_an_earlier_outage_is_opened_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    let shift = current(pool).await;
    link_back(&g).await;
    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "fixture: the first outage is delivered");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    prro::admin::go_offline(pool, FN, "the link is lost again")
        .await
        .expect("fixture: the second outage, on the codes the first one left");
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(1); // the second BEGIN, the first sale ← refused
    stop(&g).await;
    assert_eq!(
        audit_rows(pool, HALTED).await[0].1["current_shift_state"],
        "OPENED",
        "fixture"
    );

    let ruled = rule_accepted_confirmed(&g).await;
    match &ruled.delivery_resume {
        Some(DeliveryResumeOutcome::Resumed(r)) => {
            assert_eq!(r.shifts.len(), 1, "{r:?}");
            assert_eq!(r.shifts[0].to, "OPENED", "{r:?}");
        }
        other => panic!("a shift opened in an earlier outage is not resumed: {other:?}"),
    }
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the next tick finishes");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        session_states(pool).await,
        vec!["CLOSED".to_string(), "CLOSED".to_string()]
    );
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Case 3. One shift (opened online) closed OFFLINE: its Z in the backlog AFTER the refused sale. The
/// stop records `CLOSING_LOCAL_PENDING_DRAIN` (edge 14). After `Accepted` the shift is back in
/// `CLOSING_LOCAL_PENDING_DRAIN`, the drain delivers the Z, and the finalize closes it (edge 13).
#[tokio::test]
async fn one_shift_closed_offline_returns_to_closing_and_the_finalize_closes_it() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    assert_eq!(projection(pool).await, (CLPD.to_string(), Some(shift)));
    link_back(&g).await;
    g.tax.reject_send_in(1); // the BEGIN, the sale ← refused
    stop(&g).await;
    assert_eq!(
        audit_rows(pool, HALTED).await[0].1["current_shift_state"],
        CLPD
    );

    let ruled = rule_accepted_confirmed(&g).await;
    let resumed = resumed_by_the_ruling(&ruled);
    assert_eq!(resumed.shifts[0].to, CLPD, "{resumed:?}");
    assert_eq!(projection(pool).await, (CLPD.to_string(), Some(shift)));
    assert_eq!(doc_state(pool, "offline-z").await, "OFFLINE_LOCAL_ACK");

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the next tick finishes");
    assert_eq!(doc_state(pool, "offline-z").await, "ACK");
    assert_eq!(
        projection(pool).await,
        ("CLOSED".to_string(), Some(shift)),
        "the finalize closes the shift: edge 13"
    );
    assert_eq!(row_state(pool, shift).await, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

// ─── 4. two shifts: every shift back, whichever held the refused document ────

/// Case 4. Two shifts in one session (shift 1 detached, shift 2 current), the refused
/// document in shift 1 (`reject_at` 2) or in shift 2 (5). After `Accepted` every shift is back —
/// shift 2 (current) `OPENED_LOCAL_PENDING_DRAIN`, shift 1 (detached) `CLOSING_LOCAL_PENDING_
/// DRAIN`, in that order, both named in the one Critical row — and the drain finishes: shift 1
/// `CLOSED` by the finalize, shift 2 `OPENED`, the register `ONLINE`. Replaces the slice-3
/// characterisation that the register stayed stopped after the ruling.
async fn assert_both_shifts_return(reject_at: usize) {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    let (first, second) = stopped_across_shifts(&g, reject_at).await;

    let ruled = rule_accepted_confirmed(&g).await;
    assert_eq!(
        node_mode(pool).await,
        "GOING_ONLINE",
        "the node leaves the stop"
    );
    let resumed = resumed_by_the_ruling(&ruled);
    let returned: Vec<(String, bool, &str)> = resumed
        .shifts
        .iter()
        .map(|s| (s.shift_id.clone(), s.detached, s.to))
        .collect();
    assert_eq!(
        returned,
        vec![(hex(second), false, OLPD), (hex(first), true, CLPD)],
        "the current shift first, then the detached one (reject {reject_at})"
    );
    assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
    assert_eq!(row_state(pool, first).await, CLPD);
    assert_eq!(detached(pool).await, vec![first], "still detached");
    let row = &audit_rows(pool, RESUMED).await[0].1;
    assert_eq!(row["shifts"].as_array().map(Vec::len), Some(2), "{row}");

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the next tick finishes (reject {reject_at})");
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    assert!(detached(pool).await.is_empty());
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

#[tokio::test]
async fn two_shifts_return_when_the_refused_document_is_the_detached_shifts() {
    assert_both_shifts_return(2).await;
}

#[tokio::test]
async fn two_shifts_return_when_the_refused_document_is_the_current_shifts() {
    assert_both_shifts_return(5).await;
}

// ─── 6. the refusals ─────────────────────────────────────────────────────────

/// D1: a lost answer in the drain holds the document (`STOP_MODE`) but never escalates the shift.
/// The operator's `Accepted` ruling: its post-step has nothing to resume and writes NOTHING (no
/// row of either event; `delivery_resume` is `None`), and the drain completes as it always did.
#[tokio::test]
async fn d1_after_a_lost_answer_the_rulings_post_step_writes_nothing() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.lose_answer_in(1); // the BEGIN, the first sale ← taken, its answer lost
    stop(&g).await;
    assert_eq!(
        row_state(pool, shift).await,
        "OPENED",
        "fixture: no escalation"
    );
    let taken = g.tax.last_id.lock().unwrap().clone().expect("taken");

    let ruled = rule_accepted(&g, &taken).await;
    assert!(
        ruled.delivery_resume.is_none(),
        "{:?}",
        ruled.delivery_resume
    );
    assert!(audit_rows(pool, RESUMED).await.is_empty());
    assert!(
        audit_rows(pool, REFUSED).await.is_empty(),
        "D1 writes nothing"
    );

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized);
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(row_state(pool, shift).await, "OPENED");
}

/// D2: a shift in manual reconciliation on a register with no offline session being drained —
/// a stop made by another path — is not this operation's: refused `NOT_A_DRAIN_STOP`, nothing
/// changed but the Warning row. Two registers: ONLINE with no offline session (the online
/// advance's chain-seed check, the convergence), and OFFLINE with its session still `OPEN` (the
/// start's orphan sweep SW-2). CRAFTED ledgers (the shift's row and projection set to manual
/// reconciliation by hand, as `escalate_fn_to_manual_recon` leaves them for such a caller): this
/// stub tax service cannot make those paths escalate (a DEFINITE refusal of an online shift
/// document reopens or quarantines its shift instead, operator decision 2026-12-13).
#[tokio::test]
async fn d2_a_shift_stopped_by_another_path_is_not_resumed() {
    for offline in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        let shift = current(pool).await;
        if offline {
            go_offline(&g, 10).await;
            issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        }
        sqlx::query(
            "UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION' WHERE shift_id = ?",
        )
        .bind(shift.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE node_state SET shift_state = 'REQUIRES_MANUAL_RECONCILIATION' \
             WHERE fiscal_number = ?",
        )
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        let sessions = session_states(pool).await;
        if offline {
            assert_eq!(
                sessions,
                vec!["OPEN".to_string()],
                "fixture: the session open"
            );
        } else {
            assert!(sessions.is_empty(), "fixture: no offline session");
        }
        let before = ledger(pool).await;
        let audits = audit_total(pool).await;

        let refused = resume(&g).await;
        assert_refused_changing_nothing(
            &g,
            refused,
            "DELIVERY_RESUME_NOT_A_DRAIN_STOP",
            &before,
            audits,
        )
        .await;
    }
}

/// D3: right after the drain's stop, before the ruling — the node `STOP_MODE`: refused
/// `NODE_MODE`, nothing changed but the Warning row.
#[tokio::test]
async fn d3_a_stopped_register_before_the_ruling_is_not_resumed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g).await;
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let refused = resume(&g).await;
    assert_refused_changing_nothing(&g, refused, "DELIVERY_RESUME_NODE_MODE", &before, audits)
        .await;
}

/// D4: a reservation still awaits the ruling while the node is `GOING_ONLINE`. CRAFTED ledger (the
/// mode set by hand): through the operator's actions the node leaves the stop only by the ruling
/// itself (`reset-stop-mode` refuses while a ruling is pending). Refused `DELIVERY_PENDING`.
#[tokio::test]
async fn d4_a_reservation_awaiting_the_ruling_is_not_resumed_over() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g).await;
    sqlx::query("UPDATE node_state SET mode = 'GOING_ONLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let refused = resume(&g).await;
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_DELIVERY_PENDING",
        &before,
        audits,
    )
    .await;
}

/// D5: the held document ruled `NotAcceptedOffline` (the rollback path: it rests in manual
/// reconciliation with `chain_superseded_at`, the later offline sale `CANCELLED`) — the drain
/// passes over both, so the ruling's post-step returns the shift, and nothing is left to resume.
/// (The name is from when a ruled-out document stopped the resume; tests are not renamed.)
#[tokio::test]
async fn d5_a_document_ruled_not_accepted_offline_is_not_resumed_over() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g).await;
    let rid = pending_reservation(pool).await;
    let ruled = prro::admin::resolve_operator_pending(
        pool,
        FN,
        rid,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the NotAcceptedOffline ruling");
    let resumed = resumed_by_the_ruling(&ruled);
    assert_eq!(resumed.shifts.len(), 1);
    assert_eq!(resumed.shifts[0].to, "OPENED");
    assert_eq!(resumed.documents_to_deliver, 0, "the tail is cancelled");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "ruled");
    assert_eq!(projection(pool).await.0, "OPENED", "the shift is back");
    assert_eq!(doc_state(pool, "offline-sell-2").await, RMR);
    assert_eq!(doc_state(pool, "offline-sell-3").await, "CANCELLED");
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let refused = resume(&g).await;
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_NOTHING_TO_RESUME",
        &before,
        audits,
    )
    .await;
}

/// D5 for a document nobody ruled out: the held sale was ruled `Accepted` and delivery resumed,
/// but the drain found that the tax service showed no check of the register at all, and the sale
/// went to manual reconciliation (no `chain_superseded_at`: the chain still runs through it), the
/// register stopped. CRAFTED step: an earlier version's drain did that; this version makes such a
/// sale wait, but meets the ledgers of the earlier ones. The operator lifts the stop
/// (`reset-stop-mode`), the next sale is refused and escalates the shift, and is ruled `Accepted`;
/// no ruling is pending. The resume — the drain would carry on over a sale the tax service may not
/// have — is refused `DOCUMENT_NOT_DELIVERABLE`, naming that sale as NOT ruled out; the shift stays
/// in manual reconciliation; nothing changed but the Warning row.
#[tokio::test]
async fn d5_a_sale_the_tax_service_does_not_show_is_not_resumed_over() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    let ruled = rule_accepted_confirmed(&g).await;
    assert_eq!(resumed_by_the_ruling(&ruled).shifts[0].to, "OPENED");
    escalate_not_found(pool, document_id(pool, "offline-sell-2").await, FN).await;
    assert_eq!(doc_state(pool, "offline-sell-2").await, RMR, "fixture");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: stopped again");
    prro::admin::reset_stop_mode(pool, FN, "the tax service was checked by hand")
        .await
        .expect("fixture: no ruling is pending");
    g.tax.reject_send_in(0); // the third sale
    stop(&g).await;
    rule_accepted_confirmed(&g).await;
    assert_eq!(doc_state(pool, "offline-sell-2").await, RMR, "fixture");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
    assert_eq!(
        projection(pool).await,
        (RMR.to_string(), Some(shift)),
        "fixture: the shift escalated again"
    );
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let refused = resume(&g).await;
    match &refused {
        Err(ResumeError::Refused(ResumeRefused::DocumentNotDeliverable {
            doc_type,
            state,
            ruled_out,
            ..
        })) => {
            assert_eq!(
                (doc_type.as_str(), state.as_str(), *ruled_out),
                ("SELL", RMR, false)
            );
        }
        other => panic!("resumed over a sale the tax service does not show: {other:?}"),
    }
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE",
        &before,
        audits,
    )
    .await;
}

/// D5 lets a never-issued `ABORTED` document of the session pass — the drain passes over it. Made
/// through the real path: an offline sale whose tax group (99) the register's table does not know
/// passes the ingress ("a group the table does not know is not this guard's business — the
/// signer reports it"), is bound to the session and takes its code at sign, then the signer's
/// tax-summary defect aborts it (`SIGN_DETERMINISTIC_DEFECT_ABORTED`). The drain's refusal of
/// another sale stops the register; after `Accepted` the shift is back and the drain finishes
/// over the aborted row, which stays as it is.
#[tokio::test]
async fn d5_an_aborted_document_of_the_session_does_not_stop_the_resume() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    let unknown_group = CASH_SALE.replace("\"tax_group_1\":1", "\"tax_group_1\":99");
    let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-bad", &unknown_group).await;
    assert_ne!(
        refused.status, 200,
        "fixture: the signer refuses it: {refused:?}"
    );
    issue(&g, CASHIER_A, "SELL", "offline-sell-3", CASH_SALE).await;
    assert_eq!(
        doc_state(pool, "offline-sell-bad").await,
        "ABORTED",
        "fixture"
    );
    let bound: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = 'offline-sell-bad' AND fd.offline_session_id IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        bound, 1,
        "fixture: the aborted sale is a document of the session"
    );
    link_back(&g).await;
    g.tax.reject_send_in(1); // the BEGIN, the first sale ← refused (the aborted one is never sent)
    stop(&g).await;

    let ruled = rule_accepted_confirmed(&g).await;
    let resumed = resumed_by_the_ruling(&ruled);
    assert_eq!(resumed.shifts[0].to, "OPENED", "{resumed:?}");
    assert_eq!(
        resumed.documents_to_deliver, 2,
        "the held sale and the third; not the aborted one"
    );
    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the drain finishes over the aborted row");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert_eq!(doc_state(pool, "offline-sell-bad").await, "ABORTED");
    assert_eq!(doc_state(pool, "offline-sell-3").await, "ACK");
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// D5 for the session's END: every content document delivered, then the END — an online
/// issuance, its row bound to no session — answered with a refusal the register cannot act on
/// (`-6`); the drain escalates the register over it (`session_end_not_sent`), and a person rules it
/// not accepted. No resume over it, the ruling's own nor an explicit one: refused
/// `DOCUMENT_NOT_DELIVERABLE`, naming it; nothing changed but the Warning row. (An END refused
/// before it had a number stops no shift: `session_end_refused.rs`.)
#[tokio::test]
async fn d5_a_session_end_ruled_not_accepted_is_not_resumed_over() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_with(3, -6); // the BEGIN, the two sales, the END ← answered -6
    let ran = drain_tick(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: a person's");
    let rid = pending_reservation(pool).await;
    prro::admin::resolve_operator_pending(pool, FN, rid, OperatorResolution::NotAccepted)
        .await
        .expect("the NotAccepted ruling");
    let end_state: String = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    eprintln!(
        "TRACE after the END's ruling: tick {ran:?}, END {end_state}, mode {}",
        node_mode(pool).await
    );
    assert_eq!(
        row_state(pool, shift).await,
        RMR,
        "fixture: escalated over the END"
    );
    assert_eq!(doc_state(pool, "offline-sell-2").await, "ACK", "fixture");
    assert_eq!(
        node_mode(pool).await,
        "GOING_ONLINE",
        "fixture: the ruling lifts the stop"
    );
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let refused = resume(&g).await;
    match &refused {
        Err(ResumeError::Refused(ResumeRefused::DocumentNotDeliverable {
            doc_type,
            state,
            ..
        })) => {
            assert_eq!(doc_type, "OFFLINE_SESSION_END");
            assert_eq!(state, &end_state);
        }
        other => panic!("{other:?}"),
    }
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE",
        &before,
        audits,
    )
    .await;
}

/// D6: the current shift's state before the stop cannot be derived — its SHIFT_OPEN no longer
/// live. CRAFTED ledger (the online SHIFT_OPEN set `REJECTED` by hand before the ruling; the
/// write path never leaves an open shift without its opening document). The ruling's post-step is
/// refused (the ruling stands, the refusal returned and recorded), and so is an explicit call —
/// nothing changed but the Warning rows.
#[tokio::test]
async fn d6_a_shift_whose_state_before_the_stop_cannot_be_derived_is_not_resumed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'REJECTED' \
         WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();

    let ruled = rule_accepted_confirmed(&g).await;
    match &ruled.delivery_resume {
        Some(DeliveryResumeOutcome::Refused(r)) => {
            assert_eq!(r.code(), "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE", "{r:?}")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "the ruling stands");
    assert_eq!(row_state(pool, shift).await, RMR);
    assert_eq!(audit_rows(pool, REFUSED).await.len(), 1);

    let before = ledger(pool).await;
    let audits = audit_total(pool).await;
    let refused = resume(&g).await;
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE",
        &before,
        audits,
    )
    .await;
}

/// D6 for an online SHIFT_OPEN whose delivery is not confirmed yet: its answer was lost, the
/// operator ruled it `Accepted` (the shift `OPENED`, the document `SENT` with its number), and the
/// link was lost before the service confirmed it. Offline sales, the link back, the drain's stop,
/// the ruling: the opening document rests `SENT`, not `ACK`, so the state before the stop is not
/// taken as `OPENED`. Refused `SHIFT_NOT_RESTORABLE`, naming the document's state; the shift stays
/// in manual reconciliation; nothing changed but the Warning row.
#[tokio::test]
async fn d6_a_shift_whose_opening_is_not_confirmed_is_not_resumed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.lose_answer_in(0);
    let lost = drive(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    assert_ne!(lost.status, 200, "fixture: the answer was lost: {lost:?}");
    let taken = g.tax.last_id.lock().unwrap().clone().expect("taken");
    rule_accepted(&g, &taken).await;
    let shift = current(pool).await;
    assert_eq!(row_state(pool, shift).await, "OPENED", "fixture: ruled");
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(1); // the BEGIN, the first sale ← refused
    stop(&g).await;
    rule_accepted_without_the_post_step(&g).await;
    let open: (String, Option<String>) = sqlx::query_as(
        "SELECT state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(open, ("SENT".to_string(), Some(taken)), "fixture");
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let refused = resume(&g).await;
    match &refused {
        Err(ResumeError::Refused(ResumeRefused::ShiftNotRestorable { shift_id, why, .. })) => {
            assert_eq!(shift_id, &hex(shift));
            assert!(why.contains("SHIFT_OPEN (SENT)"), "{why}");
        }
        other => panic!("resumed on an opening the tax service has not confirmed: {other:?}"),
    }
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE",
        &before,
        audits,
    )
    .await;
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(shift)));
}

/// D1 / D6: the register's projection and its current shift's row must BOTH say manual
/// reconciliation. CRAFTED ledgers (the write path keeps the two in step): after the stop and the
/// ruling's own transaction, (a) the row set `OPENED` by hand under a projection still in manual
/// reconciliation, then (b) the projection set `OPENED` over a row in manual reconciliation. Either
/// one alone is a shift in manual reconciliation (not `NOTHING_TO_RESUME`) that is not restored:
/// refused `SHIFT_NOT_RESTORABLE`, naming both states; nothing changed but the Warning row.
#[tokio::test]
async fn d6_a_projection_that_disagrees_with_the_shifts_row_is_not_resumed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    rule_accepted_without_the_post_step(&g).await;
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(shift)));

    // (a) the row alone left manual reconciliation.
    sqlx::query("UPDATE shifts SET state = 'OPENED' WHERE shift_id = ?")
        .bind(shift.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(row_state(pool, shift).await, "OPENED", "fixture (a)");
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;
    let refused = resume(&g).await;
    match &refused {
        Err(ResumeError::Refused(ResumeRefused::ShiftNotRestorable { shift_id, why, .. })) => {
            assert_eq!(shift_id, &hex(shift));
            assert!(
                why.contains(RMR) && why.contains("its current shift row OPENED"),
                "{why}"
            );
        }
        other => panic!("(a) a projection in manual reconciliation over an open row: {other:?}"),
    }
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE",
        &before,
        audits,
    )
    .await;

    // (b) the projection alone left manual reconciliation.
    sqlx::query("UPDATE shifts SET state = ? WHERE shift_id = ?")
        .bind(RMR)
        .bind(shift.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET shift_state = 'OPENED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        (projection(pool).await.0, row_state(pool, shift).await),
        ("OPENED".to_string(), RMR.to_string()),
        "fixture (b)"
    );
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;
    let refused = resume(&g).await;
    match &refused {
        Err(ResumeError::Refused(ResumeRefused::ShiftNotRestorable { why, .. })) => {
            assert!(
                why.contains("the register's projection is OPENED") && why.contains(RMR),
                "{why}"
            );
        }
        other => panic!("(b) an open projection over a row in manual reconciliation: {other:?}"),
    }
    assert_refused_changing_nothing(
        &g,
        refused,
        "DELIVERY_RESUME_SHIFT_NOT_RESTORABLE",
        &before,
        audits,
    )
    .await;
}

/// D7: the journal's record of the stop must agree. CRAFTED journal rows, written after the stop
/// and before the ruling: (a) a newer drain-stop row for the shift recording another state; (b)
/// the shift escalated since by another caller (a newer Critical row of another event). Each:
/// the ruling's post-step refused `STOP_EVIDENCE_MISMATCH`, and an explicit call too — nothing
/// changed but the Warning rows.
#[tokio::test]
async fn d7_a_stop_record_that_disagrees_or_is_not_the_drains_refuses_the_resume() {
    for (event, state) in [
        (HALTED, "CLOSING"),
        ("SHIFT_FORCE_TO_MANUAL_RECONCILIATION", "OPENED"),
    ] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        let shift = stopped_online_shift(&g).await;
        prro::db::repositories::audit_log::append(
            pool,
            "shift",
            &hex(shift),
            event,
            prro::db::models::enums::Severity::Critical,
            None,
            Some(&serde_json::json!({ "current_shift_state": state }).to_string()),
        )
        .await
        .unwrap();

        let ruled = rule_accepted_confirmed(&g).await;
        match &ruled.delivery_resume {
            Some(DeliveryResumeOutcome::Refused(r)) => {
                assert_eq!(
                    r.code(),
                    "DELIVERY_RESUME_STOP_EVIDENCE_MISMATCH",
                    "{event}: {r:?}"
                )
            }
            other => panic!("{event}: {other:?}"),
        }
        assert_eq!(row_state(pool, shift).await, RMR, "{event}");

        let before = ledger(pool).await;
        let audits = audit_total(pool).await;
        let refused = resume(&g).await;
        assert_refused_changing_nothing(
            &g,
            refused,
            "DELIVERY_RESUME_STOP_EVIDENCE_MISMATCH",
            &before,
            audits,
        )
        .await;
    }
}

// ─── 7. the three entrances ─────────────────────────────────────────────────

/// The service's ONE action runner over this gateway's app and registry.
fn runner(g: &Gateway) -> Arc<ActionRunner> {
    Arc::new(ActionRunner::in_service(
        g.app.clone(),
        RegistryHandle::fixed(g.registry.clone()),
    ))
}

/// The running service's control channel (its mark, the key file), as `prro serve` opens it.
struct Channel {
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    _serving: prro::runtime::singleton::PidLock,
}

async fn open_channel(g: &Gateway, runner: Arc<ActionRunner>) -> Channel {
    use prro::runtime::control;
    let serving =
        prro::runtime::singleton::acquire_serving(&g.cfg.database.db_path).expect("the mark");
    let cfg = prro::config::ControlCfg {
        enabled: true,
        listen: "127.0.0.1:0".into(),
    };
    let listener = control::bind_if_enabled(&cfg)
        .await
        .expect("bind")
        .expect("enabled");
    let addr = listener.local_addr().unwrap();
    let published = control::publish_key(&g.cfg.database.db_path, addr).expect("key");
    let key = published.key().to_string();
    let state = control::ControlState::new(runner, &key, g.app.db().clone());
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(control::serve(listener, state, published, rx));
    Channel {
        shutdown,
        handle,
        _serving: serving,
    }
}

impl Channel {
    async fn close(self) {
        let _ = self.shutdown.send(true);
        self.handle.await.expect("join").expect("serve");
    }
}

/// `prro admin resume-delivery --fn` while the service runs (its control channel): the ruling's
/// post-step did not run (the service stopped between the ruling's commit and it). Refused before
/// the ruling (exit 64, the code on stderr); after it, exit 0 with the resume's line — the same
/// Critical row as the ruling's own post-step writes; then the drain finishes; a second call has
/// nothing to resume (exit 64). The ledger but the shifts is what the ruling left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_resumes_through_the_running_service_with_its_exit_codes() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    let (first, second) = stopped_across_shifts(&g, 2).await;
    let channel = open_channel(&g, runner(&g)).await;
    let request = || ActionRequest::ResumeDelivery {
        fiscal_number: FN.into(),
    };

    let early = run_command(&g.config_path, request(), None).await;
    assert_eq!(early.exit_code, 64, "{early:?}");
    assert!(
        early
            .stderr
            .iter()
            .any(|l| l.contains("DELIVERY_RESUME_NODE_MODE")),
        "{early:?}"
    );

    rule_accepted_without_the_post_step(&g).await;
    assert_eq!(
        row_state(pool, second).await,
        RMR,
        "fixture: the post-step never ran"
    );
    let before = ledger_but_shifts(pool).await;
    let report = run_command(&g.config_path, request(), None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(report.stdout.len(), 1, "{report:?}");
    assert!(
        report.stdout[0].starts_with(&format!(
            "ADMIN_RESUME_DELIVERY OK fiscal_number={FN} offline_session_id="
        )) && report.stdout[0].contains(&format!(
            "shifts={}:{OLPD},{}:{CLPD}(detached) documents_to_deliver=4",
            hex(second),
            hex(first)
        )),
        "{report:?}"
    );
    assert_eq!(
        ledger_but_shifts(pool).await,
        before,
        "nothing but the shifts"
    );
    assert_eq!(projection(pool).await, (OLPD.to_string(), Some(second)));
    assert_eq!(row_state(pool, first).await, CLPD);
    assert_eq!(
        audit_heads(pool, RESUMED).await,
        vec![(
            "node_state".to_string(),
            FN.to_string(),
            "CRITICAL".to_string(),
            None
        )],
        "the command line's actor, as always"
    );

    let again = run_command(&g.config_path, request(), None).await;
    assert_eq!(again.exit_code, 64, "{again:?}");
    assert!(
        again
            .stderr
            .iter()
            .any(|l| l.contains("DELIVERY_RESUME_NOTHING_TO_RESUME")),
        "{again:?}"
    );
    channel.close().await;

    let (_, _, finalized) = tick(&g).await;
    assert!(finalized);
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    g.tax.assert_nothing_sent_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The actions the page offers: the `…/obsluhovuvannia/<command>` its forms post to.
fn offered(body: &str) -> Vec<String> {
    let marker = format!("action=\"/kasa/{FN}/obsluhovuvannia/");
    body.match_indices(&marker)
        .map(|(at, _)| {
            let rest = &body[at + marker.len()..];
            rest[..rest.find('"').unwrap()].to_string()
        })
        .collect()
}

const EXPLAINED: &str = "Щодо документа, на якому зупинилась передача, рішення є. Зміни \
     повернуться до стану перед зупинкою, і каса продовжить передавати офлайн-документи.";

/// The maintenance page: «Продовжити передачу» is offered exactly when `check` passes. Stopped
/// before the ruling: no button, the reason in its place (D3, in plain words). After the ruling
/// (its post-step never ran): the button with its explanation; the confirmation says the same;
/// the confirmed POST resumes (the page's actor on the row) and says so. Then nothing to resume:
/// neither the button nor a reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_offers_the_button_exactly_when_the_check_passes_and_the_reason_otherwise() {
    use admin_ui_common::{get, post, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    let state = prro::admin_ui::AdminUiState::with_clock(
        g.app.db().clone(),
        g.app.db_secure().clone(),
        None,
        admin_ui_common::BOUND.parse().unwrap(),
        Arc::new(SystemClock),
        10,
    )
    .with_actions(runner(&g));
    let router = prro::admin_ui::router(state);
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");

    let stopped = send(&router, get(&path, Some(&cookie))).await;
    assert_eq!(stopped.status.as_u16(), 200);
    assert!(
        !offered(&stopped.body).contains(&"resume-delivery".to_string()),
        "{}",
        stopped.body
    );
    assert!(
        stopped.body.contains(
            "Спершу ухваліть рішення щодо утриманого документа (або зніміть блокування) — тоді \
             передачу можна буде продовжити."
        ),
        "{}",
        stopped.body
    );

    rule_accepted_without_the_post_step(&g).await;
    let ruled = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        offered(&ruled.body).contains(&"resume-delivery".to_string()),
        "{}",
        ruled.body
    );
    assert!(
        ruled.body.contains("Продовжити передачу…"),
        "{}",
        ruled.body
    );
    assert!(ruled.body.contains(EXPLAINED), "{}", ruled.body);

    let action = format!("{path}/resume-delivery");
    let confirm = send(
        &router,
        post(&action, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert_eq!(confirm.status.as_u16(), 200, "{}", confirm.body);
    assert!(confirm.body.contains(EXPLAINED), "{}", confirm.body);
    assert_eq!(
        row_state(pool, shift).await,
        RMR,
        "the confirmation changes nothing"
    );

    let done = send(
        &router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("confirm", "1")],
        ),
    )
    .await;
    assert_eq!(done.status.as_u16(), 200, "{}", done.body);
    assert!(
        done.body.contains(
            "Передачу продовжено: зміни повернуто до стану перед зупинкою (1); \
             офлайн-документів до передачі: 2."
        ),
        "{}",
        done.body
    );
    assert_eq!(row_state(pool, shift).await, "OPENED");
    let heads = audit_heads(pool, RESUMED).await;
    assert_eq!(heads.len(), 1);
    assert_eq!(
        heads[0].3.as_deref(),
        Some(prro::admin_ui::AUDIT_ACTOR),
        "the page's actor"
    );

    let after = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        !offered(&after.body).contains(&"resume-delivery".to_string()),
        "{}",
        after.body
    );
    assert!(
        !after.body.contains("<h3>Продовжити передачу</h3>"),
        "nothing to resume, nothing said: {}",
        after.body
    );
}

// ─── 8. idempotency; one transaction across the shift boundary ───────────────

/// A second call after a resume has nothing to resume: refused `NOTHING_TO_RESUME` (an explicit
/// call records it), nothing changed.
#[tokio::test]
async fn a_second_call_has_nothing_to_resume() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    stopped_across_shifts(&g, 5).await;
    let ruled = rule_accepted_confirmed(&g).await;
    resumed_by_the_ruling(&ruled);
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    let again = resume(&g).await;
    assert_refused_changing_nothing(
        &g,
        again,
        "DELIVERY_RESUME_NOTHING_TO_RESUME",
        &before,
        audits,
    )
    .await;
    assert_eq!(audit_rows(pool, RESUMED).await.len(), 1, "resumed once");
}

/// The `Accepted` ruling's post-step never ran (the service stopped before it). The drain repeats
/// that step only for a document ruled OUT: here the tax service may still not show the document, so
/// the return is a person's — tick after tick the shift stays in manual reconciliation, nothing is
/// sent and nothing written, although every check of a resume passes. Asked by a person it is
/// resumed, and the drain finishes.
#[tokio::test]
async fn the_drain_does_not_resume_by_itself_after_an_accepted_ruling() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    rule_accepted_without_the_post_step(&g).await;
    let before = ledger(pool).await;
    let audits = audit_total(pool).await;

    for _ in 0..3 {
        assert_eq!(tick(&g).await, (0, 0, false));
        assert!(
            audit_rows(pool, RESUMED).await.is_empty(),
            "resumed by the drain, no person asked"
        );
        assert_eq!(projection(pool).await, (RMR.to_string(), Some(shift)));
        assert_eq!(ledger(pool).await, before, "nothing changed");
        assert_eq!(audit_total(pool).await, audits, "no row");
    }

    resume(&g).await.expect("a person's resume");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert!(tick(&g).await.2, "the drain finishes");
    assert_eq!(node_mode(pool).await, "ONLINE");
}

/// The effects are ONE transaction: the current shift returns first, then each detached shift;
/// when a detached shift's move fails (a trigger refuses it), the current shift's move rolls
/// back with it — both stay in manual reconciliation, the projection too, no row is written.
#[tokio::test]
async fn a_failing_detached_move_rolls_back_the_current_shifts_move() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    let (first, second) = stopped_across_shifts(&g, 2).await;
    rule_accepted_without_the_post_step(&g).await;
    sqlx::raw_sql(&format!(
        "CREATE TRIGGER test_detached_move_fails BEFORE UPDATE OF state ON shifts \
         WHEN OLD.shift_id = X'{}' BEGIN SELECT RAISE(ABORT, 'test: the move fails'); END;",
        hex(first)
    ))
    .execute(pool)
    .await
    .unwrap();
    let audits = audit_total(pool).await;

    let failed = resume(&g).await;
    assert!(
        matches!(failed, Err(ResumeError::Internal(_))),
        "{failed:?}"
    );
    assert_eq!(
        row_state(pool, second).await,
        RMR,
        "the current shift's move rolled back"
    );
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(second)));
    assert_eq!(row_state(pool, first).await, RMR);
    assert_eq!(audit_total(pool).await, audits, "no row");
}

/// What happens to the register between a resume's read-only checks and its transaction.
#[derive(Clone, Copy)]
enum Between {
    /// Another resume is carried out.
    AnotherResume,
    /// Another resume is carried out, and the drain's next tick is stopped by a new refusal.
    AnotherResumeAndAStop,
}

/// A clock that lets [`Between`] happen at exactly that moment: `delivery_resume::run` reads the
/// clock once, after its read-only checks passed and before it opens its transaction. Keeps the
/// ledger and the number of audit rows it left. Needs a multi-threaded runtime.
struct ClockBetweenTheChecks<'a> {
    g: &'a Gateway,
    between: Between,
    left: Mutex<Option<(String, i64)>>,
}

impl<'a> ClockBetweenTheChecks<'a> {
    fn new(g: &'a Gateway, between: Between) -> Self {
        ClockBetweenTheChecks {
            g,
            between,
            left: Mutex::new(None),
        }
    }
    /// The ledger and the number of audit rows the event left behind.
    fn left(&self) -> (String, i64) {
        self.left
            .lock()
            .unwrap()
            .clone()
            .expect("the first checks passed, and the clock was read after them")
    }
}

impl prro::services::time_budget::Clock for ClockBetweenTheChecks<'_> {
    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        let g = self.g;
        let left = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                resume(g).await.expect("fixture: the other resume");
                if let Between::AnotherResumeAndAStop = self.between {
                    g.tax.reject_send_in(0); // the held sale is confirmed by its replay; the next ←
                    stop(g).await;
                }
                (ledger(g.app.db()).await, audit_total(g.app.db()).await)
            })
        });
        *self.left.lock().unwrap() = Some(left);
        SystemClock.now_utc()
    }
}

/// The checks are repeated inside the transaction. The ruling's post-step passes its read-only
/// checks, then another resume is carried out before its transaction: there is nothing left to
/// resume, which on the post-step is no refusal — `Ok(None)`, no `DELIVERY_RESUME_REFUSED` row,
/// nothing changed, delivery resumed once. (Every entrance holds the register's write lease, which
/// keeps two resumes apart; here both are called without it.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_overtaken_by_another_is_quiet_after_a_ruling() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    rule_accepted_without_the_post_step(&g).await;

    let clock = ClockBetweenTheChecks::new(&g, Between::AnotherResume);
    let overtaken = delivery_resume::resume_after_ruling(pool, FN, None, &clock).await;
    let (ledger_left, audits_left) = clock.left();
    assert!(
        matches!(overtaken, Ok(None)),
        "nothing left to resume is no refusal here: {overtaken:?}"
    );
    assert!(
        audit_rows(pool, REFUSED).await.is_empty(),
        "no refusal is recorded"
    );
    assert_eq!(audit_total(pool).await, audits_left, "no row at all");
    assert_eq!(ledger(pool).await, ledger_left, "nothing changed");
    assert_eq!(audit_rows(pool, RESUMED).await.len(), 1, "resumed once");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

/// The checks are repeated inside the transaction. An explicit resume passes its read-only checks,
/// then another resume is carried out and the drain's next tick is stopped by a new refusal, before
/// its transaction: the register is `STOP_MODE` again. Refused `NODE_MODE` — the reason that holds
/// now — with its Warning row; the shift stays in manual reconciliation under the new stop.
/// (Without the register's write lease, as in the test above.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_overtaken_by_a_new_stop_is_refused_and_recorded() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g).await;
    rule_accepted_without_the_post_step(&g).await;

    let clock = ClockBetweenTheChecks::new(&g, Between::AnotherResumeAndAStop);
    let overtaken = delivery_resume::resume_delivery(pool, FN, None, &clock).await;
    let (ledger_left, audits_left) = clock.left();
    assert_refused_changing_nothing(
        &g,
        overtaken,
        "DELIVERY_RESUME_NODE_MODE",
        &ledger_left,
        audits_left,
    )
    .await;
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(shift)));
}

// ─── 9. the new seam's one production caller ────────────────────────────────

/// The return of the current shift from a drain's stop (operator-only seam #4) is reached from
/// ONE place: `delivery_resume`, through the projection pair in `transition.rs`; the detached
/// release has that one caller too. The whitelist keeps no edge out of manual reconciliation.
#[test]
fn the_resume_seam_has_one_production_caller() {
    use std::process::Command;
    let src = format!("{}/src", env!("CARGO_MANIFEST_DIR"));
    let pins: [(&str, &[&str]); 3] = [
        (
            "resume_from_manual_reconciliation_tx",
            &["repositories/shifts.rs", "shift/transition.rs"],
        ),
        (
            "resume_current_shift_after_stop",
            &["shift/transition.rs", "reconciliation/delivery_resume.rs"],
        ),
        (
            "release_detached_shift_from_manual_reconciliation",
            &["shift/transition.rs", "reconciliation/delivery_resume.rs"],
        ),
    ];
    for (needle, allowed) in pins {
        let out = Command::new("grep")
            .args(["-rn", needle, &src])
            .output()
            .expect("grep runs");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.is_empty(), "{needle} must exist");
        let offenders: Vec<&str> = text
            .lines()
            .filter(|l| {
                let mut parts = l.strip_prefix(src.as_str()).unwrap_or(l).splitn(3, ':');
                let p = parts.next().unwrap_or("");
                let code = parts.nth(1).unwrap_or("").trim_start();
                // Documentation that names the seam is not a call.
                !code.starts_with("//") && !allowed.iter().any(|a| p.ends_with(a))
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "{needle} reached outside {allowed:?}: {offenders:#?}"
        );
        let callers = text
            .lines()
            .filter(|l| {
                let mut parts = l.strip_prefix(src.as_str()).unwrap_or(l).splitn(3, ':');
                let p = parts.next().unwrap_or("");
                let code = parts.nth(1).unwrap_or("").trim_start();
                !code.starts_with("//") && p.ends_with(allowed[1])
            })
            .count();
        assert!(
            callers >= 1,
            "{needle}: its one caller {} calls it",
            allowed[1]
        );
    }
    use prro::db::repositories::shifts::allowed_transition;
    for to in [
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::OpenedLocalPendingDrain,
        ShiftState::Opened,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closing,
        ShiftState::Closed,
        ShiftState::Error,
    ] {
        assert!(!allowed_transition(
            ShiftState::RequiresManualReconciliation,
            to
        ));
    }
}
