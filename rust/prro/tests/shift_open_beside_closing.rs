//! A new shift during a long outage ("variant A", design 2026-12-20), slice 2: the admission of
//! an offline shift open beside the register's shift closing in the offline drain — the
//! DETACHING open — behind the TEST-ONLY seam `write_path::shift_beside_closing` (a production
//! build cannot open it; `shift_open_beside_closing_seam_pin.rs` pins that).
//!
//! The register is OFFLINE, its shift closed by an offline Z (`CLOSING_LOCAL_PENDING_DRAIN`,
//! waiting for the drain). With the seam closed the next shift is refused exactly as before
//! (`SHIFT_CLOSING_IN_FLIGHT`). With it open the next shift is opened beside the closing one —
//! by another cashier too (E50) — and becomes the register's current shift; the old one is
//! DETACHED (derived: CLPD and not current). Each condition of the open is a refusal that mints
//! nothing: online, the drain running, GOING_OFFLINE, the opener's shift open on another
//! register, too few offline codes (the close reserve of the shift it opens), the closing shift's
//! Z not in the register's open offline session, a row that is not the projection's. The opening
//! cash under CARRY is the closing shift's drawer (operator's decision 1), under RESET 0; the
//! 24 h count starts again at the new open. And what a drain does today with a session holding a
//! detached shift (slice 3 owns the drain; this pins today's answer, not a rule).
//!
//! Through the REAL ingress core (`handle_command`), the production binding and write path,
//! over a stub tax service that accepts everything. Made-up registers and names.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, ShiftId};
use prro::db::repositories::shifts::{self, TransitionOutcome};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::RuntimeView;
use prro::services::shift::transition;
use prro::services::time_budget::{compute_budgets_for_fn, SystemClock};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

/// Invented register numbers.
const FN: &str = "4000005321";
const FN_OTHER: &str = "4000005322";
const CASHIER_A: &str = "cashier-a";
const CASHIER_B: &str = "cashier-b";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const CLOSING_IN_FLIGHT: &str = "SHIFT_CLOSING_IN_FLIGHT";
const TOO_FEW_FOR_SHIFT: &str = "OFFLINE_CODES_TOO_FEW_FOR_SHIFT";
const DETACHED_AUDIT: &str = "SHIFT_DETACHED_PENDING_DRAIN";

// ─── the tax service: accepts every document ─────────────────────────────────

/// Accepts every send: an offline document keeps the offline number it was issued with, an
/// online one gets a fresh number; `lastChk` answers the last one accepted.
struct TaxService {
    sends: AtomicUsize,
    last_id: Mutex<Option<String>>,
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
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
    let db_path = dir.path().join("beside_closing.db");
    std::mem::forget(dir);
    let db_path = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8444\"\n"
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
    other: Option<String>,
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

fn service_out(kop: i64) -> String {
    format!(
        r#"{{"direction":"SALE","goods":[],"payments":[],"totals":{{"sale_kopecks":0,"return_kopecks":{kop}}}}}"#
    )
}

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

/// Drive a document that must be issued offline (a fixture step).
async fn issue(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    let answer = drive(g, cashier, command, idem, payload).await;
    assert!(issued_offline(&answer), "{command} {idem}: {answer:?}");
}

// ─── probes ──────────────────────────────────────────────────────────────────

async fn go_offline(g: &Gateway, codes: usize) {
    prro::admin::go_offline(g.app.db(), FN, "the link is lost")
        .await
        .expect("GO_OFFLINE");
    seed_codes(g, "DAY", codes).await;
}

async fn seed_codes(g: &Gateway, tag: &str, n: usize) {
    let codes: Vec<String> = (0..n).map(|i| format!("BESIDE-{tag}-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
}

fn shift_id(bytes: Vec<u8>) -> ShiftId {
    ShiftId::from_bytes(bytes.try_into().expect("16-byte shift id"))
}

fn hex(id: ShiftId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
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

async fn row_state(pool: &SqlitePool, id: ShiftId) -> String {
    sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
        .bind(id.as_bytes().to_vec())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(opened_by_cashier_id, cash_balance_kop, opening_cash_mode)` of a shift row.
async fn row_of(pool: &SqlitePool, id: ShiftId) -> (String, i64, String) {
    sqlx::query_as(
        "SELECT opened_by_cashier_id, cash_balance_kop, opening_cash_mode FROM shifts \
         WHERE shift_id = ?",
    )
    .bind(id.as_bytes().to_vec())
    .fetch_one(pool)
    .await
    .unwrap()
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

/// The shift the document of request `idem` is bound to.
async fn doc_shift(pool: &SqlitePool, idem: &str) -> Option<ShiftId> {
    let id: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT fd.shift_id FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_optional(pool)
    .await
    .unwrap();
    id.flatten().map(shift_id)
}

/// Everything an open could have minted on FN: (documents, next lnd, consumed codes, shift
/// rows, the projection).
async fn footprint(pool: &SqlitePool) -> (i64, i64, i64, i64, (String, Option<ShiftId>)) {
    let (docs, next_lnd, consumed, shift_rows): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
           (SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?1), \
           (SELECT next_lnd FROM node_state WHERE fiscal_number = ?1), \
           (SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?1 \
              AND consumed_at IS NOT NULL), \
           (SELECT COUNT(*) FROM shifts WHERE fiscal_number = ?1)",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    (docs, next_lnd, consumed, shift_rows, projection(pool).await)
}

async fn audit_rows(pool: &SqlitePool, event_type: &str, entity_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? AND entity_id = ?",
    )
    .bind(event_type)
    .bind(entity_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn set_mode(pool: &SqlitePool, mode: NodeMode) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode.as_str())
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// Day one offline: GO_OFFLINE with `codes` codes, cashier A opens the shift, sells (when
/// `sale`), and closes it with an offline Z — the shift is closing in the drain. Returns it.
async fn shift_closing_in_the_drain(g: &Gateway, codes: usize, sale: bool) -> ShiftId {
    go_offline(g, codes).await;
    let open = drive(g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    assert!(
        issued_offline(&open),
        "fixture: shift 1 opens offline: {open:?}"
    );
    if sale {
        let sell = drive(g, CASHIER_A, "SELL", "a-sell-1", CASH_SALE).await;
        assert!(
            issued_offline(&sell),
            "fixture: a sale in shift 1: {sell:?}"
        );
    }
    let z = drive(g, CASHIER_A, "Z_REPORT", "a-z-1", NO_GOODS).await;
    assert!(issued_offline(&z), "fixture: shift 1's offline Z: {z:?}");
    let (state, current) = projection(g.app.db()).await;
    assert_eq!(state, "CLOSING_LOCAL_PENDING_DRAIN", "fixture");
    current.expect("fixture: the closing shift is current")
}

// ─── the seam closed: today's refusal ────────────────────────────────────────

/// The seam closed (every production build): a shift open on a register whose shift is closing
/// in the drain is refused `SHIFT_CLOSING_IN_FLIGHT` offline and online — nothing minted, no code
/// drawn, the projection as it was. One code left (too few for a new shift): still today's
/// refusal, not the code rule's — the reserve judges a closing register only with the seam open.
#[tokio::test]
async fn with_the_seam_closed_a_shift_open_beside_a_closing_shift_is_refused_as_today() {
    let g = gateway(Seam::Closed, false).await;
    let pool = g.app.db();
    let closing = shift_closing_in_the_drain(&g, 4, false).await;
    let before = footprint(pool).await;

    let offline = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(
        offline.status_and_code(),
        (422, CLOSING_IN_FLIGHT),
        "{offline:?}"
    );
    assert_eq!(footprint(pool).await, before, "nothing minted offline");

    set_mode(pool, NodeMode::Online).await;
    let online = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open-online", NO_GOODS).await;
    assert_eq!(
        online.status_and_code(),
        (422, CLOSING_IN_FLIGHT),
        "{online:?}"
    );
    assert_eq!(footprint(pool).await, before, "nothing minted online");
    assert_eq!(
        row_state(pool, closing).await,
        "CLOSING_LOCAL_PENDING_DRAIN"
    );
    assert!(detached(pool).await.is_empty());
    assert!(audit_rows(pool, DETACHED_AUDIT, &hex(closing))
        .await
        .is_empty());
}

// ─── the seam open: the detaching open ───────────────────────────────────────

/// Shift 1 (cashier A): open, a sale, an offline Z — closing in the drain. Cashier B opens the
/// next shift: issued offline, the new shift `OPENED_LOCAL_PENDING_DRAIN` and current, shift 1
/// detached and untouched, the open bound to the new shift, `SHIFT_DETACHED_PENDING_DRAIN`
/// audited. B sells in it and closes it offline (two shifts closing, the second current); A
/// opens a third: both earlier shifts detached, in order. One offline session spans them all.
#[tokio::test]
async fn with_the_seam_open_another_cashier_opens_the_next_shift_beside_the_closing_one() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let first = shift_closing_in_the_drain(&g, 12, true).await;

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open-2", NO_GOODS).await;
    assert!(issued_offline(&open), "B opens the next shift: {open:?}");
    let (state, current) = projection(pool).await;
    let second = current.expect("a current shift");
    assert_eq!(state, "OPENED_LOCAL_PENDING_DRAIN");
    assert_ne!(second, first, "the new shift is current");
    assert_eq!(row_state(pool, second).await, "OPENED_LOCAL_PENDING_DRAIN");
    assert_eq!(row_of(pool, second).await.0, CASHIER_B, "opened by B");
    assert_eq!(row_state(pool, first).await, "CLOSING_LOCAL_PENDING_DRAIN");
    assert_eq!(detached(pool).await, vec![first], "shift 1 is detached");
    assert_eq!(doc_shift(pool, "b-open-2").await, Some(second));
    let audits = audit_rows(pool, DETACHED_AUDIT, &hex(first)).await;
    assert_eq!(audits.len(), 1, "one detach audited: {audits:?}");
    assert!(audits[0].contains(&hex(second)), "{audits:?}");

    let sell = drive(&g, CASHIER_B, "SELL", "b-sell-2", CASH_SALE).await;
    assert!(issued_offline(&sell), "a sale in the new shift: {sell:?}");
    assert_eq!(doc_shift(pool, "b-sell-2").await, Some(second));
    let z = drive(&g, CASHIER_B, "Z_REPORT", "b-z-2", NO_GOODS).await;
    assert!(issued_offline(&z), "its offline Z: {z:?}");
    assert_eq!(
        projection(pool).await,
        ("CLOSING_LOCAL_PENDING_DRAIN".to_string(), Some(second))
    );
    assert_eq!(row_state(pool, first).await, "CLOSING_LOCAL_PENDING_DRAIN");

    let third_open = drive(&g, CASHIER_A, "SHIFT_OPEN", "a-open-3", NO_GOODS).await;
    assert!(issued_offline(&third_open), "a third shift: {third_open:?}");
    let (state, current) = projection(pool).await;
    assert_eq!(state, "OPENED_LOCAL_PENDING_DRAIN");
    let third = current.unwrap();
    assert!(third != first && third != second);
    assert_eq!(detached(pool).await, vec![first, second], "both, in order");

    let sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT offline_session_id) FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_session_id IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(sessions, 1, "one offline session spans the shifts");
    let begins: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(begins, 1, "no BEGIN minted by a detaching open");
}

/// The seam open does not open the online channel: a register ONLINE with its shift closing in
/// the drain refuses the open `SHIFT_CLOSING_IN_FLIGHT`, nothing minted.
#[tokio::test]
async fn with_the_seam_open_the_detaching_open_is_refused_online() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    shift_closing_in_the_drain(&g, 12, false).await;
    set_mode(pool, NodeMode::Online).await;
    let before = footprint(pool).await;

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(open.status_and_code(), (422, CLOSING_IN_FLIGHT), "{open:?}");
    assert_eq!(footprint(pool).await, before, "nothing minted");
    assert!(detached(pool).await.is_empty());
}

/// While the drain runs (GOING_ONLINE) the old answer stands — the Z is about to be confirmed:
/// refused `NODE_GOING_ONLINE` (every document is, Step 3a). GOING_OFFLINE is not OFFLINE: refused
/// `SHIFT_CLOSING_IN_FLIGHT`. Nothing minted either way.
#[tokio::test]
async fn with_the_seam_open_the_detaching_open_is_refused_unless_the_node_is_offline() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    shift_closing_in_the_drain(&g, 12, false).await;
    let before = footprint(pool).await;

    set_mode(pool, NodeMode::GoingOnline).await;
    let draining = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open-going-online", NO_GOODS).await;
    assert_eq!(
        draining.status_and_code(),
        (503, "NODE_GOING_ONLINE"),
        "{draining:?}"
    );
    assert_eq!(
        footprint(pool).await,
        before,
        "nothing minted while the drain runs"
    );

    set_mode(pool, NodeMode::GoingOffline).await;
    let going_offline = drive(
        &g,
        CASHIER_B,
        "SHIFT_OPEN",
        "b-open-going-offline",
        NO_GOODS,
    )
    .await;
    assert_eq!(
        going_offline.status_and_code(),
        (422, CLOSING_IN_FLIGHT),
        "{going_offline:?}"
    );
    assert_eq!(
        footprint(pool).await,
        before,
        "nothing minted while GOING_OFFLINE"
    );
    assert!(detached(pool).await.is_empty());
}

/// Another cashier may open the next shift (E50), but not one whose shift is open on another
/// register: B (busy on FN_OTHER) is refused `CASHIER_SHIFT_OPEN_ELSEWHERE` naming FN_OTHER,
/// nothing minted; A then opens it.
#[tokio::test]
async fn with_the_seam_open_a_cashier_busy_on_another_register_cannot_open_the_next_shift() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let busy = drive_on(
        &g,
        FN_OTHER,
        CASHIER_B,
        "SHIFT_OPEN",
        "other-open",
        NO_GOODS,
    )
    .await;
    assert_eq!(
        busy.status_and_code(),
        (200, "ACK"),
        "fixture: B's shift on FN_OTHER"
    );
    shift_closing_in_the_drain(&g, 12, false).await;
    let before = footprint(pool).await;

    let refused = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(
        refused.status_and_code(),
        (422, "CASHIER_SHIFT_OPEN_ELSEWHERE"),
        "{refused:?}"
    );
    assert_eq!(refused.other.as_deref(), Some(FN_OTHER));
    assert_eq!(footprint(pool).await, before, "nothing minted");
    assert!(detached(pool).await.is_empty());

    let a = drive(&g, CASHIER_A, "SHIFT_OPEN", "a-open-2", NO_GOODS).await;
    assert!(issued_offline(&a), "A is not busy elsewhere: {a:?}");
}

/// Fixture: cashier B opens a shift online on FN_OTHER.
async fn b_busy_on_the_other_register(g: &Gateway) {
    let busy = drive_on(g, FN_OTHER, CASHIER_B, "SHIFT_OPEN", "other-open", NO_GOODS).await;
    assert_eq!(
        busy.status_and_code(),
        (200, "ACK"),
        "fixture: B's shift on FN_OTHER"
    );
}

/// The cashier-busy check runs for a closing register only with the seam open. With it closed,
/// B — busy on FN_OTHER — asking for a shift on FN, whose shift is closing in the drain, hears
/// FN's own refusal (`SHIFT_CLOSING_IN_FLIGHT`, the acquire stage), not the busy one; nothing
/// minted.
#[tokio::test]
async fn with_the_seam_closed_a_busy_cashier_hears_the_closing_registers_own_refusal() {
    let g = gateway(Seam::Closed, false).await;
    let pool = g.app.db();
    b_busy_on_the_other_register(&g).await;
    shift_closing_in_the_drain(&g, 12, false).await;
    let before = footprint(pool).await;

    let refused = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(
        refused.status_and_code(),
        (422, CLOSING_IN_FLIGHT),
        "{refused:?}"
    );
    assert_eq!(refused.other, None, "{refused:?}");
    assert_eq!(footprint(pool).await, before, "nothing minted");
}

/// The seam open lets the busy check run beside a CLOSING shift only — not beside a shift that is
/// open: B, busy on FN_OTHER, asking for a shift on FN whose shift A opened offline
/// (`OPENED_LOCAL_PENDING_DRAIN`) hears FN's own answer, `SHIFT_ALREADY_OPEN`; nothing minted.
#[tokio::test]
async fn with_the_seam_open_a_busy_cashier_hears_shift_already_open_beside_an_open_shift() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    b_busy_on_the_other_register(&g).await;
    go_offline(&g, 12).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "OPENED_LOCAL_PENDING_DRAIN");
    let before = footprint(pool).await;

    let refused = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(
        refused.status_and_code(),
        (422, "SHIFT_ALREADY_OPEN"),
        "{refused:?}"
    );
    assert_eq!(refused.other, None, "{refused:?}");
    assert_eq!(footprint(pool).await, before, "nothing minted");
}

/// The code rule holds for the detaching open: after the closing shift's BEGIN, open and Z one
/// code is left; the open needs two (itself and its Z — the BEGIN is issued) — refused
/// `OFFLINE_CODES_TOO_FEW_FOR_SHIFT` naming 1 and 2, nothing minted, no code drawn. A code more
/// arrives: the same request (its key freed) opens the shift.
#[tokio::test]
async fn with_the_seam_open_too_few_codes_refuse_the_detaching_open_until_codes_arrive() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    shift_closing_in_the_drain(&g, 4, false).await;
    let before = footprint(pool).await;

    let refused = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(
        refused.status_and_code(),
        (503, TOO_FEW_FOR_SHIFT),
        "{refused:?}"
    );
    assert!(
        refused.message.contains("holds 1 offline code") && refused.message.contains("needs 2"),
        "{refused:?}"
    );
    assert_eq!(
        footprint(pool).await,
        before,
        "nothing minted, no code drawn"
    );

    seed_codes(&g, "MORE", 1).await;
    let opened = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert!(
        issued_offline(&opened),
        "the same request opens it: {opened:?}"
    );
    assert_eq!(detached(pool).await.len(), 1);
}

/// CARRY (operator's decision 1): the new shift opens with the drawer of the shift closing in
/// the drain — a service cash-in, a cash sale and a service cash-out in it, so the drawer is
/// neither 0 nor its opening — the very number the drain's close of that shift stores as its
/// closing drawer (slice 1's detached edge 13, called here directly). The oracle reports nothing
/// TODAY, with the shift detached and after it is closed (pinned for slices 4 / 5).
#[tokio::test]
async fn with_the_seam_open_under_carry_the_next_shift_opens_with_the_closing_shifts_drawer() {
    let g = gateway(Seam::Open, true).await;
    let pool = g.app.db();
    go_offline(&g, 12).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open", NO_GOODS).await;
    let (_, first) = projection(pool).await;
    let first = first.unwrap();
    issue(&g, CASHIER_A, "SERVICE_IN", "a-in", &service_in(50_000)).await;
    issue(&g, CASHIER_A, "SELL", "a-sell", CASH_SALE).await;
    issue(&g, CASHIER_A, "SERVICE_OUT", "a-out", &service_out(20_000)).await;
    issue(&g, CASHIER_A, "Z_REPORT", "a-z", NO_GOODS).await;
    let first_opening = row_of(pool, first).await.1;
    assert_eq!(
        first_opening, 0,
        "shift 1 opened with nothing (no earlier shift)"
    );
    let drawer = 50_000 + 1_500 - 20_000;

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert!(issued_offline(&open), "{open:?}");
    let second = projection(pool).await.1.unwrap();
    let (_, opening, mode) = row_of(pool, second).await;
    assert_eq!(
        (opening, mode.as_str()),
        (drawer, "CARRY"),
        "the closing shift's drawer"
    );
    assert_ne!(opening, first_opening);
    // What the oracle says TODAY of a CARRY register with a detached shift (slices 4 / 5 own
    // the oracle and its opening-anchor reader): nothing.
    let scan = prro::db::invariant_scan::scan(pool).await.unwrap();
    assert!(scan.is_empty(), "TODAY's oracle: {scan:?}");

    // The drain's close of shift 1 (slice 3) stores its closing drawer with slice 1's detached
    // edge 13 — the same number.
    let moved = with_immediate(pool, move |tx| {
        Box::pin(async move {
            transition::apply_detached_shift_transition(
                tx,
                FN,
                first,
                ShiftState::ClosingLocalPendingDrain,
                ShiftState::Closed,
            )
            .await
        })
    })
    .await
    .unwrap();
    assert!(matches!(moved, TransitionOutcome::Applied), "{moved:?}");
    assert_eq!(row_of(pool, first).await.1, opening, "the same drawer");
    let closed = prro::db::invariant_scan::scan(pool).await.unwrap();
    assert!(
        closed.is_empty(),
        "TODAY's oracle, shift 1 closed: {closed:?}"
    );
}

/// RESET (the default): the new shift opens with nothing, whatever the closing shift's drawer.
#[tokio::test]
async fn with_the_seam_open_under_reset_the_next_shift_opens_with_nothing() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    go_offline(&g, 12).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open", NO_GOODS).await;
    issue(&g, CASHIER_A, "SERVICE_IN", "a-in", &service_in(50_000)).await;
    issue(&g, CASHIER_A, "SELL", "a-sell", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "a-z", NO_GOODS).await;

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert!(issued_offline(&open), "{open:?}");
    let second = projection(pool).await.1.unwrap();
    let (_, opening, mode) = row_of(pool, second).await;
    assert_eq!((opening, mode.as_str()), (0, "RESET"));
}

/// The 24 h count of the new shift starts at its own SHIFT_OPEN: shift 1 opened 30 h ago (its
/// open re-anchored), the count is past 24 h; after the detaching open it is minutes, and a sale
/// in the new shift is accepted with the production binding's limits on.
#[tokio::test]
async fn with_the_seam_open_the_24_hour_count_starts_again_at_the_detaching_open() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let first = shift_closing_in_the_drain(&g, 12, false).await;
    let thirty_hours_ago = (chrono::Utc::now() - chrono::Duration::hours(30))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let moved = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? \
         WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN' AND shift_id = ?",
    )
    .bind(&thirty_hours_ago)
    .bind(FN)
    .bind(first.as_bytes().to_vec())
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(moved, 1);
    let before = compute_budgets_for_fn(pool, &SystemClock, FN)
        .await
        .unwrap();
    assert!(
        before.shift_seconds.is_some_and(|s| s >= 30 * 3600 - 120),
        "the closing shift's count: {before:?}"
    );

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert!(issued_offline(&open), "{open:?}");
    let after = compute_budgets_for_fn(pool, &SystemClock, FN)
        .await
        .unwrap();
    assert!(
        after.shift_seconds.is_some_and(|s| s < 3600),
        "the new shift's count starts at its own open: {after:?}"
    );
    let sell = drive(&g, CASHIER_B, "SELL", "b-sell", CASH_SALE).await;
    assert!(
        issued_offline(&sell),
        "not past 24 h in the new shift: {sell:?}"
    );
}

/// The closing shift's Z must be in the register's OPEN offline session — the session the new
/// shift continues, whose BEGIN precedes that Z. A ledger where the session holding it ended and
/// another one is open (no BEGIN in it): refused `SHIFT_CLOSING_IN_FLIGHT`, nothing minted — no
/// open without its session's BEGIN.
#[tokio::test]
async fn with_the_seam_open_the_detaching_open_needs_the_closing_z_in_the_open_session() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    shift_closing_in_the_drain(&g, 12, false).await;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    sqlx::query(
        "UPDATE offline_sessions SET state = 'ABORTED', aborted_at = ? \
         WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(&now)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', ?)",
    )
    .bind(vec![0x5Au8; 16])
    .bind(FN)
    .bind(&now)
    .execute(pool)
    .await
    .unwrap();
    let before = footprint(pool).await;

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(open.status_and_code(), (422, CLOSING_IN_FLIGHT), "{open:?}");
    assert_eq!(footprint(pool).await, before, "nothing minted");
}

/// The projection says the shift is closing but its row does not: a structural breach —
/// refused `SHIFT_INVARIANT_VIOLATION`, nothing minted.
#[tokio::test]
async fn with_the_seam_open_the_detaching_open_needs_the_projections_row_closing() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let closing = shift_closing_in_the_drain(&g, 12, false).await;
    sqlx::query("UPDATE shifts SET state = 'OPENED' WHERE shift_id = ?")
        .bind(closing.as_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    let before = footprint(pool).await;

    let open = drive(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    assert_eq!(
        open.status_and_code(),
        (500, "SHIFT_INVARIANT_VIOLATION"),
        "{open:?}"
    );
    assert_eq!(footprint(pool).await, before, "nothing minted");
}

// ─── what the drain does today with a detached shift (slice 3 owns it) ───────

/// Shift 1 (A: open, sale, Z) closing; shift 2 (B) opened beside it, with a sale; then the link
/// returns and the drain runs. Slice 3 has not taught the drain about detached shifts: this pins
/// what happens TODAY — the drain's answer, the shifts, the session and the oracle — so slice 3
/// changes it consciously. Today: one tick delivers all six documents and finalizes (the END
/// issued, the session CLOSED, the register ONLINE, the current shift 2 `OPENED`), and shift 1
/// stays `CLOSING_LOCAL_PENDING_DRAIN` for good — its Z delivered, nothing closes it (slice 3's
/// finalize). The oracle reports nothing, before or after (slice 5 teaches it the detached
/// shift).
#[tokio::test]
async fn with_the_seam_open_a_drained_session_with_a_detached_shift_today() {
    let g = gateway(Seam::Open, false).await;
    let pool = g.app.db();
    let first = shift_closing_in_the_drain(&g, 12, true).await;
    issue(&g, CASHIER_B, "SHIFT_OPEN", "b-open", NO_GOODS).await;
    let second = projection(pool).await.1.unwrap();
    issue(&g, CASHIER_B, "SELL", "b-sell", CASH_SALE).await;
    let at_the_open = prro::db::invariant_scan::scan(pool).await.unwrap();
    eprintln!(
        "TRACE scan before the drain: {} finding(s)",
        at_the_open.len()
    );
    for finding in &at_the_open {
        trace("before", &format!("{finding:?}"));
    }

    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let probe = return_online_probe::run_tick_for_fn(pool, &*g.tax, FN, &fn_sign).await;
    trace("return-online probe", &format!("{probe:?}"));
    let ctx = det_signing_ctx_for(CASHIER_A);
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &fn_sign,
    };
    assert!(probe.is_ok(), "{probe:?}");
    let mut finalized = Vec::new();
    for tick in 0..3 {
        let ran = g.app.drain_offline_backlog_with(FN, &view).await;
        trace(&format!("drain tick {tick}"), &format!("{ran:?}"));
        let summary = ran.expect("a drain tick");
        finalized.push((
            summary.backlog_size_before(),
            summary.advanced_to_ack(),
            summary.finalized(),
        ));
    }
    assert_eq!(
        finalized,
        vec![(6, 6, true), (0, 0, false), (0, 0, false)],
        "one tick delivers the six documents and finalizes"
    );
    let mode: String = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap();
    let sessions: Vec<String> =
        sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_all(pool)
            .await
            .unwrap();
    let docs: Vec<(String, String)> = sqlx::query_as(
        "SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    eprintln!("TRACE after the drain: mode {mode}, sessions {sessions:?}");
    eprintln!(
        "TRACE after the drain: projection {:?}",
        projection(pool).await
    );
    eprintln!(
        "TRACE after the drain: shift 1 {}, shift 2 {}",
        row_state(pool, first).await,
        row_state(pool, second).await,
    );
    for (doc_type, state) in &docs {
        eprintln!("TRACE   document {doc_type} {state}");
    }
    let after = prro::db::invariant_scan::scan(pool).await.unwrap();
    eprintln!("TRACE scan after the drain: {} finding(s)", after.len());
    for finding in &after {
        trace("after", &format!("{finding:?}"));
    }

    assert_eq!(mode, "ONLINE");
    assert_eq!(sessions, vec!["CLOSED".to_string()]);
    assert_eq!(
        projection(pool).await,
        ("OPENED".to_string(), Some(second)),
        "the current shift's open delivered: edge 5"
    );
    assert_eq!(
        row_state(pool, first).await,
        "CLOSING_LOCAL_PENDING_DRAIN",
        "TODAY the detached shift is not closed by the drain (slice 3)"
    );
    let kinds: Vec<String> = docs.iter().map(|(t, s)| format!("{t}:{s}")).collect();
    assert_eq!(
        kinds,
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
    assert!(at_the_open.is_empty(), "TODAY's oracle before the drain");
    assert!(after.is_empty(), "TODAY's oracle after the drain (slice 5)");
}

/// A TRACE line per 200 bytes of `text` (the build server's log keeps 300 per line).
fn trace(label: &str, text: &str) {
    for (i, chunk) in text.as_bytes().chunks(200).enumerate() {
        eprintln!("TRACE {label} [{i}]: {}", String::from_utf8_lossy(chunk));
    }
}
