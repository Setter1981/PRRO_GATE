//! A new shift during a long outage ("variant A", design 2026-12-20), slice 3: the drain, the
//! stop and the rulings know DETACHED shifts — a shift closed offline
//! (`CLOSING_LOCAL_PENDING_DRAIN`) that is not the register's current one, made here by the
//! slice-2 detaching open behind the TEST-ONLY seam (a production build cannot open it).
//!
//! * The finalize closes every detached shift in its one transaction, oldest first (edge 13, the
//!   closing drawer stored — under CARRY the next shift's opening); the session END stays with
//!   the current shift; a link lost mid-drain closes nothing until a later tick finishes; the
//!   crash-recovery finalize closes them too.
//! * A drain reject — of a detached shift's document or of the current one's — stops the
//!   register with EVERY not-closed shift in manual reconciliation (operator's decision 3), one
//!   Critical row per shift.
//! * The `NotAcceptedOffline` ruling is refused while a detached shift exists (both entrances:
//!   the command line and the admin page); the `Accepted` ruling is not changed — pinned as a
//!   characterisation: the register stays stopped until support.
//! * The drain does nothing while a detached shift is in manual reconciliation; the release after
//!   a ruling is refused while one exists; boot SW-2 sees a detached orphan; a boot of a register
//!   holding detached shifts moves none of them.
//!
//! Through the REAL ingress core (`handle_command`), the production binding and write path, the
//! real drain / boot / admin entries, over a stub tax service. Made-up registers and names. The
//! crafted-ledger tests say so: their state cannot be produced through the write path.

mod admin_ui_common;
mod common;
mod operator_actions_common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use prro::admin::AdminError;
use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, ShiftId};
use prro::db::repositories::cashier_roles::{self, CashierRole};
use prro::db::repositories::delivery_reservation::OperatorResolution;
use prro::db::repositories::shifts;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::operator_actions::{run_command, ActionRequest};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_sync::backlog_drain::DrainSummary;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

/// Invented register numbers.
const FN: &str = "4000005331";
const FN_OTHER: &str = "4000005332";
const CASHIER_A: &str = "cashier-a";
const CASHIER_B: &str = "cashier-b";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const HALTED: &str = "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL";
const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";
const CLPD: &str = "CLOSING_LOCAL_PENDING_DRAIN";

// ─── the tax service: accepts every document, unless told otherwise ──────────

/// Accepts every send: an offline document keeps the offline number it was issued with, an
/// online one gets a fresh number; `lastChk` answers the last one accepted. Two faults on
/// demand: the send with a given number (0-based, every send counted) is refused `-5`; the
/// `lastChk` asked after a given number of sends is lost once (the link drops).
struct TaxService {
    sends: AtomicUsize,
    last_id: Mutex<Option<String>>,
    reject_send: Mutex<Option<usize>>,
    lose_last_chk_after: Mutex<Option<usize>>,
}

impl TaxService {
    fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
    /// Refuse (`-5`) the send `ahead` sends from now (0 = the next one).
    fn reject_send_in(&self, ahead: usize) {
        *self.reject_send.lock().unwrap() = Some(self.sends() + ahead);
    }
    /// Lose the `lastChk` asked once `count` more sends have been made.
    fn lose_last_chk_after(&self, count: usize) {
        *self.lose_last_chk_after.lock().unwrap() = Some(self.sends() + count);
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
        if *self.reject_send.lock().unwrap() == Some(n) {
            return Err(DpsError::Server {
                code: -5,
                message: "stub: refused".into(),
            });
        }
        let id = if envelope.id_offline.is_empty() {
            format!("DPS-SFN-{n}")
        } else {
            envelope.id_offline.clone()
        };
        *self.last_id.lock().unwrap() = Some(id.clone());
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
        {
            let mut lose = self.lose_last_chk_after.lock().unwrap();
            if *lose == Some(self.sends()) {
                *lose = None;
                return Err(DpsError::Transport("stub: the link dropped".into()));
            }
        }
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

// ─── the gateway: FN with two cashiers, FN_OTHER with cashier B ──────────────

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Seam {
    Closed,
    Open,
}

struct Gateway {
    app: App,
    wp: Arc<dyn WritePathEntry>,
    tax: Arc<TaxService>,
}

async fn gateway(seam: Seam, carry: bool) -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("detached_drain.db");
    std::mem::forget(dir);
    let db_path = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8445\"\n"
    );
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap();
    for (fiscal_number, cashiers) in [
        (FN, &[CASHIER_A, CASHIER_B][..]),
        (FN_OTHER, &[CASHIER_B][..]),
    ] {
        fn_cfg::insert(
            app.db(),
            &fn_cfg::NewFnConfig {
                fiscal_number: fiscal_number.into(),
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
        for cashier in cashiers {
            ops_repo::insert(
                app.db_secure(),
                &ops_repo::NewOperator {
                    operator_id: cashier.to_string(),
                    fiscal_number: fiscal_number.into(),
                    name: "Cashier".into(),
                    key_path: format!("/tmp/k-{fiscal_number}-{cashier}.dat"),
                    key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
                },
            )
            .await
            .expect("seed operator");
        }
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fiscal_number)
            .await
            .expect("bootstrap FN defaults");
        sqlx::query(
            "INSERT INTO node_state \
             (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
              backend_profile_id, transport_profile_id) \
             VALUES (?, ?, ?, NULL, 1, 'b', 't')",
        )
        .bind(fiscal_number)
        .bind(NodeMode::Online.as_str())
        .bind(ShiftState::Closed.as_str())
        .execute(app.db())
        .await
        .unwrap();
    }
    if carry {
        sqlx::query(
            "INSERT INTO cash_carry_settings (fiscal_number, mode, updated_at) \
             VALUES (?, 'CARRY', '2026-12-21T00:00:00Z')",
        )
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
    }
    let tax = Arc::new(TaxService {
        sends: AtomicUsize::new(0),
        last_id: Mutex::new(None),
        reject_send: Mutex::new(None),
        lose_last_chk_after: Mutex::new(None),
    });
    let dps: Arc<dyn DpsChannel> = tax.clone();
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db");
    let binding = InlineWritePath::new(app.clone(), Arc::new(registry));
    let wp: Arc<dyn WritePathEntry> = match seam {
        Seam::Closed => Arc::new(binding),
        Seam::Open => Arc::new(binding.with_shift_open_beside_closing()),
    };
    Gateway { app, wp, tax }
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

fn service_in(kop: i64) -> String {
    format!(
        r#"{{"direction":"SALE","goods":[],"payments":[],"totals":{{"sale_kopecks":{kop},"return_kopecks":0}}}}"#
    )
}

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
    let codes: Vec<String> = (0..codes).map(|i| format!("DETACHED-DRAIN-{i}")).collect();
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

/// `(backlog_size_before, advanced_to_ack, finalized)` of `n` drain ticks.
async fn ticks(g: &Gateway, n: usize) -> Vec<(usize, usize, bool)> {
    let mut out = Vec::new();
    for _ in 0..n {
        let s = drain_tick(g).await.expect("a drain tick");
        out.push((s.backlog_size_before(), s.advanced_to_ack(), s.finalized()));
    }
    out
}

/// One start (boot reconciliation), as the supervisor runs it.
async fn start(g: &Gateway) {
    let ctx = det_signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let summary = g
        .app
        .reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
            dps: &*g.tax,
            signing_ctx: &ctx,
            fn_sign: &sign,
        }))
        .await;
    eprintln!("TRACE start: {summary:?}");
    summary.expect("the start succeeds");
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

/// `(state, cash_balance_kop, opening_cash_mode)` of a shift row — the cash is the opening
/// until the shift closes, then its closing drawer.
async fn row_of(pool: &SqlitePool, id: ShiftId) -> (String, i64, String) {
    sqlx::query_as(
        "SELECT state, cash_balance_kop, opening_cash_mode FROM shifts WHERE shift_id = ?",
    )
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

/// The document of request `idem`: `(document_id, state)`.
async fn doc_of(pool: &SqlitePool, idem: &str) -> (Vec<u8>, String) {
    sqlx::query_as(
        "SELECT fd.document_id, fd.state FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The shift the session END is bound to.
async fn end_shift(pool: &SqlitePool) -> ShiftId {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT shift_id FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    shift_id(id)
}

async fn session_states(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY rowid")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// `(entity_id, payload)` of every row of `event`, oldest first.
async fn audit_rows(pool: &SqlitePool, event: &str) -> Vec<(String, serde_json::Value)> {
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

/// How many audit rows are about a shift (`entity_type = 'shift'`).
async fn shift_audit_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE entity_type = 'shift'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn audit_total(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What a ruling may change on FN: the node, the shifts, the documents, the sessions, the
/// reservations, the codes, the audit rows.
async fn ledger(pool: &SqlitePool) -> String {
    #[allow(clippy::type_complexity)]
    let node: (
        String,
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        i64,
        Option<Vec<u8>>,
    ) = sqlx::query_as(
        "SELECT mode, shift_state, current_shift_id, last_known_unsigned_xml_sha256, next_lnd, \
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
        "{node:?} {:?} {docs:?} {:?} {reservations:?} {consumed} {}",
        shift_rows(pool).await,
        session_states(pool).await,
        audit_total(pool).await
    )
}

async fn set_mode(pool: &SqlitePool, mode: NodeMode) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode.as_str())
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_senior(pool: &SqlitePool, cashier: &str) {
    cashier_roles::replace_for_register(
        pool,
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: cashier.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-21T00:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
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

// ─── fixtures ────────────────────────────────────────────────────────────────

/// Day one offline: cashier A opens shift 1, sells for cash, closes it with an offline Z; cashier
/// B opens shift 2 beside it (the detaching open) and sells for cash. Returns (shift 1, shift 2):
/// shift 1 detached (`CLOSING_LOCAL_PENDING_DRAIN`), shift 2 current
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
    assert_ne!(first, second);
    assert_eq!(
        detached(pool).await,
        vec![first],
        "fixture: shift 1 detached"
    );
    assert_eq!(
        projection(pool).await,
        ("OPENED_LOCAL_PENDING_DRAIN".to_string(), Some(second)),
        "fixture: shift 2 current"
    );
    (first, second)
}

/// [`two_shifts`], the link back, and a drain whose send `reject_at` (0 = the session BEGIN,
/// 2 = shift 1's sale, 5 = shift 2's sale) the tax service refuses `-5`: the register stops.
async fn stopped_across_shifts(g: &Gateway, reject_at: usize) -> (ShiftId, ShiftId) {
    let shifts = two_shifts(g).await;
    link_back(g).await;
    g.tax.reject_send_in(reject_at);
    let ran = drain_tick(g).await.expect("the drain tick");
    assert!(!ran.finalized());
    assert_eq!(
        node_mode(g.app.db()).await,
        "STOP_MODE",
        "fixture: the reject stops the register"
    );
    shifts
}

// ─── 1 / 2. the finalize closes every detached shift; the END stays current ─

/// Shift 1 (A: open, cash sale, Z) closing; shift 2 (B) opened beside it under CARRY, with a
/// sale; the link returns. One drain tick delivers all six documents and finalizes: the END
/// issued and bound to shift 2 (the current one), the session CLOSED, the register ONLINE, shift
/// 2 `OPENED` (edge 5), and shift 1 — detached — `CLOSED` in the same finalize, its closing
/// drawer stored: under CARRY exactly shift 2's opening. The completion row names it. The
/// oracle is clean. (Replaces the slice-2 characterisation
/// `with_the_seam_open_a_drained_session_with_a_detached_shift_today`, whose facts that still
/// hold are asserted here.)
#[tokio::test]
async fn two_shifts_in_one_session_one_drain_delivers_everything_and_closes_the_detached_shift() {
    let g = gateway(Seam::Open, true).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    let second_opening = row_of(pool, second).await.1;
    assert_eq!(
        (second_opening, row_of(pool, second).await.2.as_str()),
        (1_500, "CARRY"),
        "fixture: shift 2 opened with shift 1's drawer"
    );
    let at_the_open = prro::db::invariant_scan::scan(pool).await.unwrap();
    assert!(
        at_the_open.is_empty(),
        "the oracle before the drain: {at_the_open:?}"
    );

    link_back(&g).await;
    assert_eq!(
        ticks(&g, 3).await,
        vec![(6, 6, true), (0, 0, false), (0, 0, false)],
        "one tick delivers the six documents and finalizes"
    );

    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    assert_eq!(
        projection(pool).await,
        ("OPENED".to_string(), Some(second)),
        "the current shift's open delivered: edge 5"
    );
    let (state, drawer, _) = row_of(pool, first).await;
    assert_eq!(
        state, "CLOSED",
        "the detached shift is closed by the finalize"
    );
    assert_eq!(drawer, 1_500, "its closing drawer: its one cash sale");
    assert_eq!(
        drawer, second_opening,
        "under CARRY shift 1's closing drawer is shift 2's opening"
    );
    assert!(detached(pool).await.is_empty(), "no detached shift is left");
    assert_eq!(
        end_shift(pool).await,
        second,
        "the END is bound to the current shift"
    );
    let docs: Vec<String> = sqlx::query_as::<_, (String, String)>(
        "SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(t, s)| format!("{t}:{s}"))
    .collect();
    assert_eq!(
        docs,
        [
            "OFFLINE_SESSION_BEGIN:ACK",
            "SHIFT_OPEN:ACK",
            "SELL:ACK",
            "Z_REPORT:ACK",
            "SHIFT_OPEN:ACK",
            "SELL:ACK",
            "OFFLINE_SESSION_END:ACK",
        ]
        .map(String::from)
        .to_vec()
    );
    let completed = audit_rows(pool, "OFFLINE_DRAIN_COMPLETED").await;
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0].1["detached_shifts_closed"],
        serde_json::json!([hex(first)]),
        "the completion row names the closed detached shift: {}",
        completed[0].1
    );
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Three shifts in one session, two detached, the last one closed offline too (the current
/// shift `CLOSING_LOCAL_PENDING_DRAIN`): one drain closes all three — the two detached ones
/// oldest first (the completion row's order), the current one by its own edge 13 — and the
/// drawers chain under CARRY (each closing drawer the next shift's opening). The END is bound
/// to the current (third) shift.
#[tokio::test]
async fn three_shifts_two_detached_and_the_last_closed_offline_all_close_oldest_first() {
    let g = gateway(Seam::Open, true).await;
    let pool = g.app.db();
    go_offline(&g, 24).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "a-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "a-z-1", NO_GOODS).await;
    issue(&g, CASHIER_B, "SHIFT_OPEN", "b-open-2", NO_GOODS).await;
    let second = current(pool).await;
    issue(&g, CASHIER_B, "SERVICE_IN", "b-in-2", &service_in(10_000)).await;
    issue(&g, CASHIER_B, "SELL", "b-sell-2", CASH_SALE).await;
    issue(&g, CASHIER_B, "Z_REPORT", "b-z-2", NO_GOODS).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-3", NO_GOODS).await;
    let third = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "a-sell-3", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "a-z-3", NO_GOODS).await;
    assert_eq!(detached(pool).await, vec![first, second], "fixture");
    assert_eq!(
        projection(pool).await,
        (CLPD.to_string(), Some(third)),
        "fixture: the current shift closed offline too"
    );
    let second_opening = row_of(pool, second).await.1;
    let third_opening = row_of(pool, third).await.1;
    assert_eq!(
        (second_opening, third_opening),
        (1_500, 13_000),
        "fixture: the openings carried"
    );

    link_back(&g).await;
    assert_eq!(ticks(&g, 2).await, vec![(11, 11, true), (0, 0, false)]);

    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    assert_eq!(
        projection(pool).await,
        ("CLOSED".to_string(), Some(third)),
        "the current shift's Z delivered: edge 13"
    );
    let mut closed = Vec::new();
    for (i, id) in [first, second, third].into_iter().enumerate() {
        let (state, cash, _) = row_of(pool, id).await;
        assert_eq!(state, "CLOSED", "shift {} closed", i + 1);
        closed.push(cash);
    }
    assert_eq!(
        closed[0], second_opening,
        "shift 1's drawer is shift 2's opening"
    );
    assert_eq!(
        closed[1], third_opening,
        "shift 2's drawer is shift 3's opening"
    );
    assert_eq!(
        closed[2],
        third_opening + 1_500,
        "shift 3: its opening and its sale"
    );
    let completed = audit_rows(pool, "OFFLINE_DRAIN_COMPLETED").await;
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0].1["detached_shifts_closed"],
        serde_json::json!([hex(first), hex(second)]),
        "both detached shifts closed, oldest first: {}",
        completed[0].1
    );
    assert_eq!(
        end_shift(pool).await,
        third,
        "the END is bound to the current shift"
    );
    prro::db::invariant_scan::assert_clean(pool).await;
}

// ─── 3. the link drops mid-drain; the crash window ──────────────────────────

/// The link drops in the middle of the drain: the answer to shift 1's sale is lost. That tick
/// closes nothing and moves no shift (no row about a shift, the session DRAINING, the register
/// GOING_ONLINE); the next tick delivers the rest and closes both shifts as one drain would.
#[tokio::test]
async fn the_link_dropping_mid_drain_closes_nothing_until_the_next_tick_finishes() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    link_back(&g).await;
    let shift_rows_before = shift_audit_count(pool).await;
    g.tax.lose_last_chk_after(3);

    let held = drain_tick(&g).await.expect("the first tick");
    assert_eq!(
        (
            held.backlog_size_before(),
            held.advanced_to_ack(),
            held.finalized()
        ),
        (6, 2, false),
        "the BEGIN and shift 1's open delivered, its sale's answer lost"
    );
    assert_eq!(row_state(pool, first).await, CLPD, "nothing closed");
    assert_eq!(row_state(pool, second).await, "OPENED_LOCAL_PENDING_DRAIN");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    assert_eq!(
        shift_audit_count(pool).await,
        shift_rows_before,
        "no shift moved"
    );
    assert!(audit_rows(pool, "OFFLINE_DRAIN_COMPLETED").await.is_empty());

    assert_eq!(
        ticks(&g, 1).await,
        vec![(4, 4, true)],
        "the next tick finishes"
    );
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(end_shift(pool).await, second);
}

/// The crash window: every document of the session `ACK`, the finalize not run (a crash between
/// the last document's ACK and the finalize — set here as the crash-recovery test of
/// `backlog_drain_finalize.rs` sets it, on a ledger the write path issued). The crash-recovery
/// finalize closes the detached shift too, and its row names it.
#[tokio::test]
async fn the_crash_recovery_finalize_closes_the_detached_shift_too() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'ACK', \
           server_fiscal_no = COALESCE(server_fiscal_no, 'CRASH-' || lnd) \
         WHERE fiscal_number = ? AND offline_session_id IS NOT NULL",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE offline_sessions SET state = 'DRAINING', drained_at = '2026-12-21T00:00:00Z' \
         WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    set_mode(pool, NodeMode::GoingOnline).await;

    let recovered = drain_tick(&g).await.expect("the recovery tick");
    assert!(recovered.finalized(), "the crash-recovery finalize ran");
    assert_eq!(
        row_state(pool, first).await,
        "CLOSED",
        "the detached shift closed"
    );
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    let recovered = audit_rows(pool, "OFFLINE_DRAIN_RECOVERED_FINALIZE").await;
    assert_eq!(recovered.len(), 1);
    assert_eq!(
        recovered[0].1["detached_shifts_closed"],
        serde_json::json!([hex(first)]),
        "{}",
        recovered[0].1
    );
}

// ─── 4. a reject stops the register with every not-closed shift ─────────────

/// A reject of `reject_at` (a document of the detached shift, or of the current one): the
/// register `STOP_MODE`, the held document as on a one-shift register (its reservation awaits
/// the ruling, the later documents untouched), and EVERY not-closed shift in manual
/// reconciliation by the one escalation — one Critical row per shift, the current shift's first,
/// in one transaction (there is no ledger where one moved and not the other: the unit tests of
/// `backlog_drain.rs` prove the atomicity with a failing move). Nothing more is written by a
/// later tick.
async fn assert_stopped_as_a_whole(reject_at: usize, held_idem: &str, later_idem: Option<&str>) {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = stopped_across_shifts(&g, reject_at).await;

    let (held_doc, held_state) = doc_of(pool, held_idem).await;
    eprintln!("TRACE held document state: {held_state}");
    assert_ne!(held_state, "ACK");
    let reserved: Vec<u8> = sqlx::query_scalar(
        "SELECT document_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        reserved, held_doc,
        "the held document's reservation awaits the ruling"
    );
    if let Some(later) = later_idem {
        assert_eq!(doc_of(pool, later).await.1, "OFFLINE_LOCAL_ACK", "not sent");
    }

    assert_eq!(row_state(pool, first).await, RMR, "the detached shift");
    assert_eq!(row_state(pool, second).await, RMR, "the current shift");
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(second)));
    let halted = audit_rows(pool, HALTED).await;
    let entities: Vec<&str> = halted.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(
        entities,
        vec![hex(second).as_str(), hex(first).as_str()],
        "one row per shift, the current one's first: {halted:?}"
    );
    let held_hex: String = held_doc.iter().map(|b| format!("{b:02x}")).collect();
    for (_, payload) in &halted {
        assert_eq!(payload["document_id"], held_hex.as_str(), "{payload}");
        assert_eq!(payload["fiscal_number"], FN, "{payload}");
    }
    assert_eq!(halted[1].1["detached"], true, "{}", halted[1].1);
    assert_eq!(halted[1].1["current_shift_state"], CLPD, "{}", halted[1].1);

    // A later tick (still stopped) writes nothing about a shift.
    let before = shift_audit_count(pool).await;
    let _ = drain_tick(&g).await;
    assert_eq!(shift_audit_count(pool).await, before);
    assert_eq!(audit_rows(pool, HALTED).await.len(), 2);
}

#[tokio::test]
async fn a_reject_of_a_detached_shifts_document_stops_every_shift() {
    assert_stopped_as_a_whole(2, "a-sell-1", Some("a-z-1")).await;
}

#[tokio::test]
async fn a_reject_of_the_current_shifts_document_stops_every_shift() {
    assert_stopped_as_a_whole(5, "b-sell-2", None).await;
}

// ─── 5. NotAcceptedOffline refused; 6. Accepted — a characterisation ────────

/// `NotAcceptedOffline` on a register stopped across a shift boundary — whichever shift the
/// held document is in — is refused with its own answer (exit 65, the reason named), and
/// nothing changes: the held document, the reservation, the mode, the chain seed, the shifts,
/// the documents, the audit rows.
#[tokio::test]
async fn a_not_accepted_offline_ruling_is_refused_while_a_detached_shift_exists() {
    for reject_at in [2, 5] {
        let g = gateway(Seam::Open, false).await;
        let pool = g.app.db();
        stopped_across_shifts(&g, reject_at).await;
        let rid = pending_reservation(pool).await;
        let before = ledger(pool).await;

        let ruled = prro::admin::resolve_operator_pending(
            pool,
            FN,
            rid,
            OperatorResolution::NotAcceptedOffline,
        )
        .await;
        let err = ruled.expect_err("refused across a shift boundary");
        assert!(
            matches!(err, AdminError::ResolutionRefusedAcrossShifts { .. }),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 65);
        assert!(
            err.to_string()
                .contains("not built across a shift boundary"),
            "{err}"
        );
        assert_eq!(
            ledger(pool).await,
            before,
            "nothing changed (reject {reject_at})"
        );
        assert_eq!(node_mode(pool).await, "STOP_MODE");
    }
}

/// CHARACTERISATION (operator's decision 3 — "stopped until support"; the way out across a
/// shift boundary is a separate design awaiting the operator's decision): the `Accepted` ruling
/// is not changed. On a register stopped across a shift boundary it is carried out and the node
/// leaves the stop, but every shift stays in manual reconciliation, and the next drain tick
/// does nothing (sends nothing, writes nothing).
#[tokio::test]
async fn characterisation_an_accepted_ruling_across_shifts_leaves_every_shift_in_manual_reconciliation(
) {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = stopped_across_shifts(&g, 2).await;
    let rid = pending_reservation(pool).await;

    let ruled = prro::admin::resolve_operator_pending(
        pool,
        FN,
        rid,
        OperatorResolution::Accepted {
            fiscal_number: "DPS-ACCEPTED-1".into(),
        },
    )
    .await
    .expect("the Accepted ruling is carried out");
    eprintln!("TRACE ruled: {ruled:?}");
    assert_ne!(
        node_mode(pool).await,
        "STOP_MODE",
        "the node leaves the stop"
    );
    assert_eq!(row_state(pool, first).await, RMR);
    assert_eq!(row_state(pool, second).await, RMR);

    let mode = node_mode(pool).await;
    let sends = g.tax.sends();
    let audits = audit_total(pool).await;
    let summary = drain_tick(&g).await.expect("the next tick");
    assert_eq!(summary.backlog_size_before(), 0, "the drain does nothing");
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    assert_eq!(audit_total(pool).await, audits, "nothing is written");
    assert_eq!(node_mode(pool).await, mode);
    assert_eq!(row_state(pool, first).await, RMR);
    assert_eq!(row_state(pool, second).await, RMR);
}

/// Both entrances of the ruling refuse it alike — the command line (exit 65, the reason on
/// stderr) and the admin page (409, in plain words, the command's sentence shown) — and a
/// refused ruling is recorded as today: no `OPERATOR_COMPLETION` row, nothing changed (the
/// page's call leaves its `OPERATOR_ACTION` row with exit code 65). CRAFTED ledger (the
/// operator-action harness: a held online document and a detached shift row inserted by hand —
/// the refusal is decided before anything else is read).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_entrances_refuse_a_not_accepted_offline_ruling_across_shifts_in_their_words() {
    use operator_actions_common as oac;
    let request = || ActionRequest::ResolveOperatorPending {
        fiscal_number: oac::FN.into(),
        reservation_id: oac::RES_HEX.into(),
        resolution: "not-accepted-offline".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    };
    for via_page in [false, true] {
        let stand = oac::stand(false).await;
        oac::seed_pending(&stand.pool).await;
        sqlx::query(
            "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
               cash_balance_kop, opened_by_cashier_id) \
             VALUES (?, ?, 1, 'CLOSING_LOCAL_PENDING_DRAIN', 'OFFLINE', 0, 'cashier-a')",
        )
        .bind(vec![0x5Du8; 16])
        .bind(oac::FN)
        .execute(&stand.pool)
        .await
        .unwrap();
        if via_page {
            let service = oac::Service::start(&stand, false).await;
            let router = service.admin_router();
            let (cookie, csrf) = oac::sign_in(&router).await;
            let r = admin_ui_common::send(
                &router,
                admin_ui_common::post(
                    &format!("/kasa/{}/obsluhovuvannia/resolve-operator-pending", oac::FN),
                    Some(&cookie),
                    &[
                        ("reservation_id", oac::RES_HEX),
                        ("resolution", "not-accepted-offline"),
                        ("csrf", &csrf),
                        ("confirm", "1"),
                    ],
                ),
            )
            .await;
            service.stop().await;
            assert_eq!(r.status.as_u16(), 409, "{}", r.body);
            assert!(
                r.body.contains(
                    "На касі є зміна, закрита офлайн і ще не доставлена, після якої відкрито \
                     наступну: рішення «не прийнято» тут недоступне, зверніться до підтримки."
                ),
                "{}",
                r.body
            );
            assert!(
                r.body.contains("not built across a shift boundary"),
                "the command's own sentence is shown: {}",
                r.body
            );
            let calls = oac::rows(&stand.pool, "OPERATOR_ACTION").await;
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert!(calls[0].2.contains("\"exit_code\":65"), "{calls:?}");
        } else {
            let report = run_command(&stand.config_path, request(), None).await;
            assert_eq!(report.exit_code, 65, "{report:?}");
            assert!(
                report
                    .stderr
                    .iter()
                    .any(|l| l.contains("not built across a shift boundary")),
                "{report:?}"
            );
        }
        assert!(oac::rows(&stand.pool, "OPERATOR_COMPLETION")
            .await
            .is_empty());
        assert_eq!(oac::mode(&stand.pool).await, "STOP_MODE");
        assert_eq!(oac::doc_state(&stand.pool).await, "SENDING");
    }
}

// ─── 7. the drain guard, the release, the boot ──────────────────────────────

/// The drain does nothing while a detached shift is in manual reconciliation, even when the
/// current one is not: no send, no row, the session not even DRAINING. CRAFTED ledger (one
/// UPDATE): the write path never leaves a detached shift in manual reconciliation beside a
/// current shift that is not — the escalation moves them together.
#[tokio::test]
async fn the_drain_does_nothing_while_a_detached_shift_is_in_manual_reconciliation() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    link_back(&g).await;
    sqlx::query("UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION' WHERE shift_id = ?")
        .bind(first.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    let before = ledger(pool).await;

    let summary = drain_tick(&g).await.expect("the tick");
    assert_eq!(
        (summary.backlog_size_before(), summary.finalized()),
        (0, false)
    );
    assert_eq!(g.tax.sends(), 0, "nothing is sent");
    assert_eq!(ledger(pool).await, before, "nothing is written");
    assert_eq!(session_states(pool).await, vec!["OPEN".to_string()]);
    assert_eq!(row_state(pool, second).await, "OPENED_LOCAL_PENDING_DRAIN");
}

/// The release after a ruling (a senior cashier's Z on a shift in manual reconciliation) is
/// refused while the register has a detached shift — `SHIFT_RELEASE_DETACHED_SHIFT_PRESENT`,
/// nothing changed but the `SHIFT_RELEASE_REFUSED` row, nothing sent. CRAFTED ledger: a register
/// ruled `NotAcceptedOffline` through the real path (online shift, offline sales, the session's
/// BEGIN refused `-5`), then a detached shift row inserted by hand — the state cannot be
/// produced through the write path (the ruling is refused while a detached shift exists).
#[tokio::test]
async fn the_release_after_a_ruling_is_refused_while_a_detached_shift_exists() {
    let g = gateway(Seam::Closed, false).await;
    let pool = g.app.db();
    set_senior(pool, CASHIER_A).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(0);
    drain_tick(&g).await.expect("the drain tick");
    assert_eq!(
        node_mode(pool).await,
        "STOP_MODE",
        "fixture: the BEGIN refused"
    );
    let rid = pending_reservation(pool).await;
    prro::admin::resolve_operator_pending(pool, FN, rid, OperatorResolution::NotAcceptedOffline)
        .await
        .expect("fixture: the ruling, no detached shift yet");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture: ruled");
    assert_eq!(projection(pool).await.0, RMR, "fixture");
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
           cash_balance_kop, opened_by_cashier_id) \
         VALUES (?, ?, 1, 'REQUIRES_MANUAL_RECONCILIATION', 'OFFLINE', 0, ?)",
    )
    .bind(vec![0x6Eu8; 16])
    .bind(FN)
    .bind(CASHIER_A)
    .execute(pool)
    .await
    .unwrap();
    let refused_before = audit_rows(pool, "SHIFT_RELEASE_REFUSED").await.len();
    let shifts_before = shift_rows(pool).await;
    let sends = g.tax.sends();

    let z = drive(&g, CASHIER_A, "Z_REPORT", "senior-z", NO_GOODS).await;
    assert_eq!(
        z.status_and_code(),
        (422, "SHIFT_RELEASE_DETACHED_SHIFT_PRESENT"),
        "{z:?}"
    );
    assert_eq!(shift_rows(pool).await, shifts_before, "no shift moved");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(g.tax.sends(), sends, "no Z is sent");
    let refused = audit_rows(pool, "SHIFT_RELEASE_REFUSED").await;
    assert_eq!(refused.len(), refused_before + 1);
    assert_eq!(
        refused.last().unwrap().1["code"],
        "SHIFT_RELEASE_DETACHED_SHIFT_PRESENT"
    );
    assert!(
        audit_rows(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION")
            .await
            .is_empty()
    );
}

/// Boot SW-2: a detached shift whose Z is dead can never close — an orphan like a current one;
/// the register is escalated as a whole (both shifts in manual reconciliation, a
/// `BOOT_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL` row per shift). CRAFTED ledger (the Z set
/// CANCELLED by hand): unreachable through the write path once the `NotAcceptedOffline` ruling
/// is refused across a shift boundary.
#[tokio::test]
async fn boot_sweep_sw2_escalates_a_detached_shift_whose_z_is_dead() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    let (z_doc, _) = doc_of(pool, "a-z-1").await;
    sqlx::query("UPDATE fiscal_documents SET state = 'CANCELLED' WHERE document_id = ?")
        .bind(&z_doc)
        .execute(pool)
        .await
        .unwrap();

    start(&g).await;

    assert_eq!(
        row_state(pool, first).await,
        RMR,
        "the orphaned detached shift"
    );
    assert_eq!(
        row_state(pool, second).await,
        RMR,
        "the current shift with it"
    );
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(second)));
    let rows = audit_rows(pool, "BOOT_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL").await;
    let entities: Vec<&str> = rows.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(entities, vec![hex(second).as_str(), hex(first).as_str()]);
    let z_hex: String = z_doc.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        rows[0].1["document_id"],
        z_hex.as_str(),
        "the dead Z is the anchor"
    );
}

/// A boot of an OFFLINE register holding a detached shift moves no shift row and writes no row
/// about a shift; once the link is back the drain still finalizes and closes it.
#[tokio::test]
async fn a_boot_of_an_offline_register_with_a_detached_shift_moves_no_shift() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    let shifts_before = shift_rows(pool).await;
    let shift_audits = shift_audit_count(pool).await;

    start(&g).await;

    assert_eq!(shift_rows(pool).await, shifts_before, "no shift moved");
    assert_eq!(
        shift_audit_count(pool).await,
        shift_audits,
        "no row about a shift"
    );
    assert_eq!(node_mode(pool).await, "OFFLINE");

    link_back(&g).await;
    assert_eq!(ticks(&g, 1).await, vec![(6, 6, true)]);
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
}

/// A boot of a register stopped across a shift boundary (STOP_MODE after a reject) moves no
/// shift row and writes no row about a shift.
#[tokio::test]
async fn a_boot_of_a_register_stopped_across_shifts_moves_no_shift() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    stopped_across_shifts(&g, 2).await;
    let shifts_before = shift_rows(pool).await;
    let shift_audits = shift_audit_count(pool).await;

    start(&g).await;

    assert_eq!(shift_rows(pool).await, shifts_before, "no shift moved");
    assert_eq!(
        shift_audit_count(pool).await,
        shift_audits,
        "no row about a shift"
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert!(shifts_before.iter().all(|(_, state)| state == RMR));
}
