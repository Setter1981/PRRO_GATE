//! The offline session's END (bd `PRRO_GATE-y84`): may the drain close a session whose END is
//! not confirmed?
//!
//! Every case drives a whole offline session through the REAL ingress core (`handle_command`),
//! the production binding and write path, over a stub tax service: the register goes offline,
//! a cashier sells offline (in a shift opened offline, or one opened online before), the link
//! returns, and the drain delivers the session's documents (every one `ACK`). Then the END — the
//! online document the drain mints and sends last — meets a fault, and the gateway is followed
//! through one more drain tick and a "restart" (the boot reconciliation, the held-document
//! resolver's pass and a drain tick, as the supervisor runs them; the same `App`, not a new
//! process).
//!
//! The rule every case holds (`assert_closed_only_over_an_issued_end`): the session is `CLOSED`
//! and the register `ONLINE` only when the END is ISSUED — the tax service took it (its server
//! fiscal number is stamped at `Sending → Sent`), so its offline session is closed there too;
//! the END reaches the tax service at most once (nothing is sent twice, nothing at boot).
//! Made-up register and cashier.
//!
//! What each case does (the END's state → what follows):
//! * `PREPARED` (the process died signing it) → the next tick signs and sends it, then the
//!   crash-recovery finalize closes the session;
//! * `ABORTED` (its signing failed) → nothing is sent and the session stays `DRAINING`; the next END
//!   is made once the key signs, or by a person's press (`session_end_refused.rs`);
//! * `SENDING` (the process died during its call) → the next tick sends nothing and changes
//!   nothing (skipped: a hold rests); a restart holds the crashed call (`STOP_MODE`);
//! * the link dropped / the answer lost → the END's own tick holds the call (`STOP_MODE`), no
//!   shift escalated; the held resolver settles it (`held_session_end.rs` — here the stub's
//!   `lastChk` cannot be read, so the hold stays);
//! * refused → the END's own tick puts the shift in manual reconciliation;
//! * `SENT` (taken, its confirmation lost) → the next tick closes the session (issued; the
//!   KNOWN GAP pinned in `offline_session_begin_and_restart_drain.rs`, confirmed later by the
//!   online convergence) — unchanged here;
//! * `ACK` → closed in the same tick (control);
//! * never minted (the process died after the last content ACK) → the next tick mints and sends
//!   it, then closes; if its send fails, the call is held and the session stays `DRAINING`;
//! * a session without a BEGIN (crafted) owes no END → closed without one, nothing sent.
//!
//! Before bd `PRRO_GATE-y84` the `PREPARED`, `SENDING` and never-minted cases were closed over
//! by the next drain tick too.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::errors::{CryptoError, SignKind};
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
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

/// Invented register number and cashier.
const FN: &str = "4000007841";
const CASHIER: &str = "cashier-a";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// The END's send in every fixture: the drain sends the BEGIN (0), the shift's open (1), the
/// sale (2), then the END (3) — counted from the first send of the drain.
const END_SEND: usize = 3;

// ─── the tax service ─────────────────────────────────────────────────────────

/// What the tax service (or the link) does to one send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireFault {
    /// Refused `-5` — a definite refusal; nothing is recorded.
    Refuse,
    /// The link drops before the tax service takes the check: nothing recorded, no answer.
    TransportNotRecorded,
    /// The tax service records the check; its answer is lost on the way back.
    AnswerLost,
    /// The process dies during the call (the stub panics inside `send_chk`).
    Crash,
}

/// Accepts every send unless told otherwise: an offline document keeps the offline number it
/// was issued with, an online one gets a fresh number; `lastChk` answers the last one recorded.
/// Every send is logged: `(local_number, recorded)`.
struct TaxService {
    sends: AtomicUsize,
    last_id: Mutex<Option<String>>,
    received: Mutex<Vec<(i32, bool)>>,
    fault: Mutex<Option<(usize, WireFault)>>,
    lose_last_chk_at: Mutex<Option<usize>>,
}

impl TaxService {
    fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
    /// `fault` on the send `ahead` sends from now (0 = the next one).
    fn fault_in(&self, ahead: usize, fault: WireFault) {
        *self.fault.lock().unwrap() = Some((self.sends() + ahead, fault));
    }
    /// Lose (once) the `lastChk` asked right after the send `ahead` sends from now.
    fn lose_last_chk_after_send(&self, ahead: usize) {
        *self.lose_last_chk_at.lock().unwrap() = Some(self.sends() + ahead + 1);
    }
    /// `(wire attempts, recorded)` of the check with local number `lnd`.
    fn of_lnd(&self, lnd: i64) -> (usize, usize) {
        let received = self.received.lock().unwrap();
        let mine: Vec<&(i32, bool)> = received
            .iter()
            .filter(|(n, _)| i64::from(*n) == lnd)
            .collect();
        (mine.len(), mine.iter().filter(|(_, r)| *r).count())
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
        let fault = match *self.fault.lock().unwrap() {
            Some((at, kind)) if at == n => Some(kind),
            _ => None,
        };
        let id = if envelope.id_offline.is_empty() {
            format!("DPS-SFN-{n}")
        } else {
            envelope.id_offline.clone()
        };
        match fault {
            Some(WireFault::Crash) => {
                self.received
                    .lock()
                    .unwrap()
                    .push((envelope.local_number, false));
                panic!("stub: the process dies during the call (send {n})");
            }
            Some(WireFault::Refuse) => {
                self.received
                    .lock()
                    .unwrap()
                    .push((envelope.local_number, false));
                return Err(DpsError::Server {
                    code: -5,
                    message: "stub: refused".into(),
                });
            }
            Some(WireFault::TransportNotRecorded) => {
                self.received
                    .lock()
                    .unwrap()
                    .push((envelope.local_number, false));
                return Err(DpsError::Transport(
                    "stub: the link dropped before the check was taken".into(),
                ));
            }
            Some(WireFault::AnswerLost) => {
                self.received
                    .lock()
                    .unwrap()
                    .push((envelope.local_number, true));
                *self.last_id.lock().unwrap() = Some(id);
                return Err(DpsError::Transport("stub: the answer was lost".into()));
            }
            None => {}
        }
        self.received
            .lock()
            .unwrap()
            .push((envelope.local_number, true));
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
            let mut lose = self.lose_last_chk_at.lock().unwrap();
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

// ─── the signer of the drain: works, fails, or the process dies in it ───────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signer {
    Works,
    Fails,
    Crashes,
}

/// The drain's crypto when it must not sign: an error, or the process dies in the call.
struct BrokenCrypto {
    crash: bool,
}

#[async_trait]
impl CryptoProvider for BrokenCrypto {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        if self.crash {
            panic!("stub: the process dies while the END is signed");
        }
        Err(CryptoError::CmsSign {
            reason: SignKind::BackendError,
        })
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("stub: verify_dstu not exercised");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("stub: unwrap_envelope not exercised");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("stub: fetch_cert_by_ski not exercised");
    }
}

fn drain_ctx(signer: Signer) -> SigningContext {
    let mut ctx = det_signing_ctx_for(CASHIER);
    match signer {
        Signer::Works => {}
        Signer::Fails => {
            ctx.provider = Arc::new(BrokenCrypto { crash: false }) as Arc<dyn CryptoProvider>
        }
        Signer::Crashes => {
            ctx.provider = Arc::new(BrokenCrypto { crash: true }) as Arc<dyn CryptoProvider>
        }
    }
    ctx
}

// ─── the gateway ─────────────────────────────────────────────────────────────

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
    app: App,
    wp: Arc<dyn WritePathEntry>,
    tax: Arc<TaxService>,
}

async fn gateway() -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("session_end_recovery.db");
    std::mem::forget(dir);
    let db_path = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8446\"\n"
    );
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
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
    .expect("seed FN config");
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.to_string(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: format!("/tmp/k-{FN}-{CASHIER}.dat"),
            key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
        },
    )
    .await
    .expect("seed operator");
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
    let tax = Arc::new(TaxService {
        sends: AtomicUsize::new(0),
        last_id: Mutex::new(None),
        received: Mutex::new(Vec::new()),
        fault: Mutex::new(None),
        lose_last_chk_at: Mutex::new(None),
    });
    let dps: Arc<dyn DpsChannel> = tax.clone();
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .expect("build_from_db");
    let wp: Arc<dyn WritePathEntry> =
        Arc::new(InlineWritePath::new(app.clone(), Arc::new(registry)));
    Gateway { app, wp, tax }
}

const NO_GOODS: &str = r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#;
const CASH_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;

/// Drive a document that must be issued offline (a fixture step).
async fn issue_offline(g: &Gateway, command: &str, idem: &str, payload: &str) {
    issue(g, command, idem, payload, "OFFLINE_LOCAL_ACK").await;
}

/// Drive a document through the ingress; it must end in `expected` (a fixture step).
async fn issue(g: &Gateway, command: &str, idem: &str, payload: &str, expected: &str) {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{CASHIER}","department":null,"return_check_number":null,"payload":{payload}}}"#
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
    let (status, code) = match resp.body {
        IngressBody::Success(cr) => (resp.http_status, cr.document_state),
        IngressBody::Error(er) => (
            resp.http_status,
            format!("{} {}", er.error_code, er.error_message),
        ),
        IngressBody::XReport(_) => unreachable!("no X-report is driven here"),
    };
    assert_eq!(
        (status, code.as_str()),
        (200, expected),
        "fixture: {command} {idem}"
    );
}

fn fn_sign() -> CheckSignBlob {
    CheckSignBlob(vec![0xAB, 0xCD])
}

/// Where the session's shift was opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shift {
    /// Opened offline, in the session (`OPENED_LOCAL_PENDING_DRAIN` until the drain).
    OpenedOffline,
    /// Opened online before the link was lost (`OPENED` throughout).
    OpenedOnline,
}

/// The register offline with a cash sale (and, for [`Shift::OpenedOffline`], the shift's open),
/// every document of the session `OFFLINE_LOCAL_ACK`; then the link is back (`GOING_ONLINE`).
/// Nothing of the session has been sent yet. Returns how many sends the drain makes before the
/// END's: the BEGIN, [the open,] the sale.
async fn offline_session_ready_to_drain_in(g: &Gateway, shift: Shift) -> usize {
    if shift == Shift::OpenedOnline {
        issue(g, "SHIFT_OPEN", "open-1", NO_GOODS, "ACK").await;
    }
    let sent_before = g.tax.sends();
    prro::admin::go_offline(g.app.db(), FN, "the link is lost")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..8).map(|i| format!("END-RECOVERY-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
    if shift == Shift::OpenedOffline {
        issue_offline(g, "SHIFT_OPEN", "open-1", NO_GOODS).await;
    }
    issue_offline(g, "SELL", "sell-1", CASH_SALE).await;
    let probe = return_online_probe::run_tick_for_fn(g.app.db(), &*g.tax, FN, &fn_sign()).await;
    assert!(probe.is_ok(), "{probe:?}");
    assert_eq!(node_mode(g.app.db()).await, "GOING_ONLINE", "fixture");
    assert_eq!(
        g.tax.sends(),
        sent_before,
        "fixture: nothing of the session sent yet"
    );
    match shift {
        Shift::OpenedOffline => END_SEND,
        Shift::OpenedOnline => END_SEND - 1,
    }
}

/// [`offline_session_ready_to_drain_in`] a shift opened offline.
async fn offline_session_ready_to_drain(g: &Gateway) {
    offline_session_ready_to_drain_in(g, Shift::OpenedOffline).await;
}

/// One drain tick, as the supervisor's drain runs it, with the drain's signer `signer`.
async fn drain_tick_with(g: &Gateway, signer: Signer) -> Result<DrainSummary, String> {
    let ctx = drain_ctx(signer);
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

async fn drain_tick(g: &Gateway) -> Result<(), String> {
    drain_tick_with(g, Signer::Works).await.map(|_| ())
}

/// A drain tick during which the process dies (the panic of the signer or of the tax service's
/// stub), run in its own task so the test outlives it. What was committed before stays.
async fn drain_tick_that_crashes(g: &Gateway, signer: Signer) {
    let app = g.app.clone();
    let tax = g.tax.clone();
    let joined = tokio::spawn(async move {
        let ctx = drain_ctx(signer);
        let sign = fn_sign();
        let view = RuntimeView {
            dps: &*tax,
            signing_ctx: &ctx,
            fn_sign: &sign,
        };
        app.drain_offline_backlog_with(FN, &view)
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:?}"))
    })
    .await;
    match joined {
        Err(e) if e.is_panic() => eprintln!("TRACE drain tick: the process died in it"),
        other => panic!("fixture: the drain tick was to die, got {other:?}"),
    }
}

/// The restart: the boot reconciliation, the held-document resolver's pass and a drain tick —
/// what the supervisor runs at a start (the same `App`).
async fn restart(g: &Gateway) {
    let ctx = det_signing_ctx_for(CASHIER);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let boot = g
        .app
        .reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
            dps: &*g.tax,
            signing_ctx: &ctx,
            fn_sign: &sign,
        }))
        .await;
    eprintln!("TRACE restart, boot: {boot:?}");
    boot.expect("the boot reconciliation succeeds");
    let held = g.app.resolve_held_for_fn(FN, &view).await;
    eprintln!("TRACE restart, held resolver: {held:?}");
    let _ = drain_tick(g).await;
}

// ─── what is looked at ───────────────────────────────────────────────────────

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, event: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The register at one moment: the session, the node, the shift, the END and what the tax
/// service got of it, and which finalize ran.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    session: String,
    mode: String,
    shift_state: String,
    shift_row: String,
    /// The last END made (`end_*` are all its own).
    end_state: Option<String>,
    /// The END carries a server fiscal number: issued (online document, D3).
    end_issued: bool,
    end_wires: usize,
    end_recorded: usize,
    completed: i64,
    recovered: i64,
    partial: i64,
    halted: i64,
}

async fn snap(g: &Gateway, when: &str) -> Snap {
    let pool = g.app.db();
    let session: String = sqlx::query_scalar(
        "SELECT group_concat(state, ',') FROM \
         (SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY rowid)",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let (shift_state, current): (String, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT shift_state, current_shift_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let shift_row: String = match current {
        Some(id) => sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap(),
        None => "<none>".into(),
    };
    let end: Option<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT lnd, state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_optional(pool)
    .await
    .unwrap();
    let (end_wires, end_recorded) = match &end {
        Some((lnd, _, _)) => g.tax.of_lnd(*lnd),
        None => (0, 0),
    };
    let end_issued = end
        .as_ref()
        .is_some_and(|(_, _, sfn)| sfn.as_deref().is_some_and(|n| !n.is_empty()));
    let s = Snap {
        session,
        mode: node_mode(pool).await,
        shift_state,
        shift_row,
        end_state: end.map(|(_, s, _)| s),
        end_issued,
        end_wires,
        end_recorded,
        completed: count(pool, "OFFLINE_DRAIN_COMPLETED").await,
        recovered: count(pool, "OFFLINE_DRAIN_RECOVERED_FINALIZE").await,
        partial: count(pool, "OFFLINE_DRAIN_PARTIAL").await,
        halted: count(pool, "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL").await,
    };
    eprintln!("TRACE snap {when}: {s:?}");
    // What the ledger oracle says at this moment (recorded, not asserted: a held END rests
    // SENDING by design, and the oracle has no check about sessions).
    let oracle = prro::db::invariant_scan::scan(pool).await.unwrap();
    eprintln!("TRACE oracle {when}: {oracle:?}");
    s
}

/// `(session, mode, shift_state, END state, END wire attempts)`.
type Shape<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, usize);

fn shape(s: &Snap) -> Shape<'_> {
    (
        s.session.as_str(),
        s.mode.as_str(),
        s.shift_state.as_str(),
        s.end_state.as_deref(),
        s.end_wires,
    )
}

const OLPD: &str = "OPENED_LOCAL_PENDING_DRAIN";

/// The session's content documents (everything but the END), `lnd` order: `type:state`.
async fn content_docs(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT doc_type, state FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type <> 'OFFLINE_SESSION_END' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(t, s)| format!("{t}:{s}"))
    .collect()
}

/// The rule: the session is closed (and the register online) only over an ISSUED END (the tax
/// service took it, so its offline session is closed there too), and the END reaches the tax
/// service at most once.
fn assert_closed_only_over_an_issued_end(s: &Snap, when: &str) {
    assert!(
        s.session != "CLOSED" || s.end_issued,
        "{when}: the session is CLOSED while its END is {:?}, not issued: {s:?}",
        s.end_state
    );
    assert!(
        s.mode != "ONLINE" || s.end_issued,
        "{when}: the register is ONLINE while the END is {:?}, not issued: {s:?}",
        s.end_state
    );
    assert!(
        s.end_wires <= 1,
        "{when}: the END was sent {} times: {s:?}",
        s.end_wires
    );
}

/// The content documents of the session are delivered (the fixture's precondition for every
/// case): BEGIN, the shift's open and the sale `ACK` (the open first when it was made online).
async fn assert_content_delivered(g: &Gateway) {
    let mut docs = content_docs(g.app.db()).await;
    docs.sort();
    assert_eq!(
        docs,
        ["OFFLINE_SESSION_BEGIN:ACK", "SELL:ACK", "SHIFT_OPEN:ACK"]
            .map(String::from)
            .to_vec(),
        "fixture: every document of the session ACK"
    );
}

/// After the END's fault: one more drain tick, then the restart; the rule after each (both are
/// looked at before either is judged, so a failing case still shows what the restart did).
async fn follow(g: &Gateway, case: &str) -> (Snap, Snap) {
    let _ = drain_tick(g).await;
    let after_tick = snap(g, &format!("{case}, after the next tick")).await;
    restart(g).await;
    let after_restart = snap(g, &format!("{case}, after the restart")).await;
    assert_closed_only_over_an_issued_end(&after_tick, "after the next drain tick");
    assert_closed_only_over_an_issued_end(&after_restart, "after the restart");
    (after_tick, after_restart)
}

// ─── 6 (control). the END ACK ────────────────────────────────────────────────

/// The normal case: one drain tick delivers the session and its END, and closes it (the normal
/// finalize); the shift's open delivered (edge 5). A later tick and a restart change nothing.
#[tokio::test]
async fn control_an_ack_end_closes_the_session_in_the_same_tick() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    drain_tick(&g).await.expect("the drain tick");
    assert_content_delivered(&g).await;
    let s = snap(&g, "6 control, the END's tick").await;
    assert_eq!(shape(&s), ("CLOSED", "ONLINE", "OPENED", Some("ACK"), 1));
    assert_eq!(
        (s.completed, s.recovered, s.partial),
        (1, 0, 0),
        "the normal finalize"
    );
    let (after_tick, after_restart) = follow(&g, "6 control").await;
    assert_eq!(after_tick, s, "a later tick changes nothing");
    assert_eq!(after_restart, s, "a restart changes nothing");
}

// ─── 1. the END PREPARED: not signed ─────────────────────────────────────────

/// A `PREPARED` END (the fixture's tick left it so) after the next tick and the restart: the
/// next tick signs it, sends it (its first and only send) and, the END `ACK`, closes the
/// session by the crash-recovery finalize — the shift's open delivered (edge 5). The restart
/// changes nothing.
async fn assert_a_prepared_end_is_sent_then_closed(g: &Gateway, case: &str) {
    let s = snap(g, &format!("{case}, the END's tick")).await;
    assert_eq!(
        shape(&s),
        ("DRAINING", "GOING_ONLINE", OLPD, Some("PREPARED"), 0),
        "fixture: the END minted, not signed"
    );
    let (after_tick, after_restart) = follow(g, case).await;
    assert_eq!(
        shape(&after_tick),
        ("CLOSED", "ONLINE", "OPENED", Some("ACK"), 1),
        "the next tick signs and sends the END, then closes"
    );
    assert_eq!(
        (
            after_tick.completed,
            after_tick.recovered,
            after_tick.partial
        ),
        (0, 1, 0),
        "closed by the crash-recovery finalize"
    );
    assert_eq!(after_restart, after_tick, "the restart changes nothing");
}

/// The END is minted but its signing fails: the END is over at once (`ABORTED`), nothing is sent,
/// the session rests `DRAINING`. A tick over the key that still does not sign changes nothing; the
/// next one over a healthy key makes, signs and sends another END and closes the session over it. The
/// restart changes nothing.
#[tokio::test]
async fn an_end_whose_signing_failed_is_not_closed_over() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    let case = "1a signing failed";
    let first = drain_tick_with(&g, Signer::Fails)
        .await
        .expect("the tick ends in order");
    let why: Vec<&str> = first
        .per_doc_failures()
        .iter()
        .map(|(_, class)| class.as_str())
        .collect();
    let said = "said once, and the drain did not go on to the send step";
    assert_eq!(why, ["offline_session_end_not_signed"], "{said}");
    assert_content_delivered(&g).await;
    let s = snap(&g, &format!("{case}, the END's tick")).await;
    assert_eq!(
        shape(&s),
        ("DRAINING", "GOING_ONLINE", OLPD, Some("ABORTED"), 0),
        "the END minted, not signed, over"
    );
    drain_tick_with(&g, Signer::Fails)
        .await
        .expect("the tick ends in order");
    let still = snap(&g, &format!("{case}, the key still fails")).await;
    assert_eq!(still, s, "a tick over the failing key changes nothing");
    let (after_tick, after_restart) = follow(&g, case).await;
    assert_eq!(
        shape(&after_tick),
        ("CLOSED", "ONLINE", "OPENED", Some("ACK"), 1),
        "the key signs: the next END is made, sent and closed over"
    );
    assert_eq!(after_restart, after_tick, "the restart changes nothing");
}

/// The process dies while the END is signed: the END rests `PREPARED`, the session `DRAINING`.
#[tokio::test]
async fn an_end_whose_signing_the_process_died_in_is_not_closed_over() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    drain_tick_that_crashes(&g, Signer::Crashes).await;
    assert_content_delivered(&g).await;
    assert_a_prepared_end_is_sent_then_closed(&g, "1b died signing").await;
}

// ─── 2. the END SENDING: the process died during the call ───────────────────

/// The process dies during the END's call (after the intent marker): the END rests `SENDING`.
/// Then one more drain tick (the drain went on without a restart): the unresolved call fences the
/// register, so the tick is skipped as over any resting hold — nothing sent, no shift escalated;
/// the restart's boot pass then holds the crashed call (`STOP_MODE`). Nothing is sent twice.
async fn assert_died_sending_then_stopped(shift: Shift, case: &str) {
    let g = gateway().await;
    let end_send = offline_session_ready_to_drain_in(&g, shift).await;
    let shift_before = match shift {
        Shift::OpenedOffline => OLPD,
        Shift::OpenedOnline => "OPENED",
    };
    g.tax.fault_in(end_send, WireFault::Crash);
    drain_tick_that_crashes(&g, Signer::Works).await;
    assert_content_delivered(&g).await;
    let s = snap(&g, &format!("{case}, the END's tick")).await;
    assert_eq!(
        shape(&s),
        ("DRAINING", "GOING_ONLINE", shift_before, Some("SENDING"), 1),
        "fixture: the process died during the END's call"
    );
    let (after_tick, after_restart) = follow(&g, case).await;
    assert_eq!(
        shape(&after_tick),
        ("DRAINING", "GOING_ONLINE", shift_before, Some("SENDING"), 1),
        "the next tick is skipped: sends nothing, moves nothing"
    );
    assert_eq!(
        (after_tick.recovered, after_tick.partial, after_tick.halted),
        (0, 0, 0),
        "no finalize, no stop's row"
    );
    assert_eq!(
        shape(&after_restart),
        ("DRAINING", "STOP_MODE", shift_before, Some("SENDING"), 1),
        "the restart holds the crashed call"
    );
    assert_eq!(after_restart.halted, 0, "no shift escalated");
}

#[tokio::test]
async fn an_end_the_process_died_sending_is_not_closed_over_by_the_next_tick() {
    assert_died_sending_then_stopped(Shift::OpenedOffline, "2a died sending").await;
}

/// The same over a shift opened online before the outage: the finalize has no shift edge to
/// take there, so only the END check keeps the session open.
#[tokio::test]
async fn an_end_the_process_died_sending_over_a_shift_opened_online_is_not_closed_over() {
    assert_died_sending_then_stopped(Shift::OpenedOnline, "2c died sending, online shift").await;
}

/// The same crash, then the restart straight away (the real order after a crash), then a tick:
/// the boot pass holds the crashed call (`STOP_MODE`, the END `SENDING`), the held-document
/// resolver keeps the hold (the stub's `lastChk` cannot be read), the drain does not run while the
/// register is stopped.
#[tokio::test]
async fn an_end_the_process_died_sending_is_not_closed_over_after_the_restart() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    g.tax.fault_in(END_SEND, WireFault::Crash);
    drain_tick_that_crashes(&g, Signer::Works).await;
    assert_content_delivered(&g).await;
    restart(&g).await;
    let after_restart = snap(&g, "2b died sending, after the restart").await;
    let _ = drain_tick(&g).await;
    let after_tick = snap(&g, "2b died sending, after the next tick").await;
    assert_closed_only_over_an_issued_end(&after_restart, "after the restart");
    assert_closed_only_over_an_issued_end(&after_tick, "after the next drain tick");
    assert_eq!(
        shape(&after_restart),
        ("DRAINING", "STOP_MODE", OLPD, Some("SENDING"), 1),
        "the restart holds the crashed call"
    );
    assert_eq!(
        after_tick, after_restart,
        "the stopped register's tick does nothing"
    );
}

// ─── 3. the link dropped before the tax service took the END ────────────────

/// The END's tick and what follows, for a fault the END's own tick already answers with a stop
/// or a hold: the shape after that tick, and the same after the next tick and the restart.
/// `halted` — the stop's rows: one for a refusal, none for a hold.
async fn assert_held_as_it_was(
    g: &Gateway,
    case: &str,
    recorded: usize,
    expected: Shape<'_>,
    halted: i64,
) {
    let first = drain_tick(g).await;
    eprintln!("TRACE {case}, the END's tick: {first:?}");
    assert_content_delivered(g).await;
    let s = snap(g, &format!("{case}, the END's tick")).await;
    assert_closed_only_over_an_issued_end(&s, "after the END's tick");
    assert_eq!(shape(&s), expected, "after the END's tick");
    assert_eq!(
        (s.end_recorded, s.recovered, s.partial, s.halted),
        (recorded, 0, 1, halted),
        "what the tax service holds; no finalize: PARTIAL; the stop's rows"
    );
    let (after_tick, after_restart) = follow(g, case).await;
    assert_eq!(after_tick, s, "the next tick changes nothing");
    assert_eq!(after_restart, s, "the restart changes nothing");
}

/// The link drops before the tax service takes the END: the call is held (`STOP_MODE`, the END
/// `SENDING`), the shift where it was.
#[tokio::test]
async fn an_end_whose_send_failed_on_the_link_is_not_closed_over() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    g.tax.fault_in(END_SEND, WireFault::TransportNotRecorded);
    let held = ("DRAINING", "STOP_MODE", OLPD, Some("SENDING"), 1);
    assert_held_as_it_was(&g, "3 link dropped", 0, held, 0).await;
}

// ─── 4. the END sent and taken, the answer lost ─────────────────────────────

/// The tax service takes the END; the answer to the send is lost: the same hold as a dropped
/// link (the gateway cannot tell them apart).
#[tokio::test]
async fn an_end_whose_send_answer_was_lost_is_not_closed_over() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    g.tax.fault_in(END_SEND, WireFault::AnswerLost);
    let held = ("DRAINING", "STOP_MODE", OLPD, Some("SENDING"), 1);
    assert_held_as_it_was(&g, "4a answer lost", 1, held, 0).await;
}

/// The tax service takes the END and answers with its number; the `lastChk` that confirms it is
/// lost: the END rests `SENT` — ISSUED (its server fiscal number stamped), so the tax service's
/// offline session is closed. UNCHANGED by bd `PRRO_GATE-y84` (the KNOWN GAP pinned in
/// `offline_session_begin_and_restart_drain.rs`): the next tick's crash-recovery finalize closes
/// the session over it, nothing is sent again; the restart's boot (the register `ONLINE`) takes
/// the END on to `KVT1` by `lastChk`, without a send.
#[tokio::test]
async fn an_end_taken_whose_confirmation_was_lost_is_closed_as_issued() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    g.tax.lose_last_chk_after_send(END_SEND);
    let first = drain_tick(&g).await;
    eprintln!("TRACE 4b confirmation lost, the END's tick: {first:?}");
    assert_content_delivered(&g).await;
    let s = snap(&g, "4b confirmation lost, the END's tick").await;
    assert_eq!(
        shape(&s),
        ("DRAINING", "GOING_ONLINE", OLPD, Some("SENT"), 1),
        "fixture: the END taken, its confirmation lost"
    );
    assert_eq!(
        (s.end_issued, s.end_recorded, s.partial),
        (true, 1, 1),
        "fixture"
    );
    let (after_tick, after_restart) = follow(&g, "4b confirmation lost").await;
    assert_eq!(
        shape(&after_tick),
        ("CLOSED", "ONLINE", "OPENED", Some("SENT"), 1),
        "the next tick closes the session over the issued END"
    );
    assert_eq!(
        (after_tick.recovered, after_tick.halted),
        (1, 0),
        "the crash-recovery finalize; no stop"
    );
    assert_eq!(
        shape(&after_restart),
        ("CLOSED", "ONLINE", "OPENED", Some("KVT1"), 1),
        "the restart's boot takes the END on, sends nothing"
    );
}

// ─── 5. the END refused ──────────────────────────────────────────────────────

/// A definite refusal of the END: the END `REJECTED`, the shift where it was, the register still
/// `GOING_ONLINE` (the next END is not due yet: `session_end_refused.rs`).
#[tokio::test]
async fn a_refused_end_is_not_closed_over() {
    let g = gateway().await;
    offline_session_ready_to_drain(&g).await;
    g.tax.fault_in(END_SEND, WireFault::Refuse);
    let refused = ("DRAINING", "GOING_ONLINE", OLPD, Some("REJECTED"), 1);
    assert_held_as_it_was(&g, "5 refused", 0, refused, 0).await;
}

// ─── 7. no END minted: the process died after the last content ACK ──────────

/// A TEST-ONLY trigger standing in for the process dying at the END's mint: the mint's
/// transaction does not commit — exactly what a death before its COMMIT leaves (no END row, no
/// inbox row, the `lnd` not taken). There is no other point to stop at: between the last content
/// document's ACK and the mint the drain makes no call to the tax service or the signer.
const THE_END_MINT_DIES: &str = "CREATE TRIGGER test_the_end_mint_dies \
     BEFORE INSERT ON fiscal_documents WHEN NEW.doc_type = 'OFFLINE_SESSION_END' \
     BEGIN SELECT RAISE(ABORT, 'test: the process dies before the END is minted'); END";

/// Every content document of the session `ACK`, the END never minted (the process died before
/// its mint), the session `DRAINING`, the register `GOING_ONLINE`. Through the real path; only
/// the death is the trigger above, removed again before anything else runs.
async fn content_delivered_end_never_minted(g: &Gateway, case: &str) {
    let pool = g.app.db();
    offline_session_ready_to_drain(g).await;
    sqlx::query(THE_END_MINT_DIES).execute(pool).await.unwrap();
    let died = drain_tick(g).await;
    assert!(died.is_err(), "fixture: the END's mint did not commit");
    sqlx::query("DROP TRIGGER test_the_end_mint_dies")
        .execute(pool)
        .await
        .unwrap();
    assert_content_delivered(g).await;
    let s = snap(g, &format!("{case}, the content's tick")).await;
    assert_eq!(
        shape(&s),
        ("DRAINING", "GOING_ONLINE", OLPD, None, 0),
        "fixture: every content document ACK, no END"
    );
    assert_eq!(
        g.tax.sends(),
        END_SEND,
        "fixture: the content sent, no more"
    );
}

/// The next tick mints the END the session never got, signs and sends it (its first and only
/// send) and, the END `ACK`, closes the session by the crash-recovery finalize — the shift's
/// open delivered (edge 5). The restart changes nothing. (Before `PRRO_GATE-y84` case 7 the
/// tick closed the session with no END: the tax service kept a session with a BEGIN and no END.)
#[tokio::test]
async fn a_session_whose_end_was_never_minted_gets_it_before_it_closes() {
    let g = gateway().await;
    content_delivered_end_never_minted(&g, "7a no END").await;
    let (after_tick, after_restart) = follow(&g, "7a no END").await;
    assert_eq!(
        shape(&after_tick),
        ("CLOSED", "ONLINE", "OPENED", Some("ACK"), 1),
        "the next tick mints, signs and sends the END, then closes"
    );
    assert_eq!(
        (
            after_tick.completed,
            after_tick.recovered,
            after_tick.partial
        ),
        (0, 1, 0),
        "closed by the crash-recovery finalize"
    );
    assert_eq!(after_restart, after_tick, "the restart changes nothing");
}

/// The same, but the link drops at the END's send on that tick: the call is held (`STOP_MODE`,
/// the END `SENDING`, the shift where it was), the session stays `DRAINING`; the restart changes
/// nothing. The END is sent once.
#[tokio::test]
async fn a_session_whose_end_was_never_minted_stays_draining_when_its_send_fails() {
    let g = gateway().await;
    content_delivered_end_never_minted(&g, "7b no END, its send fails").await;
    g.tax.fault_in(0, WireFault::TransportNotRecorded);
    let (after_tick, after_restart) = follow(&g, "7b no END, its send fails").await;
    assert_eq!(
        shape(&after_tick),
        ("DRAINING", "STOP_MODE", OLPD, Some("SENDING"), 1),
        "the call held, the session open"
    );
    assert_eq!(
        (after_tick.recovered, after_tick.partial, after_tick.halted),
        (0, 1, 0),
        "no finalize: PARTIAL, no stop's row"
    );
    assert_eq!(after_restart, after_tick, "the restart changes nothing");
}

/// A session WITHOUT a BEGIN owes no END: the END tells the tax service that the offline session
/// it learned of through the BEGIN is over, and this one was never announced. Every document of
/// it `ACK`, no END: the crash-recovery finalize closes it without one and sends nothing.
/// CRAFTED ledger (a pending-drain shift, the session `DRAINING`, one offline sale already `ACK`,
/// no BEGIN, no END — the shape of the frozen
/// `backlog_drain_finalize.rs::w12_crash_recovery_finalizes_session_when_all_docs_already_ack`):
/// the write path never writes it, since a session's BEGIN is minted before its first offline
/// document.
#[tokio::test]
async fn a_session_without_a_begin_owes_no_end_and_is_closed_without_one() {
    let g = gateway().await;
    let pool = g.app.db();
    let shift = vec![0x5Au8; 16];
    let session = vec![0x5Bu8; 16];
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
           cash_balance_kop, opened_by_cashier_id) \
         VALUES (?, ?, 1, 'OPENED_LOCAL_PENDING_DRAIN', 'OFFLINE', 0, ?)",
    )
    .bind(&shift)
    .bind(FN)
    .bind(CASHIER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'DRAINING', '2026-12-21T00:00:00Z')",
    )
    .bind(&session)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO fiscal_documents ( \
            document_id, request_id, fiscal_number, shift_id, lnd, doc_type, state, \
            backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, signed_by_cashier_id, \
            offline_session_id, offline_fiscal_no, offline_fiscal_date, \
            offline_dps_code, server_fiscal_no \
         ) VALUES ( \
            ?, ?, ?, ?, 1, 'SELL', 'ACK', \
            'b', 't', 'OFFLINE', '2026-12-21T00:00:00Z', \
            '{}', ?, ?, \
            ?, 1, '2026-12-21T00:00:00Z', \
            'CRAFTED-CODE-1', 'CRAFTED-1' \
         )",
    )
    .bind(vec![0x5Cu8; 16])
    .bind(vec![0x5Du8; 16])
    .bind(FN)
    .bind(&shift)
    .bind(vec![0u8; 32])
    .bind(CASHIER)
    .bind(&session)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE node_state SET mode = 'GOING_ONLINE', \
           shift_state = 'OPENED_LOCAL_PENDING_DRAIN', current_shift_id = ?, next_lnd = 2 \
         WHERE fiscal_number = ?",
    )
    .bind(&shift)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();

    let _ = drain_tick(&g).await;
    let s = snap(&g, "no BEGIN, after the tick").await;
    assert_eq!(
        shape(&s),
        ("CLOSED", "ONLINE", "OPENED", None, 0),
        "closed without an END"
    );
    assert_eq!(
        (s.completed, s.recovered, s.partial),
        (0, 1, 0),
        "the crash-recovery finalize"
    );
    assert_eq!(g.tax.sends(), 0, "nothing reaches the tax service");
}
