//! Codes spent on documents the tax service will never be given are asked for on top of the usable
//! ones wanted (bd `PRRO_GATE-3ckw`).
//!
//! The tax service answers a code request with the register's WHOLE stock of codes it has not seen
//! used, topped up to the size asked for (live E42 / E45 / E47 / E51 / E55). A code on a document a
//! person ruled "not accepted", or on one cancelled behind it, is unused there for ever: it comes
//! back in every answer and takes the place of a fresh one, so the register's pool only shrank.
//!
//! The stub ([`Stock`]) keeps such a stock. The requests go through the production function, by its
//! three callers. No tax server is ever contacted.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use drain_stop_common::*;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config::{self as fn_cfg, NewFnConfig};
use prro::db::repositories::offline_sessions::codes_spent_never_delivered;
use prro::operator_actions::{ActionRunner, OperatorAction};
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::services::offline_sync::auto_replenish::{
    self, is_stopped, tick_for_register, Memory, Outcome, Settings, Why, BATCH_CAP,
};
use prro::services::offline_sync::offline_code_replenish::{
    OfflineCodeReplenishService, ReplenishError, ReplenishSummary,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    scripted_observation, CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo,
    StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const INTENT: &str = "OFFLINE_CODES_REQUEST_INTENT";
const RECEIVED: &str = "OFFLINE_CODES_RECEIVED";
const REFUSED: &str = "OFFLINE_CODES_REQUEST_REFUSED";
const AMBIGUOUS: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";
const CANNOT_BE_FILLED: &str = "OFFLINE_CODES_POOL_CANNOT_BE_FILLED";

// ─── the tax service ────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Answers {
    /// The whole unused stock, topped up to the size asked for.
    Stock,
    Refusal,
    Nothing,
}

struct Stock {
    answers: Answers,
    /// The codes of the register it has not seen used.
    unused: Mutex<Vec<String>>,
    /// The size of every request that left, as its signed XML says it.
    sizes: Mutex<Vec<usize>>,
}

impl Stock {
    fn new(answers: Answers, unused: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            answers,
            unused: Mutex::new(unused),
            sizes: Mutex::new(Vec::new()),
        })
    }
    fn sizes(&self) -> Vec<usize> {
        self.sizes.lock().unwrap().clone()
    }
}

/// The size asked for in a signed code request.
fn size_of(signed: &[u8]) -> usize {
    let xml = prro_crypto::cms::signed_data::extract_econtent(signed).expect("an attached CMS");
    let text = String::from_utf8(xml).unwrap();
    let from = text.find("SIZE='").expect("a SIZE") + "SIZE='".len();
    let to = from + text[from..].find('\'').unwrap();
    text[from..to].parse().unwrap()
}

fn silent<T>() -> Result<T, DpsError> {
    Err(DpsError::Transport("stub: no answer".into()))
}

#[async_trait]
impl DpsChannel for Stock {
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        let size = size_of(&envelope.check_sign);
        self.sizes.lock().unwrap().push(size);
        match self.answers {
            Answers::Stock => {
                let mut unused = self.unused.lock().unwrap();
                while unused.len() < size {
                    let fresh = format!("FRESH-{}", unused.len());
                    unused.push(fresh);
                }
                Ok(OfflineCodesResponse {
                    codes: unused.clone(),
                })
            }
            Answers::Refusal => Err(DpsError::Server {
                code: -8,
                message: "stub: refused".into(),
            }),
            Answers::Nothing => silent(),
        }
    }
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        silent()
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        scripted_observation(self.send_chk(envelope).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        silent()
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        silent()
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        silent()
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        silent()
    }
}

// ─── the register's ledger ──────────────────────────────────────────────────────────────────────

/// A document in `state`; its number.
async fn document(pool: &SqlitePool, state: &str, server_no: Option<&str>, ruled: bool) -> i64 {
    let lnd: i64 = sqlx::query_scalar("SELECT 1000 + COUNT(*) FROM fiscal_documents")
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, state, \
            backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, offline_fiscal_no, server_fiscal_no, chain_superseded_at) \
         VALUES (CAST(printf('%016d', ?1) AS BLOB), CAST(printf('%016d', ?1) AS BLOB), ?2, ?1, \
            'SELL', ?3, 'b', 't', 'OFFLINE', '2026-12-24T12:00:00Z', '{}', zeroblob(32), ?1, ?4, \
            CASE WHEN ?5 THEN CURRENT_TIMESTAMP END)",
    )
    .bind(lnd)
    .bind(FN)
    .bind(state)
    .bind(server_no)
    .bind(ruled)
    .execute(pool)
    .await
    .expect("a document");
    lnd
}

/// A code of `register` spent on the document numbered `document` (`None` — on nothing named).
async fn spent_code(pool: &SqlitePool, register: &str, code: Option<&str>, document: Option<i64>) {
    sqlx::query(
        "INSERT INTO offline_codes(fiscal_number, code_lnd, dps_code, consumed_at, \
            consumed_by_document_id) \
         VALUES (?1, (SELECT COALESCE(MAX(code_lnd), 0) + 1 FROM offline_codes \
                      WHERE fiscal_number = ?1), \
                 ?2, CURRENT_TIMESTAMP, \
                 CASE WHEN ?3 IS NOT NULL THEN CAST(printf('%016d', ?3) AS BLOB) END)",
    )
    .bind(register)
    .bind(code)
    .bind(document)
    .execute(pool)
    .await
    .expect("a code");
}

/// `count` codes spent on documents cancelled behind a ruled-out one; the codes themselves, which
/// the tax service holds as unused.
async fn dead(g: &Gateway, count: usize) -> Vec<String> {
    let pool = g.app.db();
    let mut codes = Vec::new();
    for _ in 0..count {
        let lnd = document(pool, "CANCELLED", None, false).await;
        codes.push(format!("DEAD-{lnd}"));
        spent_code(pool, FN, codes.last().map(String::as_str), Some(lnd)).await;
    }
    codes
}

async fn free_codes(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes \
         WHERE fiscal_number = ? AND consumed_at IS NULL AND dps_code IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn payloads(pool: &SqlitePool, event: &str) -> Vec<Value> {
    let rows = audit_rows(pool, event).await;
    rows.into_iter().map(|(_, payload)| payload).collect()
}

/// `(wanted, asked, dead_codes)` of every row of `event`.
async fn numbers(pool: &SqlitePool, event: &str) -> Vec<[Option<i64>; 3]> {
    payloads(pool, event)
        .await
        .iter()
        .map(|row| ["wanted", "asked", "dead_codes"].map(|key| row[key].as_i64()))
        .collect()
}

fn told(wanted: i64, asked: i64, dead: i64) -> [Option<i64>; 3] {
    [Some(wanted), Some(asked), Some(dead)]
}

// ─── the three callers ──────────────────────────────────────────────────────────────────────────

/// The function the manual command calls.
async fn command(
    g: &Gateway,
    stock: &Arc<Stock>,
    wanted: u32,
) -> Result<ReplenishSummary, ReplenishError> {
    let dps: Arc<dyn DpsChannel> = stock.clone();
    OfflineCodeReplenishService::new(g.app.clone(), dps, Arc::new(signing_ctx_for(CASHIER_A)))
        .replenish(FN, "12345678", 1, wanted)
        .await
}

/// One look of the automation, with this minimum and batch.
async fn look(g: &Gateway, stock: &Stock, min_free: i64, batch: i64) -> Outcome {
    tick_for_register(
        &g.app,
        stock,
        &signing_ctx_for(CASHIER_A),
        None,
        &Settings {
            enabled: true,
            min_free,
            batch,
            check_every: Duration::from_secs(60),
            backoff: Duration::from_secs(60),
            reach_timeout: Duration::from_secs(1),
        },
        FN,
        &mut Memory::default(),
        Instant::now(),
    )
    .await
}

struct Keys;
#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        _: &Path,
        _: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx_for(operator_id))
    }
}

// ─── the read ───────────────────────────────────────────────────────────────────────────────────

/// Every state a document can be in, and each code that is not on such a document: what adds to the
/// count and what does not.
#[tokio::test]
async fn only_the_codes_on_documents_that_will_never_be_delivered_are_counted() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let other = "4000005552";
    fn_cfg::insert(
        pool,
        &NewFnConfig {
            fiscal_number: other.into(),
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

    let mut expected = 0;
    // (state, the tax service's number, ruled "not accepted", counted)
    for (state, server_no, ruled, counted) in [
        ("CANCELLED", None, false, true),
        ("ABORTED", None, false, true),
        ("REJECTED", None, false, true),
        ("REJECTED", Some("77"), false, false),
        (RMR, None, true, true),
        (RMR, None, false, false),
        ("OFFLINE_LOCAL_ACK", None, false, false),
        ("ACK", Some("78"), false, false),
        ("PREPARED", None, false, false),
        ("SIGNED", None, false, false),
        ("ENCRYPTED", None, false, false),
        ("SENDING", None, false, false),
        ("SENT", Some("79"), false, false),
        ("KVT1", Some("80"), false, false),
        ("KVT2", Some("81"), false, false),
        ("ERROR_RETRYABLE", None, false, false),
    ] {
        let lnd = document(pool, state, server_no, ruled).await;
        spent_code(pool, FN, Some(&format!("CODE-{lnd}")), Some(lnd)).await;
        expected += i64::from(counted);
        assert_eq!(
            codes_spent_never_delivered(pool, FN).await.unwrap(),
            expected,
            "{state}, number {server_no:?}, ruled {ruled}"
        );
    }

    // A code spent on no document named, an ordinal the tax service never issued, a free code.
    spent_code(pool, FN, Some("NO-DOCUMENT"), None).await;
    let cancelled = document(pool, "CANCELLED", None, false).await;
    spent_code(pool, FN, None, Some(cancelled)).await;
    prro::admin::seed_dps_offline_codes(pool, FN, &["FREE".to_string()])
        .await
        .unwrap();
    assert_eq!(
        codes_spent_never_delivered(pool, FN).await.unwrap(),
        expected
    );
    assert_eq!(codes_spent_never_delivered(pool, other).await.unwrap(), 0);
}

// ─── the request ────────────────────────────────────────────────────────────────────────────────

/// Three dead codes, ten wanted: thirteen asked for, ten usable codes in the pool. Asked again, the
/// same list comes back and the pool stays full; a register without dead codes asks for what is
/// wanted.
#[tokio::test]
async fn the_dead_codes_are_asked_for_on_top_and_the_pool_holds_what_was_wanted() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let stock = Stock::new(Answers::Stock, dead(&g, 3).await);

    let first = command(&g, &stock, 10).await.expect("granted");
    assert_eq!(stock.sizes(), [13]);
    assert_eq!((first.inserted, first.deduped), (10, 3));
    assert_eq!(free_codes(pool).await, 10);
    assert_eq!(numbers(pool, INTENT).await, [told(10, 13, 3)]);
    assert_eq!(numbers(pool, RECEIVED).await, [told(10, 13, 3)]);

    let again = command(&g, &stock, 10).await.expect("granted");
    assert_eq!((again.inserted, again.deduped), (0, 13));
    assert_eq!(free_codes(pool).await, 10);

    let g = gateway(Seam::Closed).await;
    let stock = Stock::new(Answers::Stock, Vec::new());
    command(&g, &stock, 10).await.expect("granted");
    assert_eq!(stock.sizes(), [10]);
    assert_eq!(numbers(g.app.db(), INTENT).await, [told(10, 10, 0)]);
}

/// A refused request and one whose answer was lost carry the same three numbers in their rows.
#[tokio::test]
async fn a_request_that_brought_nothing_records_the_numbers_too() {
    for (answers, outcome) in [(Answers::Refusal, REFUSED), (Answers::Nothing, AMBIGUOUS)] {
        let g = gateway(Seam::Closed).await;
        let stock = Stock::new(answers, dead(&g, 2).await);
        command(&g, &stock, 5).await.expect_err("no codes");
        assert_eq!(stock.sizes(), [7]);
        assert_eq!(numbers(g.app.db(), INTENT).await, [told(5, 7, 2)]);
        assert_eq!(numbers(g.app.db(), outcome).await, [told(5, 7, 2)]);
    }
}

/// The sum is never above the cap: what is recorded is what was sent.
#[tokio::test]
async fn the_sum_is_capped() {
    let cap = BATCH_CAP;
    for (wanted, dead_codes, asked) in [(cap - 3, 2, cap - 1), (cap - 3, 3, cap), (cap - 3, 4, cap)]
    {
        let g = gateway(Seam::Closed).await;
        let stock = Stock::new(Answers::Refusal, dead(&g, dead_codes as usize).await);
        command(&g, &stock, wanted as u32).await.expect_err("no");
        assert_eq!(stock.sizes(), [asked as usize]);
        let expected = [told(wanted, asked, dead_codes)];
        assert_eq!(numbers(g.app.db(), INTENT).await, expected);
        assert_eq!(numbers(g.app.db(), REFUSED).await, expected);
    }
}

/// No codes wanted is still refused before anything leaves, whatever is dead.
#[tokio::test]
async fn a_request_for_nothing_is_not_made_for_the_dead_codes() {
    let g = gateway(Seam::Closed).await;
    let stock = Stock::new(Answers::Stock, dead(&g, 3).await);
    let refused = command(&g, &stock, 0).await.expect_err("nothing wanted");
    assert!(matches!(refused, ReplenishError::T112Build(_)), "{refused}");
    assert!(stock.sizes().is_empty());
    assert!(numbers(g.app.db(), INTENT).await.is_empty());
}

/// The operator's action asks the same way: one implementation, two entrances.
#[tokio::test]
async fn the_operators_action_asks_for_the_dead_codes_on_top() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let stock = Stock::new(Answers::Stock, dead(&g, 3).await);
    let dps: Arc<dyn DpsChannel> = stock.clone();
    let registry = BindingsRegistry::build_from_db(g.app.db_secure(), pool, dps, &Keys)
        .await
        .expect("the bindings");
    let action = OperatorAction::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: Some(10),
        di: 1,
    };
    ActionRunner::in_service(g.app.clone(), RegistryHandle::fixed(Arc::new(registry)))
        .execute(&action, None)
        .await
        .expect("granted");
    assert_eq!(stock.sizes(), [13]);
    assert_eq!(free_codes(pool).await, 10);
    assert_eq!(numbers(pool, INTENT).await, [told(10, 13, 3)]);
    assert_eq!(numbers(pool, RECEIVED).await, [told(10, 13, 3)]);
}

/// Without a size (the maintenance page's button, the bare command) the operator's action asks for
/// the number in force: the gateway's for a register that has none of its own — the number its
/// settings page shows and the automatic request asks for —, its own when it has one.
#[tokio::test]
async fn the_operators_action_without_a_size_asks_for_the_number_in_force() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let stock = Stock::new(Answers::Stock, Vec::new());
    let dps: Arc<dyn DpsChannel> = stock.clone();
    let registry = BindingsRegistry::build_from_db(g.app.db_secure(), pool, dps, &Keys)
        .await
        .expect("the bindings");
    let runner = ActionRunner::in_service(g.app.clone(), RegistryHandle::fixed(Arc::new(registry)));
    let action = OperatorAction::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: None,
        di: 1,
    };
    let general = g.app.config().offline.auto_replenish();
    assert_eq!(general.batch, 500);
    for (own, asked) in [(0, 500), (30, 30)] {
        sqlx::query("UPDATE fiscal_number_config SET max_offline_codes = ?")
            .bind(own)
            .execute(pool)
            .await
            .unwrap();
        runner.execute(&action, None).await.expect("granted");
        assert_eq!(stock.sizes().last(), Some(&asked), "own number {own}");
    }
    assert_eq!(stock.sizes().len(), 2);
}

// ─── the automation ─────────────────────────────────────────────────────────────────────────────

/// The tick wants its batch and gets that many usable codes: it does not come back for more.
#[tokio::test]
async fn the_automatic_request_fills_the_pool_over_the_dead_codes() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let stock = Stock::new(Answers::Stock, dead(&g, 8).await);

    let granted = look(&g, &stock, 5, 10).await;
    assert_eq!(granted, Outcome::Granted { inserted: 10 });
    assert_eq!(stock.sizes(), [18]);
    assert_eq!(free_codes(g.app.db()).await, 10);
    let again = look(&g, &stock, 5, 10).await;
    assert_eq!(again, Outcome::NotAsked(Why::EnoughCodes));
}

/// Even the largest request would leave the pool at the minimum: nothing is asked, one warning
/// while the numbers stand, another when they change — and the automation is not stopped by it.
#[tokio::test]
async fn a_pool_that_cannot_be_filled_is_said_once() {
    let (min, batch) = (BATCH_CAP - 5, BATCH_CAP);
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let mut codes = dead(&g, 5).await;
    let stock = Stock::new(Answers::Stock, Vec::new());
    let row = |dead: i64| json!({ "dead_codes": dead, "cap": BATCH_CAP, "threshold": min });
    let not_asked = Outcome::NotAsked(Why::DeadCodesFillTheRequest);

    for _ in 0..3 {
        assert_eq!(look(&g, &stock, min, batch).await, not_asked);
        assert_eq!(payloads(pool, CANNOT_BE_FILLED).await, [row(5)]);
    }
    assert!(stock.sizes().is_empty());
    assert!(!is_stopped(pool, FN).await.unwrap());

    codes.extend(dead(&g, 1).await);
    for _ in 0..2 {
        assert_eq!(look(&g, &stock, min, batch).await, not_asked);
        assert_eq!(payloads(pool, CANNOT_BE_FILLED).await, [row(5), row(6)]);
    }
    let written: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, severity FROM audit_log WHERE event_type = ?",
    )
    .bind(CANNOT_BE_FILLED)
    .fetch_all(pool)
    .await
    .unwrap();
    let expected = (
        auto_replenish::AUDIT_ENTITY.to_string(),
        FN.to_string(),
        "WARNING".to_string(),
    );
    assert_eq!(written, [expected.clone(), expected]);

    // A lower minimum: the request is made, for the cap.
    let stock = Stock::new(Answers::Stock, codes);
    let granted = look(&g, &stock, min - 2, batch).await;
    assert_eq!(
        granted,
        Outcome::Granted {
            inserted: BATCH_CAP as u64 - 6
        }
    );
    assert_eq!(stock.sizes(), [BATCH_CAP as usize]);
}

/// A stopped automation stays stopped, and its stop stays the latest row: no warning is written
/// over it.
#[tokio::test]
async fn the_warning_is_never_written_over_a_stop() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    dead(&g, 5).await;
    sqlx::query(
        "INSERT INTO audit_log(entity_type, entity_id, event_type, severity, event_payload_json) \
         VALUES (?, ?, 'AUTO_REPLENISH_FORK_SUSPECTED', 'CRITICAL', '{\"accepted_lnd\":999}')",
    )
    .bind(auto_replenish::AUDIT_ENTITY)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    let stock = Stock::new(Answers::Stock, Vec::new());
    let looked = look(&g, &stock, BATCH_CAP - 5, BATCH_CAP).await;
    assert_eq!(looked, Outcome::NotAsked(Why::Stopped));
    assert!(payloads(pool, CANNOT_BE_FILLED).await.is_empty());
    assert!(is_stopped(pool, FN).await.unwrap());
}
