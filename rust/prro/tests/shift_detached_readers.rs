//! A new shift during a long outage ("variant A", design 2026-12-20), slice 4: every reader of
//! "the register's shift" is exact beside a DETACHED shift — a shift closed offline
//! (`CLOSING_LOCAL_PENDING_DRAIN`, or `REQUIRES_MANUAL_RECONCILIATION` after a stop) that is not
//! the register's current one, made here by the slice-2 detaching open behind the TEST-ONLY seam
//! (a production build cannot open it).
//!
//! The rule: a reader that means "the register's shift" reads the CURRENT shift; a reader that
//! means "is the register quiet" counts EVERY not-closed row, detached ones in manual
//! reconciliation included; nothing depends on the order SQLite returns two rows in; a register
//! without a detached shift answers exactly as before. One group per item of the slice:
//!
//! 1. the NC-03 rebuild of a lost `node_state` names the newest not-closed shift and lists every
//!    one; 2. the settings guards name the current shift's state; 3. the oracle's cash anchor
//!    checks the current shift against a walk that hands on the detached drawers; 4. the
//!    cashier-key guards count a detached shift in manual reconciliation; 5. the registry reload
//!    uses the same guard; 6. the update's ledger lists a register once; 7. a cashier's detached
//!    shift on another register refuses his offline open; 8. the session BEGIN is found across a
//!    detached shift (pins); 9. an ordinary open beside a detached shift is refused; 10. the
//!    status, the admin pages and the telemetry say how many detached shifts there are.
//!
//! Through the REAL ingress core (`handle_command`), the production binding and write path, the
//! real drain / boot / admin / status entries, over a stub tax service. Made-up registers and
//! names. A crafted-ledger test says so: its state cannot be produced through the write path.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use prro::app::App;
use prro::cashier_keys::{self, ChangeError, Lease, Refusal};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::{self, Violation};
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, ShiftId};
use prro::db::repositories::shifts;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::runtime::registry_reload::{fingerprint, reload_and_publish, Reloader};
use prro::services::cash_ledger::reconcile_opening_anchor;
use prro::services::offline_sync::backlog_drain::DrainSummary;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::{boot_phase, ReconcileGuard, RuntimeView};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

/// Invented register numbers.
const FN: &str = "4000005341";
const FN_OTHER: &str = "4000005342";
const CASHIER_A: &str = "cashier-a";
const CASHIER_B: &str = "cashier-b";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";
const CLPD: &str = "CLOSING_LOCAL_PENDING_DRAIN";
const OLPD: &str = "OPENED_LOCAL_PENDING_DRAIN";
const CLOSING_IN_FLIGHT: &str = "SHIFT_CLOSING_IN_FLIGHT";
const DETACHED_LINE: &str = "Закриті офлайн зміни, ще не передані до податкової: 1";

// ─── the tax service: accepts every document, unless told otherwise ──────────

/// Accepts every send: an offline document keeps the offline number it was issued with, an
/// online one gets a fresh number; `lastChk` answers the last one accepted. The send with a given
/// number (0-based, every send counted) is refused `-5` on demand.
struct TaxService {
    sends: AtomicUsize,
    last_id: Mutex<Option<String>>,
    reject_send: Mutex<Option<usize>>,
}

impl TaxService {
    fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
    /// Refuse (`-5`) the send `ahead` sends from now (0 = the next one).
    fn reject_send_in(&self, ahead: usize) {
        *self.reject_send.lock().unwrap() = Some(self.sends() + ahead);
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

// ─── the gateway: FN and FN_OTHER, both cashiers on each ─────────────────────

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

struct Gateway {
    cfg: AppConfig,
    app: App,
    wp: Arc<dyn WritePathEntry>,
    tax: Arc<TaxService>,
    /// The databases' directory, removed when the test ends (declared last: dropped last).
    _dir: tempfile::TempDir,
}

/// The gateway with the slice-2 seam OPEN (the detaching open admitted offline); `carry` — FN's
/// cash between shifts is carried (else reset).
async fn gateway(carry: bool) -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("detached_readers.db");
    let db_path = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8446\"\n"
    );
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    let app = App::boot(cfg.clone()).await.unwrap();
    for fiscal_number in [FN, FN_OTHER] {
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
        for cashier in [CASHIER_A, CASHIER_B] {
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
    });
    let dps: Arc<dyn DpsChannel> = tax.clone();
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db");
    let binding = InlineWritePath::new(app.clone(), Arc::new(registry));
    let wp: Arc<dyn WritePathEntry> = Arc::new(binding.with_shift_open_beside_closing());
    Gateway {
        cfg,
        app,
        wp,
        tax,
        _dir: dir,
    }
}

#[derive(Debug)]
struct Answer {
    status: u16,
    code: String,
    message: String,
    other: Option<String>,
}

impl Answer {
    fn status_and_code(&self) -> (u16, &str) {
        (self.status, self.code.as_str())
    }
}

const NO_GOODS: &str = r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#;
const CASH_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;

async fn drive_on(
    g: &Gateway,
    fiscal_number: &str,
    cashier: &str,
    command: &str,
    idem: &str,
    payload: &str,
) -> Answer {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{fiscal_number}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{cashier}","department":null,"return_check_number":null,"payload":{payload}}}"#
    );
    let cmd: CanonicalCommand = serde_json::from_str(&body).expect("parse wire command");
    let resp = handle_command(
        &cmd,
        fiscal_number,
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
        "TRACE {fiscal_number} {command} {idem} by {cashier} -> {} {} {}",
        answer.status, answer.code, answer.message
    );
    answer
}

async fn drive(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) -> Answer {
    drive_on(g, FN, cashier, command, idem, payload).await
}

/// An issued offline document: 200 with OFFLINE_LOCAL_ACK.
fn issued_offline(a: &Answer) -> bool {
    a.status_and_code() == (200, "OFFLINE_LOCAL_ACK")
}

/// Drive a document on FN that must be issued offline (a fixture step).
async fn issue(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    let answer = drive(g, cashier, command, idem, payload).await;
    assert!(issued_offline(&answer), "{command} {idem}: {answer:?}");
}

async fn go_offline_on(g: &Gateway, fiscal_number: &str, codes: usize) {
    prro::admin::go_offline(g.app.db(), fiscal_number, "the link is lost")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..codes)
        .map(|i| format!("READERS-{fiscal_number}-{i}"))
        .collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), fiscal_number, &codes)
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
    assert_eq!(node_mode(g.app.db()).await, "GOING_ONLINE", "fixture");
}

/// One drain tick, as the supervisor's drain runs it.
async fn drain_tick(g: &Gateway) -> DrainSummary {
    let ctx = det_signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let ran = g.app.drain_offline_backlog_with(FN, &view).await;
    eprintln!("TRACE drain tick: {ran:?}");
    ran.expect("a drain tick")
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

/// The stored cash of a shift row — its opening until it closes.
async fn row_cash(pool: &SqlitePool, id: ShiftId) -> i64 {
    sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
        .bind(id.as_bytes().to_vec())
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn set_row_state(pool: &SqlitePool, id: ShiftId, state: &str) {
    sqlx::query("UPDATE shifts SET state = ? WHERE shift_id = ?")
        .bind(state)
        .bind(id.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
}

async fn set_row_cash(pool: &SqlitePool, id: ShiftId, kop: i64) {
    sqlx::query("UPDATE shifts SET cash_balance_kop = ? WHERE shift_id = ?")
        .bind(kop)
        .bind(id.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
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

/// Everything an open could have minted on `fiscal_number`: (documents, next lnd, consumed
/// codes, shift rows).
async fn footprint(pool: &SqlitePool, fiscal_number: &str) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT \
           (SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?1), \
           (SELECT next_lnd FROM node_state WHERE fiscal_number = ?1), \
           (SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?1 \
              AND consumed_at IS NOT NULL), \
           (SELECT COUNT(*) FROM shifts WHERE fiscal_number = ?1)",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn begins(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The payload of the one row of `event`.
async fn payload_of(pool: &SqlitePool, event: &str) -> (String, serde_json::Value) {
    let text: String = sqlx::query_scalar(
        "SELECT COALESCE(event_payload_json, '{}') FROM audit_log WHERE event_type = ?",
    )
    .bind(event)
    .fetch_one(pool)
    .await
    .unwrap();
    let value = serde_json::from_str(&text).unwrap();
    (text, value)
}

fn anchor_drifts(violations: &[Violation]) -> Vec<&Violation> {
    violations
        .iter()
        .filter(|v| matches!(v, Violation::CashAnchorDrift { .. }))
        .collect()
}

// ─── fixtures ────────────────────────────────────────────────────────────────

/// Day one offline: cashier A opens shift 1, sells 15.00 for cash, closes it with an offline Z;
/// cashier B opens shift 2 beside it (the detaching open) and sells 15.00 for cash. Returns
/// (shift 1, shift 2): shift 1 detached (`CLOSING_LOCAL_PENDING_DRAIN`), shift 2 current
/// (`OPENED_LOCAL_PENDING_DRAIN`). Six offline documents: BEGIN, open, sale, Z, open, sale.
async fn two_shifts(g: &Gateway) -> (ShiftId, ShiftId) {
    let pool = g.app.db();
    go_offline_on(g, FN, 24).await;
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
        (OLPD.to_string(), Some(second)),
        "fixture: shift 2 current"
    );
    (first, second)
}

/// [`two_shifts`], the link back, and a drain whose send `reject_at` (2 = shift 1's sale) the tax
/// service refuses `-5`: the register stops with both shifts in manual reconciliation (slice 3).
async fn stopped_across_shifts(g: &Gateway, reject_at: usize) -> (ShiftId, ShiftId) {
    let shifts = two_shifts(g).await;
    link_back(g).await;
    g.tax.reject_send_in(reject_at);
    let ran = drain_tick(g).await;
    assert!(!ran.finalized());
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: stopped");
    assert_eq!(row_state(pool, shifts.0).await, RMR, "fixture");
    assert_eq!(row_state(pool, shifts.1).await, RMR, "fixture");
    assert_eq!(projection(pool).await, (RMR.to_string(), Some(shifts.1)));
    shifts
}

/// The node state of FN deleted — the NC-03 case (a lost `node_state` beside a surviving ledger),
/// CRAFTED: no move of the gateway deletes it — and the start that rebuilds it BLOCKED.
async fn lose_node_state_and_start(pool: &SqlitePool) {
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let outcome = boot_phase::run_boot_reconciliation(
        &ReconcileGuard::for_integration_test_only(),
        pool,
        FN,
        None,
    )
    .await
    .expect("the start succeeds");
    assert!(
        matches!(
            outcome,
            boot_phase::BranchOutcome::BlockedLedgerWithoutNodeState
        ),
        "{outcome:?}"
    );
}

// ─── 1. the NC-03 rebuild names the newest not-closed shift and lists them all ─

/// The node state lost (crafted) while shift 1 is detached beside shift 2: the BLOCKED row names
/// the newest not-closed shift as `surviving_open_shift` — shift 2, the working one, whatever order
/// SQLite returns the rows in — and lists EVERY row not closed, oldest first, under
/// `shifts_not_closed`.
#[tokio::test]
async fn nc03_names_the_working_shift_and_lists_every_not_closed_one_beside_a_detached_shift() {
    let g = gateway(false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    lose_node_state_and_start(pool).await;

    let (_, payload) = payload_of(pool, "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED").await;
    assert_eq!(
        payload["surviving_open_shift"],
        serde_json::json!({ "shift_id": hex(second), "state": OLPD }),
        "{payload}"
    );
    assert_eq!(
        payload["shifts_not_closed"],
        serde_json::json!([
            { "shift_id": hex(first), "state": CLPD },
            { "shift_id": hex(second), "state": OLPD },
        ]),
        "{payload}"
    );
}

/// Pin — a register without a detached shift: the same rebuild writes the payload it always did,
/// no `shifts_not_closed` key, the one shift surfaced.
#[tokio::test]
async fn nc03_payload_of_a_register_without_a_detached_shift_is_unchanged() {
    let g = gateway(false).await;
    let pool = g.app.db();
    go_offline_on(&g, FN, 8).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    let only = current(pool).await;
    lose_node_state_and_start(pool).await;

    let (text, payload) = payload_of(pool, "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED").await;
    assert!(!text.contains("shifts_not_closed"), "{text}");
    let mut keys: Vec<&str> = payload
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = vec![
        "branch",
        "fiscal_number",
        "mac_seed_projected",
        "max_ledger_lnd",
        "rationale",
        "recovered_next_lnd",
        "surviving_open_shift",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    assert_eq!(
        payload["surviving_open_shift"],
        serde_json::json!({ "shift_id": hex(only), "state": OLPD })
    );
}

// ─── 2. the settings guards name the current shift ───────────────────────────

/// Shift 1 detached beside shift 2: the refusal of a tax-rate change names the CURRENT shift's
/// state, not the detached one's (the shared read `unclosed_shift_state_for_fn`). With the
/// current shift closed (crafted: B closed by hand, A still detached) the newest not-closed row
/// is named.
#[tokio::test]
async fn the_settings_guard_names_the_current_shift_beside_a_detached_one() {
    let g = gateway(false).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    assert_eq!(
        shifts::unclosed_shift_state_for_fn(pool, FN).await.unwrap(),
        Some(OLPD.to_string())
    );
    let refused =
        prro::admin_w4_z0::update_tax_rate(pool, g.app.db_secure(), FN, 1, None, None, None).await;
    match refused {
        Err(prro::admin_w4_z0::CfgAdminError::TaxChangeWithShiftNotClosed(f, state)) => {
            assert_eq!((f.as_str(), state.as_str()), (FN, OLPD))
        }
        other => panic!("{other:?}"),
    }

    // CRAFTED (no move of the write path closes the current shift beside a detached one).
    set_row_state(pool, second, "CLOSED").await;
    assert_eq!(
        shifts::unclosed_shift_state_for_fn(pool, FN).await.unwrap(),
        Some(CLPD.to_string()),
        "the current shift closed: the newest not-closed row, shift {}",
        hex(first)
    );
}

// ─── 3. the oracle's cash anchor beside a detached shift ─────────────────────

/// (a) Under CARRY shift 1 moved cash (a 15.00 sale) and closed offline; shift 2 opened with
/// that drawer. The check is of the CURRENT shift (2), against a walk that hands on shift 1's
/// drawer: `(1500, 1500)`, no drift.
#[tokio::test]
async fn carry_the_current_shift_is_checked_against_the_detached_drawer_no_drift() {
    let g = gateway(true).await;
    let pool = g.app.db();
    let (_, second) = two_shifts(&g).await;
    assert_eq!(row_cash(pool, second).await, 1_500, "fixture: the carry");
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((1_500, 1_500))
    );
    assert!(anchor_drifts(&invariant_scan::scan(pool).await.unwrap()).is_empty());
}

/// (b) The same with shift 1 in manual reconciliation — CRAFTED: since slice 3 a stop moves every
/// not-closed shift at once, so a detached shift in manual reconciliation beside a current shift
/// that is not cannot be produced through the write path. Still no drift.
#[tokio::test]
async fn carry_a_detached_shift_in_manual_reconciliation_hands_on_its_drawer_no_drift() {
    let g = gateway(true).await;
    let pool = g.app.db();
    let (first, _) = two_shifts(&g).await;
    set_row_state(pool, first, RMR).await;
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((1_500, 1_500))
    );
    assert!(anchor_drifts(&invariant_scan::scan(pool).await.unwrap()).is_empty());
}

/// (c) Shift 2's stored opening tampered by 1 kop: drift reported with the right pair — the
/// re-derived 1500 against the stored 1499.
#[tokio::test]
async fn carry_a_tampered_opening_of_the_current_shift_is_drift() {
    let g = gateway(true).await;
    let pool = g.app.db();
    let (_, second) = two_shifts(&g).await;
    set_row_cash(pool, second, 1_499).await;
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((1_500, 1_499))
    );
    let violations = invariant_scan::scan(pool).await.unwrap();
    assert_eq!(
        anchor_drifts(&violations),
        vec![&Violation::CashAnchorDrift {
            fiscal_number: FN.to_string(),
            stored: 1_499,
            re_derived: 1_500,
        }]
    );
}

/// (d) Two detached shifts in a row: shift 2 sold 15.00 too and closed offline, shift 3 opened
/// beside it with 30.00. The walk hands on shift 1's drawer to shift 2 and shift 2's to shift 3.
#[tokio::test]
async fn carry_two_detached_shifts_in_a_row_chain_their_drawers() {
    let g = gateway(true).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    issue(&g, CASHIER_B, "Z_REPORT", "b-z-2", NO_GOODS).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-3", NO_GOODS).await;
    let third = current(pool).await;
    assert_eq!(detached(pool).await, vec![first, second], "fixture");
    assert_eq!(row_cash(pool, third).await, 3_000, "fixture: the carry");
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((3_000, 3_000))
    );
    set_row_cash(pool, third, 1_500).await;
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((3_000, 1_500)),
        "an opening that dropped shift 2's drawer is drift"
    );
}

/// (e) RESET: shift 2 opened with nothing, though shift 1 moved cash — no drift; an opening of
/// 1 kop is drift against 0.
#[tokio::test]
async fn reset_the_current_shift_beside_a_detached_one_opens_with_nothing() {
    let g = gateway(false).await;
    let pool = g.app.db();
    let (_, second) = two_shifts(&g).await;
    assert_eq!(row_cash(pool, second).await, 0, "fixture: reset");
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((0, 0))
    );
    set_row_cash(pool, second, 1).await;
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((0, 1))
    );
}

// ─── 4. the cashier-key guards count a detached shift in manual reconciliation ─

/// After a stop across the shifts (slice 3: both in manual reconciliation; shift 2, B's, is the
/// current one): cashier A — whose shift 1 is detached in manual reconciliation — has a shift
/// open on the register, so he can be neither removed nor have his key switched; B as before.
#[tokio::test]
async fn the_opener_of_a_detached_shift_in_manual_reconciliation_still_has_a_shift_open() {
    let g = gateway(false).await;
    let pool = g.app.db();
    stopped_across_shifts(&g, 2).await;
    assert!(cashier_keys::has_open_shift_opened_by(pool, FN, CASHIER_A)
        .await
        .unwrap());
    assert!(cashier_keys::has_open_shift_opened_by(pool, FN, CASHIER_B)
        .await
        .unwrap());
    assert!(cashier_keys::register_shift_open(pool, FN).await.unwrap());
    let removed =
        cashier_keys::remove_cashier(pool, g.app.db_secure(), FN, CASHIER_A, Lease::Held, None)
            .await;
    assert!(
        matches!(
            removed,
            Err(ChangeError::Refused(Refusal::OpenShift { .. }))
        ),
        "{removed:?}"
    );
}

/// CRAFTED — the current shift closed beside a detached shift in manual reconciliation (no move
/// of the write path does that; slice 4 item 9 refuses what could follow): the register is not
/// quiet — `register_shift_open` (the primary change, the registry reload) and A's guard say so.
#[tokio::test]
async fn a_detached_shift_in_manual_reconciliation_keeps_the_register_not_quiet() {
    let g = gateway(false).await;
    let pool = g.app.db();
    let (_, second) = stopped_across_shifts(&g, 2).await;
    set_row_state(pool, second, "CLOSED").await;
    sqlx::query("UPDATE node_state SET shift_state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    assert!(cashier_keys::register_shift_open(pool, FN).await.unwrap());
    assert!(cashier_keys::has_open_shift_opened_by(pool, FN, CASHIER_A)
        .await
        .unwrap());
    assert!(!cashier_keys::has_open_shift_opened_by(pool, FN, CASHIER_B)
        .await
        .unwrap());
}

/// Pin — a register without a detached shift answers as before: its current shift stopped in
/// manual reconciliation counts for its opener and the register, not for another cashier; FN_OTHER
/// (never opened) is quiet.
#[tokio::test]
async fn the_cashier_key_guards_of_a_register_without_a_detached_shift_are_unchanged() {
    let g = gateway(false).await;
    let pool = g.app.db();
    go_offline_on(&g, FN, 8).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    issue(&g, CASHIER_A, "SELL", "a-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(2);
    drain_tick(&g).await;
    assert_eq!(projection(pool).await.0, RMR, "fixture: stopped");
    assert!(detached(pool).await.is_empty(), "fixture");
    assert!(cashier_keys::has_open_shift_opened_by(pool, FN, CASHIER_A)
        .await
        .unwrap());
    assert!(!cashier_keys::has_open_shift_opened_by(pool, FN, CASHIER_B)
        .await
        .unwrap());
    assert!(cashier_keys::register_shift_open(pool, FN).await.unwrap());
    assert!(!cashier_keys::register_shift_open(pool, FN_OTHER)
        .await
        .unwrap());
    assert!(
        !cashier_keys::has_open_shift_opened_by(pool, FN_OTHER, CASHIER_A)
            .await
            .unwrap()
    );
}

// ─── 5. the registry reload uses the same guard ──────────────────────────────

/// A loader whose certificate per cashier the test decides.
#[derive(Default)]
struct Keys {
    certs: Mutex<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let cert = self
            .certs
            .lock()
            .unwrap()
            .get(operator_id)
            .cloned()
            .unwrap_or_else(|| operator_id.as_bytes().to_vec());
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(operator_id.to_string(), [7u8; 32], cert);
        Ok(ctx)
    }
}

/// The service's registry watch, after the primary cashier's key was replaced, on a register whose
/// projection says `CLOSED` — and, when `with_detached`, that still holds a detached shift
/// (CRAFTED: a row closing in the drain that is not current, as a rebuilt projection would leave
/// it; nothing in the write path produces it). Returns `(taken, deferred)`.
async fn reload_after_a_key_change(with_detached: bool) -> (Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("r.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8447\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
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
    .unwrap();
    prro::db::repositories::node_state::upsert_initial(
        app.db(),
        FN,
        NodeMode::Offline,
        ShiftState::Closed,
        1,
    )
    .await
    .unwrap();
    let key_path = dir.path().join("primary.dat");
    std::fs::write(&key_path, b"key").unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER_A.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: key_path.display().to_string(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode"),
        },
    )
    .await
    .unwrap();
    if with_detached {
        sqlx::query(
            "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
               opened_by_cashier_id) \
             VALUES (?, ?, 'CLOSING_LOCAL_PENDING_DRAIN', 'OFFLINE', 0, ?)",
        )
        .bind(vec![0x5Du8; 16])
        .bind(FN)
        .bind(CASHIER_A)
        .execute(app.db())
        .await
        .unwrap();
    }
    let keys = Arc::new(Keys::default());
    let channel: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::new(Err(
        DpsError::Transport("not used".into()),
    )));
    let built_from = fingerprint(&app).await.unwrap();
    let first =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), channel.clone(), keys.as_ref())
            .await
            .unwrap();
    let (publisher, live) = registry_channel(Arc::new(first));
    keys.certs
        .lock()
        .unwrap()
        .insert(CASHIER_A.to_string(), b"the replaced key".to_vec());
    let reloader = Reloader {
        endpoint: "http://127.0.0.1:1".into(),
        dps: channel,
        test_route: None,
        loader: keys.clone(),
        known_at_start: [FN.to_string()].into_iter().collect(),
        every: Duration::from_secs(5),
        built_from: Some(built_from),
    };
    let done = reload_and_publish(&app, &reloader, &live, &publisher)
        .await
        .unwrap();
    (done.taken, done.deferred)
}

#[tokio::test]
async fn the_registry_reload_defers_a_key_change_while_a_detached_shift_is_not_delivered() {
    assert_eq!(
        reload_after_a_key_change(true).await,
        (vec![], vec![FN.to_string()]),
        "deferred: the register holds a shift closed offline, not yet delivered"
    );
    // Pin — the same register without it: the change is taken, as before.
    assert_eq!(
        reload_after_a_key_change(false).await,
        (vec![FN.to_string()], vec![])
    );
}

// ─── 6. the update's ledger lists a register once ────────────────────────────

/// Shift 1 detached beside shift 2: the release decision's ledger names FN ONCE, with its current
/// shift's state; a normal release still waits for it.
#[tokio::test]
async fn the_update_ledger_lists_a_register_with_a_detached_shift_once() {
    use prro::update::decision::{decide, read_ledger, Decision, Snapshot};
    let g = gateway(false).await;
    let pool = g.app.db();
    two_shifts(&g).await;
    let ledger = read_ledger(pool).await.unwrap();
    assert_eq!(
        ledger.unclosed_shifts,
        vec![(FN.to_string(), OLPD.to_string())]
    );
    let decision = decide(
        prro::update::manifest::Urgency::Normal,
        &Snapshot::of(0, 0, ledger),
    );
    assert_eq!(
        decision,
        Decision::WaitForShiftsToClose(vec![FN.to_string()])
    );
    assert_eq!(
        decision.reason().as_deref(),
        Some(format!("a normal update waits for every shift to close; open on: {FN}").as_str())
    );
}

// ─── 7. a cashier's detached shift on another register ───────────────────────

/// Cashier A's shift 1 on FN is detached (closed offline, not yet delivered; B's shift 2 is FN's
/// current one): A's offline open on FN_OTHER is refused `CASHIER_SHIFT_OPEN_ELSEWHERE` naming FN,
/// nothing minted there — the tax service still has his shift open until FN's drain delivers its
/// Z. B, whose shift is FN's current one, is refused as before.
#[tokio::test]
async fn a_cashier_whose_shift_is_detached_cannot_open_offline_on_another_register() {
    let g = gateway(false).await;
    let pool = g.app.db();
    two_shifts(&g).await;
    go_offline_on(&g, FN_OTHER, 8).await;
    let before = footprint(pool, FN_OTHER).await;

    let a = drive_on(&g, FN_OTHER, CASHIER_A, "SHIFT_OPEN", "other-a", NO_GOODS).await;
    assert_eq!(
        a.status_and_code(),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE"),
        "{a:?}"
    );
    assert_eq!(a.other.as_deref(), Some(FN));
    let b = drive_on(&g, FN_OTHER, CASHIER_B, "SHIFT_OPEN", "other-b", NO_GOODS).await;
    assert_eq!(
        b.status_and_code(),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE"),
        "{b:?}"
    );
    assert_eq!(b.other.as_deref(), Some(FN));
    assert_eq!(footprint(pool, FN_OTHER).await, before, "nothing minted");
}

/// The same after a stop: A's detached shift in manual reconciliation still refuses his offline
/// open on FN_OTHER.
#[tokio::test]
async fn a_cashier_whose_detached_shift_is_in_manual_reconciliation_cannot_open_elsewhere() {
    let g = gateway(false).await;
    let pool = g.app.db();
    stopped_across_shifts(&g, 2).await;
    go_offline_on(&g, FN_OTHER, 8).await;
    let before = footprint(pool, FN_OTHER).await;
    let a = drive_on(&g, FN_OTHER, CASHIER_A, "SHIFT_OPEN", "other-a", NO_GOODS).await;
    assert_eq!(
        a.status_and_code(),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE"),
        "{a:?}"
    );
    assert_eq!(a.other.as_deref(), Some(FN));
    assert_eq!(footprint(pool, FN_OTHER).await, before, "nothing minted");
}

/// Pin — the register's OWN detached shift does not block: cashier A, whose shift 1 on FN is
/// closing in the drain, opens FN's next shift himself (operator's decision 4).
#[tokio::test]
async fn the_registers_own_detached_shift_does_not_block_its_opener() {
    let g = gateway(false).await;
    let pool = g.app.db();
    go_offline_on(&g, FN, 12).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue(&g, CASHIER_A, "Z_REPORT", "a-z-1", NO_GOODS).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-2", NO_GOODS).await;
    assert_eq!(detached(pool).await, vec![first]);
    assert_eq!(projection(pool).await.0, OLPD);
}

// ─── 8. the session BEGIN across a detached shift (pins) ─────────────────────

/// The session opened in shift 1, shift 1 closed offline, shift 2 opened beside it: its sales
/// find the session's one BEGIN — no second one is minted.
#[tokio::test]
async fn the_session_begin_is_found_across_a_detached_shift_pin() {
    let g = gateway(false).await;
    let pool = g.app.db();
    two_shifts(&g).await;
    assert_eq!(begins(pool).await, 1);
    issue(&g, CASHIER_B, "SELL", "b-sell-3", CASH_SALE).await;
    assert_eq!(begins(pool).await, 1, "no second BEGIN");
}

/// The same with the BEGIN left resting below `OFFLINE_LOCAL_ACK` — CRAFTED (its state set by
/// hand: through the write path every later document, shift 1's Z included, needs it issued, so
/// it cannot rest so beside a detached shift): the sale in shift 2 is refused, nothing minted, no
/// second BEGIN — the BEGIN is found by its session's request id, not by the current shift.
#[tokio::test]
async fn a_stuck_session_begin_still_blocks_a_sale_beside_a_detached_shift_pin() {
    let g = gateway(false).await;
    let pool = g.app.db();
    two_shifts(&g).await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'SIGNED' \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    let before = footprint(pool, FN).await;
    let sale = drive(&g, CASHIER_B, "SELL", "b-sell-3", CASH_SALE).await;
    assert!(!issued_offline(&sale), "{sale:?}");
    assert_eq!(footprint(pool, FN).await, before, "nothing minted");
    assert_eq!(begins(pool).await, 1, "no second BEGIN");
}

// ─── 9. an ordinary open beside a detached shift is refused ──────────────────

/// Shifts 1 and 2 both closed offline and not delivered; the projection rebuilt as `CLOSED` with
/// no current shift — CRAFTED, as the NC-03 rebuild of a lost node state leaves it (no move of the
/// write path does that): an ORDINARY shift open, offline or online, is refused
/// `SHIFT_CLOSING_IN_FLIGHT` before anything is minted, nothing sent — it would open from the last
/// CLOSED row, dropping the detached drawers, beside undelivered shifts.
#[tokio::test]
async fn an_ordinary_shift_open_beside_detached_shifts_is_refused() {
    let g = gateway(true).await;
    let pool = g.app.db();
    let (first, second) = two_shifts(&g).await;
    issue(&g, CASHIER_B, "Z_REPORT", "b-z-2", NO_GOODS).await;
    sqlx::query(
        "UPDATE node_state SET shift_state = 'CLOSED', current_shift_id = NULL \
         WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(detached(pool).await, vec![first, second], "fixture");
    let before = footprint(pool, FN).await;

    let offline = drive(&g, CASHIER_A, "SHIFT_OPEN", "a-open-3", NO_GOODS).await;
    assert_eq!(
        offline.status_and_code(),
        (422, CLOSING_IN_FLIGHT),
        "{offline:?}"
    );
    assert_eq!(footprint(pool, FN).await, before, "nothing minted offline");

    sqlx::query("UPDATE node_state SET mode = 'ONLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let sends = g.tax.sends();
    let online = drive(&g, CASHIER_A, "SHIFT_OPEN", "a-open-3-online", NO_GOODS).await;
    assert_eq!(
        online.status_and_code(),
        (422, CLOSING_IN_FLIGHT),
        "{online:?}"
    );
    assert_eq!(footprint(pool, FN).await, before, "nothing minted online");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(projection(pool).await, ("CLOSED".to_string(), None));
}

// ─── 10. what people and programs are shown ──────────────────────────────────

fn status_json(s: &prro::runtime::ingress::dto::StatusResponse) -> serde_json::Value {
    serde_json::to_value(s).unwrap()
}

async fn status_of(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> prro::runtime::ingress::dto::StatusResponse {
    prro::runtime::ingress::server::build_status_at(
        pool,
        fiscal_number,
        None,
        &prro::services::time_budget::SystemClock,
    )
    .await
    .unwrap()
}

/// `GET /v1/status/:fn`'s answer: the number of detached shifts (`detached_shifts`); no attention
/// code for a detached shift that is only closing in the drain; the CURRENT shift's state as
/// `shift_state`. Shift 1 then in manual reconciliation beside a current shift that is not
/// (CRAFTED — since slice 3 a stop moves every shift at once): the register needs a person,
/// `SHIFT_REQUIRES_MANUAL_RECONCILIATION`, once.
#[tokio::test]
async fn the_status_says_how_many_detached_shifts_and_raises_their_manual_reconciliation() {
    let g = gateway(false).await;
    let pool = g.app.db();
    let (first, _) = two_shifts(&g).await;
    let s = status_of(pool, FN).await;
    assert_eq!(s.detached_shifts, 1);
    assert_eq!(s.shift_state, OLPD);
    assert_eq!(status_json(&s)["detached_shifts"], serde_json::json!(1));
    assert!(
        !s.attention
            .contains(&"SHIFT_REQUIRES_MANUAL_RECONCILIATION".to_string()),
        "{:?}",
        s.attention
    );

    set_row_state(pool, first, RMR).await;
    let s = status_of(pool, FN).await;
    assert_eq!(
        s.attention
            .iter()
            .filter(|c| *c == "SHIFT_REQUIRES_MANUAL_RECONCILIATION")
            .count(),
        1,
        "{:?}",
        s.attention
    );

    // A stop across the shifts: the projection raises the code, the detached shift does not add a
    // second one.
    let g = gateway(false).await;
    stopped_across_shifts(&g, 2).await;
    let s = status_of(g.app.db(), FN).await;
    assert_eq!(s.detached_shifts, 1);
    assert_eq!(
        s.attention
            .iter()
            .filter(|c| *c == "SHIFT_REQUIRES_MANUAL_RECONCILIATION")
            .count(),
        1,
        "{:?}",
        s.attention
    );
}

/// Pin — a register without a detached shift: the status answer carries no `detached_shifts` key
/// at all; its keys are exactly those of before.
#[tokio::test]
async fn the_status_of_a_register_without_a_detached_shift_is_unchanged() {
    let g = gateway(false).await;
    let pool = g.app.db();
    two_shifts(&g).await;
    let s = status_of(pool, FN_OTHER).await;
    assert_eq!(s.detached_shifts, 0);
    let text = serde_json::to_string(&s).unwrap();
    assert!(!text.contains("detached_shifts"), "{text}");
    let mut keys: Vec<String> = status_json(&s)
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort();
    let mut expected = vec![
        "schema_version",
        "fiscal_number",
        "fiscal_mode",
        "node_mode",
        "shift_state",
        "current_shift_id",
        "next_local_number",
        "next_z_report_number",
        "last_server_fiscal_no",
        "offline_session",
        "key_valid_to",
        "key_expiry_warning",
        "offline_backlog",
        "manual_reconciliation",
        "offline_codes_free",
        "offline_month_seconds_used",
        "offline_month_seconds_limit",
        "attention",
        // Always present (`null` when no restart waits): the update answers' own additive key.
        "pending_restart",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    // An answer of before (no key) reads as 0.
    let read: prro::runtime::ingress::dto::StatusResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(read, s);
}

/// The telemetry report: the register with a detached shift carries `detached_shifts: 1`; the
/// other register's line has no such key.
#[tokio::test]
async fn the_telemetry_report_carries_the_detached_shift_count_only_when_there_is_one() {
    let g = gateway(false).await;
    let pool = g.app.db();
    two_shifts(&g).await;
    let handle = prro::telemetry::TelemetryHandle::new(
        &g.cfg,
        Arc::new(tokio::sync::Notify::new()),
        chrono::Utc::now(),
    );
    let built = prro::telemetry::build::build(
        pool,
        prro::telemetry::build::Inputs {
            handle: &handle,
            level: 1,
            now: chrono::Utc::now(),
            refusals_before: &BTreeMap::new(),
            clock: None,
        },
    )
    .await
    .unwrap();
    let line = |fiscal_number: &str| {
        built
            .report
            .registers
            .iter()
            .find(|r| r.fiscal_number == fiscal_number)
            .cloned()
            .unwrap_or_else(|| panic!("no line for {fiscal_number}"))
    };
    assert_eq!(line(FN).detached_shifts, Some(1));
    assert_eq!(line(FN_OTHER).detached_shifts, None);
    let text = String::from_utf8(built.json.clone()).unwrap();
    assert_eq!(text.matches("\"detached_shifts\"").count(), 1, "{text}");
}

/// The admin pages say it in one plain line — the register page, the cashier console and the
/// diagnostics report — only when there is a detached shift. CRAFTED ledger (the console's stand:
/// a row closing in the drain that is not the current shift, inserted by hand).
#[tokio::test]
async fn the_admin_pages_show_the_detached_shift_line_only_when_there_is_one() {
    use admin_ui_common::{get, send};
    let stand = console_stand::stand().await;
    let (cookie, _) = console_stand::sign_in(&stand.router).await;
    let fiscal_number = console_stand::FN;
    let pages = [
        format!("/kasa/{fiscal_number}"),
        format!("/kasa/{fiscal_number}/konsol"),
        "/diahnostyka.txt".to_string(),
    ];
    for path in &pages {
        let r = send(&stand.router, get(path, Some(&cookie))).await;
        assert_eq!(r.status.as_u16(), 200, "{path}: {}", r.body);
        assert!(
            !r.body.contains("Закриті офлайн зміни"),
            "{path}: no line without a detached shift"
        );
    }
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
           opened_by_cashier_id) \
         VALUES (?, ?, 'CLOSING_LOCAL_PENDING_DRAIN', 'OFFLINE', 0, ?)",
    )
    .bind(vec![0x5Du8; 16])
    .bind(fiscal_number)
    .bind(console_stand::OPENER)
    .execute(stand.db())
    .await
    .unwrap();
    for path in &pages {
        let r = send(&stand.router, get(path, Some(&cookie))).await;
        assert_eq!(r.status.as_u16(), 200, "{path}: {}", r.body);
        assert_eq!(
            r.body.matches(DETACHED_LINE).count(),
            1,
            "{path}: {}",
            r.body
        );
    }
}
