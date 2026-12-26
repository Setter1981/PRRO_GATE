//! A request for offline codes leaves its intent before the wire, and a request whose process died
//! inside the call is settled like one whose answer was lost (bd `PRRO_GATE-ch3j`).
//!
//! The request moves the tax service's chain tip when it is taken. Before the intent row, a process
//! that died inside the call left nothing in the ledger that explained the tip: the next start
//! blocked the register, or the drain / the next online sale met `-12` and stopped it.
//!
//! Driven over the real ingress, write path, boot reconciliation and supervisor's drain tick
//! (`tests/drain_stop_common`), a stub tax service that checks its chain. The request goes through
//! the production function over a channel that dies, grants or refuses as told ([`CodesCall`]). No
//! tax server is ever contacted.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use drain_stop_common::*;
use prro::admin::AdminError;
use prro::app::App;
use prro::crypto::errors::{CryptoError, SignKind};
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::assert_clean;
use prro::db::models::enums::Severity;
use prro::db::repositories::audit_log;
use prro::operator_actions::OperatorAction;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::server::build_status;
use prro::runtime::supervisor::drain_tick_for_testing;
use prro::services::offline_sync::auto_replenish::{tick_for_register, Memory, Settings};
use prro::services::offline_sync::offline_code_replenish::{
    outstanding_ambiguity, OfflineCodeReplenishService, ReplenishError, ReplenishSummary,
    RequestedBy,
};
use prro::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro::transports::dps::raw_reply::RawSendObservation;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const TN: &str = "12345678";
const INTENT: &str = "OFFLINE_CODES_REQUEST_INTENT";
const RECEIVED: &str = "OFFLINE_CODES_RECEIVED";
const REFUSED: &str = "OFFLINE_CODES_REQUEST_REFUSED";
const NOT_SENT: &str = "OFFLINE_CODES_REQUEST_NOT_SENT";
const AMBIGUOUS: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";
const CLEARED: &str = "OFFLINE_CODES_REQUEST_CLEARED";
const PENDING_CHECK: &str = "CODES_REQUEST_PENDING_CHECK";

// ─── the call ───────────────────────────────────────────────────────────────────────────────────

/// What becomes of the request on the wire.
#[derive(Clone, Copy)]
enum Fate {
    /// The call never comes back; the tax service took the request, or did not.
    Dies { taken: bool },
    /// Taken when it is built on the tax service's tip (else `-12`), and granted.
    Granted,
    /// Refused with this code.
    Refused(i32),
    /// Refused with a code the channel's decoder reads as an authorization failure
    /// (`transports/dps/dto.rs`, `try_decode_check_response`: `-1`, `-13`, `-14`).
    NotAuthorized(i32),
    /// The connection could not be opened: nothing of the request left. The error is the one the
    /// gRPC channel makes of a refused connection.
    NeverLeft,
}

/// The gateway's tax service, with the code request answered by `fate`.
struct CodesCall {
    tax: Arc<TaxService>,
    fate: Fate,
    /// The content hash of every request that left.
    left: Mutex<Vec<String>>,
    /// The tax service has the request (or lost it) and nobody hears back.
    inside: Notify,
}

impl CodesCall {
    fn new(g: &Gateway, fate: Fate) -> Arc<Self> {
        Arc::new(Self {
            tax: Arc::clone(&g.tax),
            fate,
            left: Mutex::new(Vec::new()),
            inside: Notify::new(),
        })
    }
    fn left(&self) -> Vec<String> {
        self.left.lock().unwrap().clone()
    }
}

#[async_trait]
impl DpsChannel for CodesCall {
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        if matches!(self.fate, Fate::NeverLeft) {
            return Err(prro::transports::dps::grpc::scripted_connect_failure_of_a_code_request());
        }
        let signed = envelope.check_sign.clone();
        let hash = hex_of(&content_hash(&signed));
        self.left.lock().unwrap().push(hash.clone());
        let _ = self.tax.ask_offline_codes(envelope).await;
        match self.fate {
            Fate::Dies { taken } => {
                if taken {
                    self.tax.process_code_request();
                }
                self.inside.notify_one();
                std::future::pending().await
            }
            Fate::Granted => {
                let tip = self.tax.last_chk(&fn_sign()).await.expect("its tip");
                let store = hex_of(&content_hash(&tip.data_sign));
                let xml = prro_crypto::cms::signed_data::extract_econtent(&signed).unwrap();
                let chk = mac_of(&xml);
                if chk != store {
                    return Err(DpsError::Server {
                        code: -12,
                        message: format!("ERROR_BAD_HASH_PREV  store {store} chk {chk}"),
                    });
                }
                self.tax.process_code_request();
                Ok(OfflineCodesResponse {
                    codes: (0..3).map(|i| format!("CODE-{}-{i}", &hash[..8])).collect(),
                })
            }
            Fate::Refused(code) => Err(DpsError::Server {
                code,
                message: "stub: refused".into(),
            }),
            Fate::NotAuthorized(code) => Err(DpsError::Authorization {
                code,
                kind: match code {
                    -1 => AuthorizationKind::DocumentReject,
                    _ => AuthorizationKind::FiscalNumberNotRegistered,
                },
                message: "stub: refused".into(),
            }),
            Fate::NeverLeft => unreachable!("answered above"),
        }
    }
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.tax.send_chk(envelope).await
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.tax.send_chk_observed(envelope).await
    }
    async fn last_chk(&self, sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.tax.last_chk(sign).await
    }
    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.tax.ping(envelope).await
    }
    async fn status_rro(&self, sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.tax.status_rro(sign).await
    }
    async fn info_rro(&self, sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.tax.info_rro(sign).await
    }
}

/// Who makes the request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum By {
    /// The service's automatic tick.
    Tick,
    /// The manual command.
    Command,
}

impl By {
    fn recorded(self) -> &'static str {
        match self {
            By::Tick => "automatic",
            By::Command => "manual",
        }
    }
}

/// The manual command's request (`prro admin request-offline-codes` calls exactly this).
async fn command(app: &App, call: &Arc<CodesCall>) -> Result<ReplenishSummary, ReplenishError> {
    let dps: Arc<dyn DpsChannel> = call.clone();
    OfflineCodeReplenishService::new(app.clone(), dps, Arc::new(signing_ctx_for(CASHIER_A)))
        .replenish(FN, TN, 1, 10)
        .await
}

/// The automatic tick's look at the register, which is short of codes.
async fn service_tick(app: &App, call: &CodesCall) {
    let settings = Settings {
        enabled: true,
        min_free: 5,
        batch: 10,
        check_every: Duration::from_secs(60),
        backoff: Duration::from_secs(60),
        reach_timeout: Duration::from_secs(1),
    };
    tick_for_register(
        app,
        call,
        &signing_ctx_for(CASHIER_A),
        None,
        &settings,
        FN,
        &mut Memory::default(),
        Instant::now(),
    )
    .await;
}

/// A request in the middle of its call.
struct Live {
    task: JoinHandle<()>,
    call: Arc<CodesCall>,
}

impl Live {
    async fn start(g: &Gateway, by: By, taken: bool) -> Live {
        let call = CodesCall::new(g, Fate::Dies { taken });
        let (app, inner) = (g.app.clone(), Arc::clone(&call));
        let task = tokio::spawn(async move {
            match by {
                By::Tick => service_tick(&app, &inner).await,
                By::Command => drop(command(&app, &inner).await),
            }
        });
        tokio::time::timeout(Duration::from_secs(30), call.inside.notified())
            .await
            .expect("the request left");
        Live { task, call }
    }
    /// The process dies inside the call: nothing after the wire runs. The request's hash.
    async fn dies(self) -> String {
        self.task.abort();
        assert!(self.task.await.unwrap_err().is_cancelled());
        let left = self.call.left();
        assert_eq!(left.len(), 1, "one request left");
        left[0].clone()
    }
}

// ─── the register ───────────────────────────────────────────────────────────────────────────────

/// A register selling online: the shift open, one sale accepted, no codes.
async fn selling() -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "before", CASH_SALE).await;
    g
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The payloads of the register's rows of `event`, oldest first.
async fn rows(pool: &SqlitePool, event: &str) -> Vec<Value> {
    let rows = audit_rows(pool, event).await;
    assert!(rows.iter().all(|(entity, _)| entity == FN));
    rows.into_iter().map(|(_, payload)| payload).collect()
}

/// `(severity, payload)` of the rows of `event`, oldest first.
async fn audit_severities(pool: &SqlitePool, event: &str) -> Vec<(String, Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT severity, event_payload_json FROM audit_log WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(severity, payload)| (severity, serde_json::from_str(&payload).unwrap()))
        .collect()
}

/// The register's request rows, `(event, request_sha256)`, in the order written.
async fn story(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT event_type, COALESCE(json_extract(event_payload_json, '$.request_sha256'), '-') \
         FROM audit_log WHERE entity_type = 'node_state' AND entity_id = ? \
           AND (event_type LIKE 'OFFLINE_CODES_REQUEST_%' OR event_type = 'OFFLINE_CODES_RECEIVED') \
         ORDER BY audit_id",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn told(events: &[(&str, &str)]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|(event, hash)| (event.to_string(), hash.to_string()))
        .collect()
}

async fn seed(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(last_known_unsigned_xml_sha256)) FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(seed, source)` of every seed witness.
async fn witnesses(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT lower(hex(new_seed)), source FROM chain_seed_transitions \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// What the document of request `idem` chains from.
async fn previous_of(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(fd.previous_hash)) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn outstanding(pool: &SqlitePool) -> bool {
    outstanding_ambiguity(pool, FN).await.unwrap().is_some()
}

fn marked(g: &Gateway) -> bool {
    g.app.unsettled_codes().is_set(FN)
}

async fn attention(pool: &SqlitePool) -> Vec<String> {
    let key_valid_to = chrono::Utc::now() + chrono::Duration::days(300);
    build_status(pool, FN, Some(key_valid_to))
        .await
        .expect("the status")
        .attention
}

/// Every row of `event` is older by the gap and a second.
async fn age(pool: &SqlitePool, event: &str) {
    let done = sqlx::query(
        "UPDATE audit_log SET created_at = datetime(created_at, ?) WHERE event_type = ?",
    )
    .bind(format!("-{} seconds", HELD_RESEND_MIN_GAP_SECS + 1))
    .bind(event)
    .execute(pool)
    .await
    .unwrap();
    assert!(done.rows_affected() > 0, "fixture: {event}");
}

/// The journal takes no row of `event`.
async fn refuse_rows(pool: &SqlitePool, event: &str) {
    let trigger = format!(
        "CREATE TRIGGER test_no_row BEFORE INSERT ON audit_log WHEN NEW.event_type = '{event}' \
         BEGIN SELECT RAISE(ABORT, 'test: refused'); END"
    );
    sqlx::query(&trigger).execute(pool).await.unwrap();
}

/// The one row written for the dead request `request`, made `by`.
async fn assert_recorded_as_lost(pool: &SqlitePool, request: &str, by: By) {
    let intents = rows(pool, INTENT).await;
    let lost = rows(pool, AMBIGUOUS).await;
    assert_eq!((intents.len(), lost.len()), (1, 1), "{intents:?} {lost:?}");
    assert_eq!(lost[0]["cause"], "process_died");
    assert_eq!(lost[0]["request_sha256"], request);
    assert_eq!(lost[0]["built_on_seed"], intents[0]["built_on"]);
    assert_eq!(lost[0]["accepted_lnd"], intents[0]["accepted_lnd"]);
    assert_eq!(lost[0]["asked_by"], by.recorded());
}

/// The dead request was settled as taken, by `trigger`, and nothing is left of it.
async fn assert_confirmed_late(g: &Gateway, request: &str, trigger: &str) {
    let pool = g.app.db();
    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0]["outcome"], "processed");
    assert_eq!(cleared[0]["trigger"], trigger);
    assert_eq!(cleared[0]["request_sha256"], request);
    assert_eq!(
        witnesses(pool).await,
        [(request.to_string(), "T112_CONFIRMED_LATE".to_string())]
    );
    assert!(!outstanding(pool).await);
    assert!(!marked(g), "settled: the mark went with it");
}

// ─── the three situations of the defect: the tax service took the request ───────────────────────

/// (1) The link is up at the start: no block — the start finds the tax service's latest check to be
/// this register's own request, the seed is confirmed late, and the next sale is accepted.
#[tokio::test]
async fn the_link_up_at_the_start_the_seed_is_confirmed_and_the_register_sells() {
    for by in [By::Tick, By::Command] {
        let g = selling().await;
        let request = Live::start(&g, by, true).await.dies().await;
        let g = g.restart().await;
        let pool = g.app.db();

        assert_eq!(node_mode(pool).await, "ONLINE", "{by:?}: not blocked");
        assert!(rows(pool, "TIP_GUARD_STALE_LEDGER").await.is_empty());
        assert_recorded_as_lost(pool, &request, by).await;
        assert_confirmed_late(&g, &request, "boot_tip_guard").await;
        assert_eq!(seed(pool).await, request);

        issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
        assert_eq!(previous_of(pool, "after").await, request);
        g.tax.assert_nothing_registered_twice();
        assert_clean(pool).await;
    }
}

/// (2) The link is down at the start, a sale is issued offline on the old seed, the link comes back:
/// the drain re-chains the undelivered tail onto the request and delivers it.
#[tokio::test]
async fn the_link_down_and_an_offline_sale_the_drain_rechains_and_delivers() {
    let g = selling().await;
    let request = Live::start(&g, By::Tick, true).await.dies().await;
    g.tax.last_chk_down(true);
    let g = g.restart().await;
    let pool = g.app.db();
    assert_recorded_as_lost(pool, &request, By::Tick).await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "offline", CASH_SALE).await;

    g.tax.last_chk_down(false);
    link_back(&g).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;

    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    assert_eq!(doc_state(pool, "offline").await, "ACK");
    let rechained = rows(pool, "OFFLINE_TAIL_RECHAINED").await;
    assert_eq!(rechained.len(), 1);
    assert_eq!(rechained[0]["new_previous_hash"], request);
    assert_confirmed_late(&g, &request, "before_drain").await;

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

/// (3) The link is down at the start and back before the next sale: the start marked the register,
/// the sale's own step asks first, and the sale is accepted — no hold, no stop.
#[tokio::test]
async fn the_link_down_then_up_an_online_sale_settles_it_first() {
    let g = selling().await;
    let request = Live::start(&g, By::Tick, true).await.dies().await;
    g.tax.last_chk_down(true);
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_recorded_as_lost(pool, &request, By::Tick).await;
    assert!(outstanding(pool).await);
    assert!(marked(&g), "the start marks the register");
    assert!(attention(pool).await.contains(&PENDING_CHECK.into()));

    g.tax.last_chk_down(false);
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_eq!(previous_of(pool, "after").await, request);
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_confirmed_late(&g, &request, "before_document").await;
    assert_clean(pool).await;
}

// ─── the tax service did NOT take the request ───────────────────────────────────────────────────

/// Inside the gap the old tip proves nothing — judged by the row the start wrote, not by the older
/// intent: nothing is concluded, nothing moves, and the cashier sees nothing of it: the sale goes
/// out on the seed it always had and is accepted, which ends the ambiguity too.
#[tokio::test]
async fn not_taken_a_sale_inside_the_gap_is_simply_accepted() {
    let g = selling().await;
    let built_on = seed(g.app.db()).await;
    Live::start(&g, By::Tick, false).await.dies().await;
    age(g.app.db(), INTENT).await;
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert!(rows(pool, CLEARED).await.is_empty(), "too soon to conclude");
    assert!(outstanding(pool).await);

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_eq!(previous_of(pool, "after").await, built_on);
    assert!(rows(pool, CLEARED).await.is_empty());
    assert!(witnesses(pool).await.is_empty());
    assert!(!outstanding(pool).await, "a document accepted after it");
    assert_clean(pool).await;
}

/// The gap passed: "not processed" — one Info row, nothing moves, the sale is accepted.
#[tokio::test]
async fn not_taken_after_the_gap_is_concluded_and_nothing_moves() {
    let g = selling().await;
    let built_on = seed(g.app.db()).await;
    let request = Live::start(&g, By::Tick, false).await.dies().await;
    let g = g.restart().await;
    let pool = g.app.db();
    age(pool, AMBIGUOUS).await;

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    let cleared = rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(cleared[0]["outcome"], "not_processed");
    assert_eq!(cleared[0]["request_sha256"], request);
    assert_eq!(previous_of(pool, "after").await, built_on);
    assert!(witnesses(pool).await.is_empty());
    assert!(!marked(&g));
    assert_clean(pool).await;
}

// ─── the intent row ─────────────────────────────────────────────────────────────────────────────

/// While the call is live the intent stands alone, committed: not an ambiguity for any reader — the
/// one reader, the mark, the status (and with it the admin pages). Nobody can take the live request
/// for a dead one: a second request of the register waits for the lease, a second process does not
/// get the database.
#[tokio::test]
async fn a_live_request_is_an_intent_and_nothing_more() {
    for by in [By::Tick, By::Command] {
        let g = selling().await;
        let pool = g.app.db();
        let built_on = seed(pool).await;
        let accepted: i64 = sqlx::query_scalar("SELECT MAX(lnd) FROM fiscal_documents")
            .fetch_one(pool)
            .await
            .unwrap();
        let live = Live::start(&g, by, true).await;
        let request = live.call.left()[0].clone();

        let second = CodesCall::new(&g, Fate::Granted);
        let waits =
            tokio::time::timeout(Duration::from_millis(300), command(&g.app, &second)).await;
        assert!(waits.is_err(), "the lease is held through the whole call");
        assert!(second.left().is_empty());
        let other = App::boot(g.cfg.clone()).await;
        let refused = other.err().expect("one process per database").to_string();
        assert!(
            refused.contains("another prro process is already running"),
            "{refused}"
        );

        assert_eq!(story(pool).await, told(&[(INTENT, &request)]));
        let intent = rows(pool, INTENT).await.remove(0);
        assert_eq!(
            intent,
            serde_json::json!({
                "fiscal_number": FN,
                "request_sha256": request,
                "built_on": built_on,
                "accepted_lnd": accepted,
                "asked_by": by.recorded(),
                "wanted": 10,
                "asked": 10,
                "dead_codes": 0,
            })
        );
        assert!(!outstanding(pool).await);
        assert!(!marked(&g));
        let shown = attention(pool).await;
        assert!(!shown.contains(&PENDING_CHECK.into()), "{by:?}: {shown:?}");
        live.dies().await;
    }
}

/// A granted request, and a refused one: the intent and its outcome, of one hash; the next start
/// finds nothing to record and asks nothing before the next sale.
#[tokio::test]
async fn an_answered_request_leaves_nothing_for_the_next_start() {
    for (fate, outcome) in [(Fate::Granted, RECEIVED), (Fate::Refused(-8), REFUSED)] {
        let g = selling().await;
        let call = CodesCall::new(&g, fate);
        let answer = command(&g.app, &call).await;
        assert_eq!(answer.is_ok(), outcome == RECEIVED, "{answer:?}");
        let request = call.left()[0].clone();
        let expected = told(&[(INTENT, &request), (outcome, &request)]);
        assert_eq!(story(g.app.db()).await, expected);

        let g = g.restart().await;
        let pool = g.app.db();
        assert_eq!(story(pool).await, expected, "nothing to record");
        assert!(!marked(&g));
        assert_eq!(node_mode(pool).await, "ONLINE");
        issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
        assert_clean(pool).await;
    }
}

/// What a request with `fate` leaves behind, asked by the manual command and by the automatic tick:
/// `(who, "no answer" rows, the register marked, questions the next online sale asked over an
/// ordinary sale's)`, and the journal's story of each.
async fn left_behind_by(fate: Fate) -> (Vec<(By, usize, bool, usize)>, Vec<String>) {
    let mut left = Vec::new();
    let mut stories = Vec::new();
    for by in [By::Command, By::Tick] {
        let g = selling().await;
        let pool = g.app.db();
        let asked = g.tax.last_chks();
        issue_online(&g, CASHIER_A, "SELL", "ordinary", CASH_SALE).await;
        let ordinary = g.tax.last_chks() - asked;

        let call = CodesCall::new(&g, fate);
        // No connection: no question can be asked either, until the link is back.
        g.tax.last_chk_down(matches!(fate, Fate::NeverLeft));
        let answer = match by {
            By::Command => format!("{:?}", command(&g.app, &call).await),
            By::Tick => {
                service_tick(&g.app, &call).await;
                "the tick answers nobody".to_string()
            }
        };
        g.tax.last_chk_down(false);
        let events: Vec<String> = story(pool)
            .await
            .into_iter()
            .map(|(event, _)| event)
            .collect();
        let lost = rows(pool, AMBIGUOUS).await;
        let marked = marked(&g);

        let asked = g.tax.last_chks();
        issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
        let more = g.tax.last_chks() - asked - ordinary;
        left.push((by, lost.len(), marked, more));
        stories.push(format!("{by:?}: {answer}; {events:?}; {lost:?}"));
        assert_clean(pool).await;
    }
    (left, stories)
}

/// Nothing is left unsettled by a request the tax service surely did not take.
const NOTHING_UNSETTLED: [(By, usize, bool, usize); 2] =
    [(By::Command, 0, false, 0), (By::Tick, 0, false, 0)];

/// The connection never opened: the request was not sent, so there is no answer to wait for — no
/// "no answer" row, no mark, and the next sale asks nothing about it. (Who gets here with the link
/// down: the maintenance page's button, which asks over the service's channel and tries nothing
/// first. `prro admin request-offline-codes` opens its own connection before the request and stops
/// there; the service's tick tries the address first — `service_tick` gives it none — so for these
/// two the link has to go down in between.)
#[tokio::test]
async fn a_request_that_never_left_is_not_a_lost_answer() {
    let (left, stories) = left_behind_by(Fate::NeverLeft).await;
    assert_eq!(left, NOTHING_UNSETTLED, "{stories:#?}");
}

/// Its row says so plainly, and is the outcome of its intent: the next start has nothing to record.
#[tokio::test]
async fn a_request_that_never_left_is_on_record_as_not_sent() {
    let g = selling().await;
    let call = CodesCall::new(&g, Fate::NeverLeft);
    let before = seed(g.app.db()).await;

    let answer = command(&g.app, &call).await;
    assert!(
        matches!(answer, Err(ReplenishError::NotSent(_))),
        "{answer:?}"
    );
    service_tick(&g.app, &call).await;

    let pool = g.app.db();
    let intents = rows(pool, INTENT).await;
    let not_sent: Vec<(String, Value)> = audit_severities(pool, NOT_SENT).await;
    assert_eq!((intents.len(), not_sent.len()), (2, 2), "{not_sent:?}");
    for (intent, (severity, row)) in intents.iter().zip(&not_sent) {
        assert_eq!(severity, "WARNING");
        assert_eq!(row["request_sha256"], intent["request_sha256"]);
        assert!(row["error"].as_str().unwrap().contains("Unavailable"));
    }
    assert_eq!(seed(pool).await, before);
    // The automatic request rests after it, as after any failure before the wire; no stop.
    let failed = audit_rows(pool, "AUTO_REPLENISH_LOCAL_FAILURE").await;
    assert_eq!(failed.len(), 1);

    let written = story(pool).await;
    let g = g.restart().await;
    assert_eq!(story(g.app.db()).await, written, "nothing to record");
    assert!(!marked(&g));
}

/// `-3` ("could not save") answers, and does not tell whether the request was taken — for a document
/// it is no refusal either.
#[tokio::test]
async fn a_request_the_tax_service_could_not_save_is_not_a_refused_one() {
    let (left, stories) = left_behind_by(Fate::Refused(-3)).await;
    assert_eq!(
        left,
        [(By::Command, 1, true, 1), (By::Tick, 1, true, 1)],
        "{stories:#?}"
    );
}

/// The tax service answered: a definite refusal, whatever its code.
#[tokio::test]
async fn a_request_refused_as_not_authorized_is_not_a_lost_answer() {
    let mut told = Vec::new();
    for code in [-1, -13, -14] {
        let (left, _) = left_behind_by(Fate::NotAuthorized(code)).await;
        told.push((code, left));
    }
    let correct = [-1, -13, -14].map(|code| (code, NOTHING_UNSETTLED.to_vec()));
    assert_eq!(told, correct);
}

/// Signs nothing.
struct NoSignature;

#[async_trait]
impl CryptoProvider for NoSignature {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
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
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("fetch_cert_by_ski is not exercised here");
    }
}

/// A request refused before the wire — nothing to ask for, no signature, an undelivered offline
/// backlog — leaves no intent, so the next start finds none without an outcome.
#[tokio::test]
async fn a_request_refused_before_the_wire_leaves_no_intent() {
    let g = selling().await;
    let call = CodesCall::new(&g, Fate::Granted);
    let mut unsigned = signing_ctx_for(CASHIER_A);
    unsigned.provider = Arc::new(NoSignature);
    let signed = signing_ctx_for(CASHIER_A);
    let ask = |ctx, size| {
        let (app, call) = (&g.app, call.as_ref());
        OfflineCodeReplenishService::replenish_signed_by(
            app,
            call,
            ctx,
            FN,
            TN,
            1,
            size,
            RequestedBy::Operator,
        )
    };
    let nothing_asked = ask(&signed, 0).await;
    assert!(
        matches!(nothing_asked, Err(ReplenishError::T112Build(_))),
        "{nothing_asked:?}"
    );
    let no_signature = ask(&unsigned, 10).await;
    assert!(
        matches!(no_signature, Err(ReplenishError::Sign(_))),
        "{no_signature:?}"
    );
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "offline", CASH_SALE).await;
    let backlog = ask(&signed, 10).await;
    assert!(
        matches!(backlog, Err(ReplenishError::UndrainedOfflineBacklog { .. })),
        "{backlog:?}"
    );

    assert!(call.left().is_empty());
    assert_eq!(story(g.app.db()).await, told(&[]));
    let g = g.restart().await;
    assert_eq!(story(g.app.db()).await, told(&[]));
}

/// The intent cannot be written: the request is not sent, and nothing else is left of it.
#[tokio::test]
async fn without_the_intent_on_record_nothing_is_sent() {
    let g = selling().await;
    let pool = g.app.db();
    sqlx::query(
        "CREATE TRIGGER test_no_intent BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'OFFLINE_CODES_REQUEST_INTENT' \
         BEGIN SELECT RAISE(ABORT, 'test: refused'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let before = seed(pool).await;
    let call = CodesCall::new(&g, Fate::Granted);

    let answer = command(&g.app, &call).await;

    assert!(
        matches!(answer, Err(ReplenishError::IntentNotRecorded(_))),
        "{answer:?}"
    );
    assert!(call.left().is_empty(), "not sent");
    assert_eq!(story(pool).await, told(&[]));
    assert_eq!(seed(pool).await, before);
    // The automatic request takes it for a failure on this side, not for a fork.
    service_tick(&g.app, &call).await;
    assert!(call.left().is_empty(), "not sent");
    let failed = audit_rows(pool, "AUTO_REPLENISH_LOCAL_FAILURE").await;
    assert_eq!(failed.len(), 1);
}

// ─── the start ──────────────────────────────────────────────────────────────────────────────────

/// Two starts in a row with nobody to ask: the dead request is recorded once.
#[tokio::test]
async fn two_starts_record_a_dead_request_once() {
    let g = selling().await;
    let request = Live::start(&g, By::Tick, true).await.dies().await;
    g.tax.last_chk_down(true);
    let g = g.restart().await;
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(
        story(pool).await,
        told(&[(INTENT, &request), (AMBIGUOUS, &request)])
    );
    assert!(marked(&g));
}

/// Another request's outcome says nothing about a dead one: with a later request refused, the start
/// still records the first — the one the tax service took. (Crafted: the second request's two rows
/// are written straight into the journal.)
#[tokio::test]
async fn another_requests_refusal_does_not_settle_a_dead_one() {
    let g = selling().await;
    let request = Live::start(&g, By::Tick, true).await.dies().await;
    let other = "5a".repeat(32);
    let mut second = rows(g.app.db(), INTENT).await.remove(0);
    second["request_sha256"] = other.clone().into();
    for event in [INTENT, REFUSED] {
        audit_log::append(
            g.app.db(),
            "node_state",
            FN,
            event,
            Severity::Info,
            None,
            Some(&second.to_string()),
        )
        .await
        .unwrap();
    }

    let g = g.restart().await;
    let pool = g.app.db();

    assert_eq!(
        story(pool).await,
        told(&[
            (INTENT, &request),
            (INTENT, &other),
            (REFUSED, &other),
            (AMBIGUOUS, &request),
            (CLEARED, &request),
        ])
    );
    assert_confirmed_late(&g, &request, "boot_tip_guard").await;
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    assert_clean(pool).await;
}

/// The codes cannot be stored: the transaction that stores a granted request fails once.
async fn granted_and_not_stored(g: &Gateway) -> String {
    let pool = g.app.db();
    sqlx::query(
        "CREATE TRIGGER test_not_stored BEFORE INSERT ON offline_codes \
         BEGIN SELECT RAISE(ABORT, 'test: refused'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let call = CodesCall::new(g, Fate::Granted);
    let answer = command(&g.app, &call).await;
    assert!(
        matches!(answer, Err(ReplenishError::Internal(_))),
        "{answer:?}"
    );
    sqlx::query("DROP TRIGGER test_not_stored")
        .execute(pool)
        .await
        .unwrap();
    let request = call.left()[0].clone();
    assert_eq!(story(pool).await, told(&[(INTENT, &request)]));
    assert!(marked(g), "the register is marked");
    request
}

/// The tax service granted the request and the transaction that stores the codes failed: no outcome
/// row, the seed behind the tax service's tip. The next start settles it as a lost answer: the seed
/// is confirmed late, without codes.
#[tokio::test]
async fn granted_and_not_stored_the_next_start_confirms_the_seed() {
    let g = selling().await;
    let request = granted_and_not_stored(&g).await;
    let g = g.restart().await;
    let pool = g.app.db();
    assert_confirmed_late(&g, &request, "boot_tip_guard").await;
    let codes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM offline_codes")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(codes, 0);
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    assert_clean(pool).await;
}

// ─── the service lives on without the outcome on record ────────────────────────────────────────

/// Granted and not stored, and the next thing is an ONLINE sale: the register is marked, the sale's
/// own step records the dead intent, settles it — no codes — and the sale is accepted, no `-12`.
#[tokio::test]
async fn granted_and_not_stored_the_next_online_sale_settles_it_first() {
    let g = selling().await;
    let request = granted_and_not_stored(&g).await;
    let pool = g.app.db();

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_eq!(previous_of(pool, "after").await, request);
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        story(pool).await,
        told(&[
            (INTENT, &request),
            (AMBIGUOUS, &request),
            (CLEARED, &request)
        ])
    );
    assert_recorded_as_lost(pool, &request, By::Command).await;
    assert_confirmed_late(&g, &request, "before_document").await;
    let codes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM offline_codes")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(codes, 0);
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

/// The same, and a person rechecks the tip before the sale (refused: the register is not blocked).
/// The recheck brings the mark in line with the ledger, so the dead intent is on record first: the
/// mark survives, and the sale settles the request before it is signed.
#[tokio::test]
async fn granted_and_not_stored_a_tip_recheck_does_not_lose_the_mark() {
    let g = selling().await;
    let request = granted_and_not_stored(&g).await;
    let pool = g.app.db();

    let recheck = OperatorAction::RecheckTip {
        fiscal_number: FN.to_string(),
    };
    let answer = runner(&g).execute(&recheck, None).await;
    assert!(
        matches!(answer, Err(AdminError::NotBlocked { .. })),
        "the register is not blocked"
    );
    assert!(marked(&g), "the mark survives the recheck");
    assert_recorded_as_lost(pool, &request, By::Command).await;

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_eq!(previous_of(pool, "after").await, request);
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_confirmed_late(&g, &request, "before_document").await;
    assert_clean(pool).await;
}

/// The same, and the next thing is an OFFLINE sale: it asks nobody, but the dead intent is on record
/// as a lost answer, so the drain re-chains the tail and delivers it.
#[tokio::test]
async fn granted_and_not_stored_an_offline_sale_leaves_it_to_the_drain() {
    let g = selling().await;
    let request = granted_and_not_stored(&g).await;
    let pool = g.app.db();
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "offline", CASH_SALE).await;
    assert_recorded_as_lost(pool, &request, By::Command).await;

    link_back(&g).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;

    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(doc_state(pool, "offline").await, "ACK");
    assert_confirmed_late(&g, &request, "before_drain").await;
    assert_clean(pool).await;
}

/// A refusal whose row could not be written marks the register too: the next sale records the
/// request; the tax service did not take it, so the sale is simply accepted.
#[tokio::test]
async fn a_refusal_that_could_not_be_recorded_marks_the_register() {
    let g = selling().await;
    let pool = g.app.db();
    refuse_rows(pool, REFUSED).await;
    let call = CodesCall::new(&g, Fate::Refused(-8));
    let answer = command(&g.app, &call).await;
    assert!(
        matches!(answer, Err(ReplenishError::DpsServer { code: -8, .. })),
        "{answer:?}"
    );
    let request = call.left()[0].clone();
    assert_eq!(story(pool).await, told(&[(INTENT, &request)]));
    assert!(marked(&g));

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_recorded_as_lost(pool, &request, By::Command).await;
    assert!(witnesses(pool).await.is_empty());
    assert!(!outstanding(pool).await);
    assert_clean(pool).await;
}

/// The conversion itself cannot write: the step never refuses the document, and the register stays
/// marked for the next one. (The tax service did not take this request, so the sale is accepted.)
#[tokio::test]
async fn a_conversion_that_cannot_write_lets_the_sale_go_and_keeps_the_mark() {
    let g = selling().await;
    let pool = g.app.db();
    let request = Live::start(&g, By::Tick, false).await.dies().await;
    refuse_rows(pool, AMBIGUOUS).await;
    g.app.unsettled_codes().set(FN);

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_eq!(story(pool).await, told(&[(INTENT, &request)]));
    assert!(marked(&g));
}

/// An unmarked register does not look for a dead request before a document: the intent stays as it
/// is. (Crafted: a dead call in a process that lives on; the tax service did not take it.)
#[tokio::test]
async fn an_unmarked_register_does_not_look_before_a_document() {
    let g = selling().await;
    let pool = g.app.db();
    let request = Live::start(&g, By::Tick, false).await.dies().await;
    assert!(!marked(&g));

    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;

    assert_eq!(story(pool).await, told(&[(INTENT, &request)]));
}

// ─── the next request, before any start's reconciliation ────────────────────────────────────────

/// The process of `g` is gone and another opened its database, reconciling nothing — what the
/// manual command is with the service stopped.
async fn opened_by_the_command(mut g: Gateway) -> Gateway {
    g.app.db().close().await;
    g.app.db_secure().close().await;
    let Gateway { app, wp, .. } = g;
    drop(wp);
    drop(app);
    g.app = App::boot(g.cfg.clone()).await.expect("the database");
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
    g
}

/// The first request — dead inside its call, or granted and not stored — was taken; `g`'s next
/// request settles it before it is built: the seed is confirmed late, the new request is built on
/// it and granted (no `-12`), and the register sells.
async fn assert_the_next_request_settles(g: Gateway, first: &str) {
    let pool = g.app.db();
    let call = CodesCall::new(&g, Fate::Granted);
    let answer = command(&g.app, &call).await;
    assert_eq!(answer.expect("granted").codes_received, 3);

    let second = call.left()[0].clone();
    assert_eq!(
        story(pool).await,
        told(&[
            (INTENT, first),
            (AMBIGUOUS, first),
            (CLEARED, first),
            (INTENT, &second),
            (RECEIVED, &second),
        ])
    );
    assert_eq!(rows(pool, AMBIGUOUS).await[0]["cause"], "process_died");
    let cleared = rows(pool, CLEARED).await.remove(0);
    assert_eq!(cleared["outcome"], "processed");
    assert_eq!(cleared["trigger"], "before_request");
    assert_eq!(rows(pool, INTENT).await[1]["built_on"], first);
    assert_eq!(seed(pool).await, second);
    assert!(!marked(&g));

    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    assert_eq!(previous_of(pool, "after").await, second);
    assert_clean(pool).await;
}

/// The service died inside the call after the tax service took the request, and the manual command
/// runs before any start's reconciliation.
#[tokio::test]
async fn the_manual_command_before_any_start_settles_the_dead_request_first() {
    let g = selling().await;
    let request = Live::start(&g, By::Tick, true).await.dies().await;
    let g = opened_by_the_command(g).await;
    assert_the_next_request_settles(g, &request).await;
}

/// Granted and not stored, in a service that goes on: the next request settles it the same way.
#[tokio::test]
async fn granted_and_not_stored_the_next_request_confirms_the_seed() {
    let g = selling().await;
    let request = granted_and_not_stored(&g).await;
    assert_the_next_request_settles(g, &request).await;
}

/// The next request cannot ask about the dead one: it is refused, nothing leaves — and the register
/// is marked, so the next online sale asks first.
#[tokio::test]
async fn a_dead_request_the_next_one_cannot_settle_marks_the_register() {
    let g = selling().await;
    let request = Live::start(&g, By::Tick, true).await.dies().await;
    let g = opened_by_the_command(g).await;
    let pool = g.app.db();
    g.tax.last_chk_down(true);
    let call = CodesCall::new(&g, Fate::Granted);

    let answer = command(&g.app, &call).await;

    assert!(
        matches!(answer, Err(ReplenishError::PendingClear { .. })),
        "{answer:?}"
    );
    assert!(call.left().is_empty(), "nothing left");
    assert_recorded_as_lost(pool, &request, By::Tick).await;
    assert!(marked(&g));

    g.tax.last_chk_down(false);
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    assert_confirmed_late(&g, &request, "before_document").await;
    assert_clean(pool).await;
}
