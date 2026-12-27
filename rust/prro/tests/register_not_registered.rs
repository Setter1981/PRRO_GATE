//! What the gateway does when the tax service says the register is not registered (`-13`,
//! `ERROR_NOT_REGISTERED_RRO`) or its signer is not (`-14`): first the refusal itself, then — a
//! cancelled registration never comes back — the end every one of these roads has, the verdict
//! ([`the_verdict_ends_it`]): the register `DEREGISTERED`, its documents left as they are.
//! WHEN the verdict is given is not this file's: the readings are handed to the mover.
//!
//! The states are written `node | sessions | shift row/projection | documents`, `RMR` for
//! `REQUIRES_MANUAL_RECONCILIATION`, `:out` for a document ruled out of the chain; the ledger oracle
//! is clean in every one of them ([`state`] asks it).

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::db::models::enums::DocState;
use prro::db::repositories::transport_trace;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::cashier_roles_refresh::refresh_all;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{
    auto_replenish_all, auto_z_tick_for_testing, convergence_tick_for_testing,
    drain_tick_for_testing, probe_tick_for_testing, HeldProbeLoopForTesting,
};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::write_path::error_routing::RetryClass;
use prro::services::write_path::stage_send;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    scripted_raw_observation, CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse,
    RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro::transports::dps::raw_reply::RawSendObservation;
use sqlx::SqlitePool;

const MINUTE: Duration = Duration::from_secs(60);

// ─── the tax service that does not know the register ──────────────────────────

/// The tax service in front of [`TaxService`]: once struck, it answers every call with one code.
struct Struck {
    tax: Arc<TaxService>,
    code: Mutex<Option<i32>>,
    /// Sends still taken after the strike (every other call is refused at once).
    sends_taken: Mutex<usize>,
    /// The strike comes with the send after this many more.
    at_send: Mutex<Option<(usize, i32)>>,
    refused: Mutex<Vec<&'static str>>,
}

impl Struck {
    fn strike(&self, code: i32) {
        *self.code.lock().unwrap() = Some(code);
    }
    /// It knows the register (its signer) again.
    fn forgive(&self) {
        *self.code.lock().unwrap() = None;
    }
    /// How many calls of any kind got the code.
    fn all(&self) -> usize {
        self.refused.lock().unwrap().len()
    }
    /// Everything is answered truly until the send after the next `n` ones; that send and every
    /// call after it get the code.
    fn strike_at_send(&self, code: i32, n: usize) {
        *self.at_send.lock().unwrap() = Some((n, code));
    }
    /// The next send is taken; every other call gets the code at once.
    fn strike_after_one_send(&self, code: i32) {
        *self.sends_taken.lock().unwrap() = 1;
        self.strike(code);
    }
    fn refuses_send(&self) -> Option<i32> {
        let mut taken = self.sends_taken.lock().unwrap();
        if *taken > 0 {
            *taken -= 1;
            None
        } else {
            self.refuses("send")
        }
    }
    fn refuses(&self, call: &'static str) -> Option<i32> {
        if call == "send" {
            let mut at_send = self.at_send.lock().unwrap();
            match *at_send {
                Some((0, code)) => {
                    *at_send = None;
                    self.strike(code);
                }
                Some((n, code)) => *at_send = Some((n - 1, code)),
                None => {}
            }
        }
        let code = *self.code.lock().unwrap();
        if code.is_some() {
            self.refused.lock().unwrap().push(call);
        }
        code
    }
    /// How many calls of this kind got the code.
    fn count(&self, call: &str) -> usize {
        let refused = self.refused.lock().unwrap();
        refused.iter().filter(|c| **c == call).count()
    }
}

/// A `CheckResponse` with this status, read by production's own decoder.
fn wire(code: i32) -> (Result<CheckAck, DpsError>, RawSendObservation) {
    scripted_raw_observation(prro::transports::dps::gen::CheckResponse {
        id: String::new(),
        status: code,
        id_sign: Vec::new(),
        data_sign: Vec::new(),
        error_message: "stub".into(),
    })
}

/// What `statusRro` / `infoRro` with this status decode to (`dps::dto`).
fn not_registered(code: i32) -> DpsError {
    DpsError::Authorization {
        code,
        kind: AuthorizationKind::FiscalNumberNotRegistered,
        message: "stub".into(),
    }
}

#[async_trait]
impl DpsChannel for Struck {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send_chk_observed(envelope).await.0
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        match self.refuses_send() {
            Some(code) => wire(code),
            None => self.tax.send_chk_observed(envelope).await,
        }
    }
    async fn last_chk(&self, sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        match self.refuses("lastChk") {
            Some(code) => wire(code).0,
            None => self.tax.last_chk(sign).await,
        }
    }
    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        match self.refuses("ping") {
            Some(code) => wire(code).0,
            None => self.tax.ping(envelope).await,
        }
    }
    async fn status_rro(&self, sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        match self.refuses("statusRro") {
            Some(code) => Err(not_registered(code)),
            None => self.tax.status_rro(sign).await,
        }
    }
    async fn info_rro(&self, sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        match self.refuses("infoRro") {
            Some(code) => Err(not_registered(code)),
            None => self.tax.info_rro(sign).await,
        }
    }
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        match self.refuses("codes") {
            Some(code) => Err(wire(code).0.expect_err("a refusal")),
            None => self.tax.ask_offline_codes(envelope).await,
        }
    }
}

struct Loader;
#[async_trait]
impl OperatorKeyLoader for Loader {
    async fn load(
        &self,
        operator_id: &str,
        _: &Path,
        _: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx_for(operator_id))
    }
}

// ─── the gateway over it ──────────────────────────────────────────────────────

/// Every door of the gateway talks to `struck`.
async fn behind(g: &mut Gateway, struck: &Arc<Struck>) {
    let dps: Arc<dyn DpsChannel> = struck.clone();
    let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
        .await
        .expect("build_from_db");
    g.registry = Arc::new(registry);
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
}

/// A register with its shift opened online; the tax service still knows it.
async fn register() -> (Gateway, Arc<Struck>) {
    let mut g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    let struck = Arc::new(Struck {
        tax: g.tax.clone(),
        code: Mutex::new(None),
        sends_taken: Mutex::new(0),
        at_send: Mutex::new(None),
        refused: Mutex::new(Vec::new()),
    });
    behind(&mut g, &struck).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    (g, struck)
}

/// The service starts again; the start's one possible question is refused `-13` too, and the start
/// sends nothing.
async fn start_again(g: Gateway, struck: &Arc<Struck>) -> Gateway {
    g.tax.answer_last_chk_in(0, LastChkReply::Coded(-13));
    let (asked, sent) = (g.tax.last_chks(), g.tax.sends());
    let mut g = g.restart().await;
    assert!(g.tax.last_chks() - asked <= 1, "one question at most");
    assert_eq!(g.tax.sends(), sent, "the start never sends");
    behind(&mut g, struck).await;
    g
}

/// `n` minutes of every supervisor loop, the drain's back-off passing with them.
async fn minutes(g: &Gateway, n: usize) {
    let fns = [FN.to_string()];
    let mut held = HeldProbeLoopForTesting::default();
    for _ in 0..n {
        g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
        held.advance(MINUTE);
        let_the_window_pass(g.app.db()).await;
        probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        drain_tick_for_testing(&g.app, &g.registry, &fns).await;
        held.tick(&g.app, &g.registry, &fns).await;
        convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    }
}

/// `node | sessions | shift row/projection | documents`, over a clean ledger.
async fn state(g: &Gateway) -> String {
    let pool = g.app.db();
    let dirty = prro::db::invariant_scan::scan(pool).await.unwrap();
    assert!(dirty.is_empty(), "the ledger oracle: {dirty:?}");
    let docs: Vec<(i64, String, String, bool)> = sqlx::query_as(
        "SELECT lnd, doc_type, state, chain_superseded_at IS NOT NULL FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    let docs: Vec<String> = docs
        .into_iter()
        .map(|(lnd, kind, state, out)| {
            let out = if out { ":out" } else { "" };
            format!("{lnd}:{kind}:{state}{out}")
        })
        .collect();
    let shifts: Vec<String> = shift_rows(pool)
        .await
        .into_iter()
        .map(|row| row.1)
        .collect();
    format!(
        "{} | {} | {}/{} | {}",
        node_mode(pool).await,
        session_states(pool).await.join(" "),
        shifts.join(" "),
        projection(pool).await.0,
        docs.join(" ")
    )
    .replace("REQUIRES_MANUAL_RECONCILIATION", "RMR")
}

/// The status's reasons for attention, without the three the fixture always has.
async fn attention(g: &Gateway) -> Vec<String> {
    let status = prro::runtime::ingress::server::build_status(g.app.db(), FN, None)
        .await
        .unwrap();
    let fixture = ["NO_SIGNING_KEY", "NO_OFFLINE_CODES", "HEADER_INCOMPLETE"];
    let reasons = status.attention.into_iter().map(|r| r.to_string());
    reasons.filter(|r| !fixture.contains(&r.as_str())).collect()
}

/// The kinds of audit row written after `mark`, each once, in the order they first appeared.
async fn rows_since(g: &Gateway, mark: i64) -> Vec<String> {
    let mut kinds: Vec<String> = Vec::new();
    for (event, severity) in audit_since(g.app.db(), mark).await {
        let kind = format!("{event}/{severity}");
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
}

async fn answer(g: &Gateway, command: &str, idem: &str) -> (u16, String) {
    let payload = if command == "SELL" {
        CASH_SALE
    } else {
        NO_GOODS
    };
    let answer = drive(g, CASHIER_A, command, idem, payload).await;
    (answer.status, answer.code)
}

fn told(status: u16, code: &str) -> (u16, String) {
    (status, code.to_string())
}

// ─── what a person can press ──────────────────────────────────────────────────

async fn press(g: &Gateway, action: ActionRequest) -> ActionReport {
    let command = action.command();
    let result = runner(g)
        .run_in_service(action.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!(
        "TRACE {command} EXIT {} {:?} {:?}",
        report.exit_code, report.stdout, report.stderr
    );
    report
}

fn ruling(reservation_id: String, resolution: &str, number: Option<&str>) -> ActionRequest {
    ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id,
        resolution: resolution.into(),
        accepted_fiscal_number: number.map(str::to_string),
        mac_seed: None,
    }
}

fn go_offline_action() -> ActionRequest {
    ActionRequest::GoOffline {
        fiscal_number: FN.into(),
        reason: "test".into(),
        for_s: 3600,
    }
}

fn go_online_action() -> ActionRequest {
    ActionRequest::GoOnline {
        fiscal_number: FN.into(),
        reason: "test".into(),
    }
}

fn reset_stop_mode() -> ActionRequest {
    ActionRequest::ResetStopMode {
        fiscal_number: FN.into(),
        reason: "test".into(),
    }
}

fn check_before_deregistration() -> ActionRequest {
    ActionRequest::CheckBeforeDeregistration {
        fiscal_number: FN.into(),
    }
}

/// The cashier of these tests is a senior one: their Z may release a stopped shift.
async fn a_senior(g: &Gateway) {
    use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
    replace_for_register(
        g.app.db(),
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: CASHIER_A.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-09T20:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
}

/// The reservations that wait for a person's ruling.
async fn rulings_awaited(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT lower(hex(reservation_id)) FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The documents in manual reconciliation nobody ruled on.
async fn undecided(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents WHERE fiscal_number = ? \
         AND state = 'REQUIRES_MANUAL_RECONCILIATION' AND chain_superseded_at IS NULL",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A person tries everything, round after round — the ruling "not accepted" on whatever waits for
/// one, `reset-stop-mode`, `resume-delivery`, `go-online`, `recheck-document`, the senior's Z, ten
/// minutes of waiting, a restart — until a whole round moves nothing.
async fn press_everything(mut g: Gateway, struck: &Arc<Struck>) -> Gateway {
    a_senior(&g).await;
    for round in 1..=6 {
        let before = ledger(g.app.db()).await;
        let_the_window_pass(g.app.db()).await;
        for reservation in rulings_awaited(g.app.db()).await {
            press(&g, ruling(reservation, "not-accepted-offline", None)).await;
        }
        for reservation in rulings_awaited(g.app.db()).await {
            press(&g, ruling(reservation, "not-accepted", None)).await;
        }
        press(&g, reset_stop_mode()).await;
        let fiscal_number = FN.to_string();
        press(&g, ActionRequest::ResumeDelivery { fiscal_number }).await;
        press(&g, go_online_action()).await;
        for document_id in undecided(g.app.db()).await {
            let fiscal_number = FN.to_string();
            let recheck = ActionRequest::RecheckDocument {
                fiscal_number,
                document_id,
            };
            press(&g, recheck).await;
        }
        answer(&g, "Z_REPORT", &format!("z-{round}")).await;
        minutes(&g, 10).await;
        g = start_again(g, struck).await;
        if ledger(g.app.db()).await == before {
            break;
        }
        assert!(round < 6, "still moving: {}", state(&g).await);
    }
    g
}

// ─── the end of every road ────────────────────────────────────────────────────

/// The verdict: `DEREGISTERED` from whatever mode the register rests in, its shift, session and
/// documents left as they are and the status naming the one reason. After it ten minutes of every
/// loop write no row, everything a person can press and the starts between move nothing, and the
/// tax service is neither asked nor sent anything.
async fn the_verdict_ends_it(g: Gateway, struck: &Arc<Struck>) -> Gateway {
    let before = state(&g).await;
    let (_, rest) = before.split_once(" | ").unwrap();
    let ended = format!("DEREGISTERED | {rest}");
    deregister(&g).await;
    let heard = (struck.all(), g.tax.sends(), g.tax.last_chks());

    assert_eq!(state(&g).await, ended);
    assert_eq!(attention(&g).await, ["REGISTER_DEREGISTERED"]);
    let mark = audit_mark(g.app.db()).await;
    minutes(&g, 10).await;
    assert_eq!(rows_since(&g, mark).await, Vec::<String>::new(), "no loop");
    let next = answer(&g, "SELL", "after-the-verdict").await;
    assert_eq!(next, told(422, "REGISTER_DEREGISTERED"));

    let g = press_everything(g, struck).await;
    assert_eq!(state(&g).await, ended, "everything pressed");
    assert_eq!(attention(&g).await, ["REGISTER_DEREGISTERED"]);
    assert_eq!(
        (struck.all(), g.tax.sends(), g.tax.last_chks()),
        heard,
        "the tax service hears nothing more"
    );
    g
}

// ─── 1, 2: an online sale ─────────────────────────────────────────────────────

/// The sale is refused like by any definite refusal: `422`, the document `REJECTED`, its number
/// spent, nothing stopped and nothing left to rule on. The same key is told so for ever, a new key
/// is a new document — refused too while the tax service says so, issued once it does not.
async fn online_sale_refused(code: i32) {
    let (g, struck) = register().await;
    let pool = g.app.db();
    struck.strike(code);

    let mark = audit_mark(pool).await;
    let sale = answer(&g, "SELL", "sale").await;
    assert_eq!(sale, told(422, "FISCAL_REJECTED"));
    let refused = "ONLINE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:REJECTED";
    assert_eq!(state(&g).await, refused);
    assert_eq!(
        rows_since(&g, mark).await,
        [
            "doc_prepared/INFO",
            "sign_inputs_pinned/INFO",
            "doc_signed/INFO",
            "STAGE_SEND_INTENT_MARKED/INFO",
            "STAGE_SEND_FN_NOT_REGISTERED/ERROR",
            "INLINE_SEND_REJECT/WARNING",
        ]
    );

    let mark = audit_mark(pool).await;
    let repeat = answer(&g, "SELL", "sale").await;
    assert_eq!(repeat, told(422, "INBOX_REJECTED"));
    assert!(rows_since(&g, mark).await.is_empty(), "nothing is sent");
    minutes(&g, 10).await;
    let g = start_again(g, &struck).await;
    assert_eq!(state(&g).await, refused, "ten minutes and a restart later");
    assert!(rulings_awaited(g.app.db()).await.is_empty());
    assert!(undecided(g.app.db()).await.is_empty());
    assert_eq!(struck.count("send"), 1, "never sent again");

    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(422, "FISCAL_REJECTED"));
    let z = answer(&g, "Z_REPORT", "z").await;
    assert_eq!(z, told(422, "FISCAL_REJECTED"));
    let refused = format!("{refused} 3:SELL:REJECTED 4:Z_REPORT:REJECTED");
    assert_eq!(state(&g).await, refused, "the shift is open");

    // The chain has not moved: the next document of a register it knows is taken.
    struck.forgive();
    issue_online(&g, CASHIER_A, "SELL", "known", CASH_SALE).await;
    struck.strike(code);
    if code == -13 {
        the_verdict_ends_it(g, &struck).await;
    }
}

#[tokio::test]
async fn an_online_sale_refused_13_stops_the_register_with_nothing_to_rule_on() {
    online_sale_refused(-13).await;
}

#[tokio::test]
async fn an_online_sale_refused_14_does_exactly_the_same() {
    online_sale_refused(-14).await;
}

/// A signed sale in a ledger of its own, chained on the seed `[7; 32]`, sent by `stage_send::run`
/// to a tax service that answers `-13`.
async fn sent_and_refused_13() -> (
    tempfile::TempDir,
    SqlitePool,
    prro::db::models::ids::DocumentId,
    stage_send::StageSendOutcome,
) {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("m.db")).await.unwrap();
    for sql in [
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES ('1234567890', '12345678', 'test')",
        "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd, \
             last_known_unsigned_xml_sha256) \
         VALUES ('1234567890', 'ONLINE', 'OPENED', 2, \
             X'0707070707070707070707070707070707070707070707070707070707070707')",
        "INSERT INTO shifts(shift_id, fiscal_number, serial, state, open_mode, \
             cash_balance_kop, opened_by_cashier_id) \
         VALUES (X'81818181818181818181818181818181', '1234567890', 1, 'OPENED', 'ONLINE', 0, \
             'test-cashier')",
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
             doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
             payload_json, payload_sha256_canonical, total_sum_kop, signed_by_cashier_id, \
             previous_hash) \
         VALUES (X'01010101010101010101010101010101', X'FEFEFEFEFEFEFEFEFEFEFEFEFEFEFEFE', \
             '1234567890', X'81818181818181818181818181818181', 1, 'SELL', 'SIGNED', 'b1', 't1', \
             'ONLINE', '2026-05-09T12:34:56Z', '{}', zeroblob(32), 1500, 'test-cashier', \
             X'0707070707070707070707070707070707070707070707070707070707070707')",
        "INSERT INTO document_files(document_id, kind, content) VALUES \
             (X'01010101010101010101010101010101', 'PAYLOAD_XML', X'41'), \
             (X'01010101010101010101010101010101', 'SIGNED_XML', X'42')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let doc = prro::db::models::ids::DocumentId::from_bytes([1; 16]);
    let tax = common::StubDpsChannel::new(Err(DpsError::Authorization {
        code: -13,
        kind: AuthorizationKind::FiscalNumberNotRegistered,
        message: "ERROR_NOT_REGISTERED_RRO".into(),
    }));
    let outcome = stage_send::run(&pool, &tax, doc, None).await.unwrap();
    (dir, pool, doc, outcome)
}

/// The document is `REJECTED` with no number of the tax service; its local number stays spent; the
/// chain's seed is where it was.
#[tokio::test]
async fn a_sale_refused_13_at_the_send_is_rejected_its_number_spent_the_seed_unmoved() {
    let (_dir, pool, _, _) = sent_and_refused_13().await;
    let doc: (String, i64, Option<String>) =
        sqlx::query_as("SELECT state, lnd, server_fiscal_no FROM fiscal_documents")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(doc, ("REJECTED".into(), 1, None));
    let node: (String, i64, Vec<u8>) =
        sqlx::query_as("SELECT mode, next_lnd, last_known_unsigned_xml_sha256 FROM node_state")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(node, ("ONLINE".into(), 2, vec![7; 32]));
    let told: Vec<(String, String)> = sqlx::query_as(
        "SELECT event_type, severity FROM audit_log WHERE entity_type = 'fiscal_document' \
         ORDER BY audit_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        told,
        [
            ("STAGE_SEND_INTENT_MARKED".to_string(), "INFO".to_string()),
            ("STAGE_SEND_FN_NOT_REGISTERED".into(), "ERROR".into()),
        ]
    );
}

/// The decision and the trace keep the class of their own, so the refusal is told apart from the
/// others; the target is every definite refusal's.
#[tokio::test]
async fn the_refusal_13_routes_to_rejected_with_the_fn_config_class() {
    let (_dir, pool, doc, outcome) = sent_and_refused_13().await;
    match outcome {
        stage_send::StageSendOutcome::Routed {
            decision,
            wire_status_code,
            wire_error_message,
            ..
        } => {
            assert_eq!(decision.retry_class, RetryClass::FnConfigError);
            assert_eq!(decision.target_state, DocState::Rejected);
            assert_eq!(wire_status_code, Some(-13));
            let message = wire_error_message.as_deref();
            assert_eq!(message, Some("ERROR_NOT_REGISTERED_RRO"));
        }
        other => panic!("expected Routed FnConfigError for -13, got {other:?}"),
    }
    let traces = transport_trace::list_for_document(&pool, doc)
        .await
        .unwrap();
    assert_eq!(traces.len(), 1);
    let trace = &traces[0];
    assert_eq!(trace.outcome_kind.as_deref(), Some("RETRYABLE_AUTH_FN"));
    let kind = trace.error_kind.as_deref();
    assert_eq!(kind, Some("AuthorizationFnNotRegistered"));
    assert_eq!(trace.server_status_code, Some(-13));
    assert_eq!(trace.retry_class.as_deref(), Some("FnConfigError"));
    let last = transport_trace::last_attempt_retry_class_for(&pool, doc)
        .await
        .unwrap();
    assert_eq!(last, Some(RetryClass::FnConfigError));
}

// ─── 3: the drain ─────────────────────────────────────────────────────────────

/// What of the tail the tax service still takes before the code.
#[derive(Clone, Copy, PartialEq)]
enum Taken {
    Nothing,
    /// The BEGIN, confirmed too: the first sale meets the code.
    TheBegin,
    /// The BEGIN, but the question that confirms it meets the code.
    TheBeginUnconfirmed,
}

/// A register with an offline tail of two sales, `GOING_ONLINE`; then its first drain tick.
async fn drained(code: i32, taken: Taken) -> (Gateway, Arc<Struck>) {
    let (g, struck) = register().await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "off-2", CASH_SALE).await;
    link_back(&g).await;
    match taken {
        Taken::Nothing => struck.strike_at_send(code, 0),
        Taken::TheBegin => struck.strike_at_send(code, 1),
        Taken::TheBeginUnconfirmed => struck.strike_after_one_send(code),
    }
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    (g, struck)
}

const STOPPED_AT_BEGIN: &str = "STOP_MODE | DRAINING | RMR/RMR | 1:SHIFT_OPEN:ACK \
     2:OFFLINE_SESSION_BEGIN:SENDING 3:SELL:OFFLINE_LOCAL_ACK 4:SELL:OFFLINE_LOCAL_ACK";
const STOPPED_AT_SALE: &str = "STOP_MODE | DRAINING | RMR/RMR | 1:SHIFT_OPEN:ACK \
     2:OFFLINE_SESSION_BEGIN:ACK 3:SELL:SENDING 4:SELL:OFFLINE_LOCAL_ACK";

/// The first refused document stops the register and the shift at once; nothing is sent again.
#[tokio::test]
async fn the_drain_stops_at_the_first_refused_document_and_never_sends_again() {
    for code in [-13, -14] {
        for (taken, stopped) in [
            (Taken::Nothing, STOPPED_AT_BEGIN),
            (Taken::TheBegin, STOPPED_AT_SALE),
        ] {
            let (g, struck) = drained(code, taken).await;
            assert_eq!(state(&g).await, stopped);
            assert!(rows_since(&g, 0).await.ends_with(&[
                "STAGE_SEND_FN_NOT_REGISTERED/ERROR".into(),
                "OFFLINE_DRAIN_DOC_FAILED/WARNING".into(),
                "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL/CRITICAL".into(),
            ]));
            let shown = ["NODE_STOP_MODE", "SHIFT_REQUIRES_MANUAL_RECONCILIATION"];
            assert_eq!(attention(&g).await, shown);
            let repeat = answer(&g, "SELL", "off-1").await;
            assert_eq!(repeat, told(200, "OFFLINE_LOCAL_ACK"), "as it was issued");
            let next = answer(&g, "SELL", "next").await;
            assert_eq!(next, told(503, "NODE_STOP_MODE"));

            minutes(&g, 10).await;
            assert_eq!(state(&g).await, stopped, "ten minutes later");
            assert_eq!((struck.count("send"), struck.count("lastChk")), (1, 0));
            if code == -13 {
                let g = the_verdict_ends_it(g, &struck).await;
                let repeat = answer(&g, "SELL", "off-1").await;
                assert_eq!(repeat, told(200, "OFFLINE_LOCAL_ACK"), "still as issued");
            }
        }
    }
}

/// The register's first BEGIN is taken and the question that confirms it is refused: the register
/// rests `GOING_ONLINE` for hours, every sale refused, and the status says NOTHING about it.
#[tokio::test]
async fn a_begin_that_cannot_be_confirmed_rests_going_online_and_the_status_is_silent() {
    let (g, struck) = drained(-13, Taken::TheBeginUnconfirmed).await;
    let rests = "GOING_ONLINE | DRAINING | OPENED/OPENED | 1:SHIFT_OPEN:ACK \
                 2:OFFLINE_SESSION_BEGIN:SENT 3:SELL:OFFLINE_LOCAL_ACK 4:SELL:OFFLINE_LOCAL_ACK";
    assert_eq!(state(&g).await, rests);
    assert!(rows_since(&g, 0).await.ends_with(&[
        "TAX_SERVICE_REFUSED_QUESTION/ERROR".into(),
        "KVT2_CONFIRM_HOLD/WARNING".into(),
        "OFFLINE_DRAIN_PARTIAL/WARNING".into(),
    ]));
    for asked in [6, 8, 10] {
        minutes(&g, 60).await;
        assert_eq!(state(&g).await, rests);
        assert!(attention(&g).await.is_empty(), "the status says nothing");
        assert_eq!(struck.count("lastChk"), asked, "the back-off's pace");
    }
    assert_eq!(struck.count("send"), 0, "nothing more is sent");
    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(503, "NODE_GOING_ONLINE"));
    let rows = rows_since(&g, 0).await;
    assert!(rows.contains(&"KVT2_CONFIRM_PROLONGED_HOLD/WARNING".to_string()));

    // And nothing a person presses moves it: only the verdict ends it.
    let g = press_everything(g, &struck).await;
    assert_eq!(state(&g).await, rests);
    assert!(attention(&g).await.is_empty());
    the_verdict_ends_it(g, &struck).await;
}

// ─── 4: what a person can do about it ─────────────────────────────────────────

/// Every action but the two rulings "not accepted" is refused and changes nothing.
#[tokio::test]
async fn after_the_drains_stop_only_the_not_accepted_rulings_are_taken() {
    for (taken, stopped) in [
        (Taken::Nothing, STOPPED_AT_BEGIN),
        (Taken::TheBegin, STOPPED_AT_SALE),
    ] {
        let (g, struck) = drained(-13, taken).await;
        let pool = g.app.db();
        let_the_window_pass(pool).await;
        a_senior(&g).await;
        let held: String = sqlx::query_scalar(
            "SELECT lower(hex(document_id)) FROM fiscal_documents WHERE state = 'SENDING'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let rid = pending_reservation_hex(pool).await;
        let before = ledger(pool).await;
        let fiscal_number = FN.to_string();
        let mut refusals = vec![
            (
                ruling(rid.clone(), "accepted", Some("12345")),
                65,
                "ACCEPTED_NOT_CONFIRMED",
            ),
            (
                ActionRequest::RetryDelivery {
                    fiscal_number: fiscal_number.clone(),
                },
                75,
                "DELIVERY_RETRY_TAX_SERVICE_UNAVAILABLE",
            ),
            (
                ActionRequest::RecheckTip {
                    fiscal_number: fiscal_number.clone(),
                },
                64,
                "expected BLOCKED",
            ),
            (
                ActionRequest::RecheckDocument {
                    fiscal_number: fiscal_number.clone(),
                    document_id: held,
                },
                64,
                "RECHECK_NOT_A_PROBE_ESCALATION",
            ),
            (go_offline_action(), 64, "expected ONLINE"),
            (go_online_action(), 64, "expected OFFLINE or GOING_OFFLINE"),
            (reset_stop_mode(), 64, "PENDING_APPLY"),
            (
                ActionRequest::ResumeDelivery {
                    fiscal_number: fiscal_number.clone(),
                },
                64,
                "DELIVERY_RESUME_NODE_MODE",
            ),
            (
                ActionRequest::CheckHeld {
                    fiscal_number: fiscal_number.clone(),
                },
                0,
                "NOTHING_HELD",
            ),
            (check_before_deregistration(), 65, "DEREG_NODE_MODE"),
            (
                ActionRequest::AdoptRegister {
                    fiscal_number,
                    next_z_number: None,
                    dry_run: true,
                    resume_after_other_program: true,
                },
                64,
                "ADOPT_NODE_MODE",
            ),
        ];
        if taken == Taken::Nothing {
            let deliver_rest = ruling(rid, "not-accepted-offline-deliver-rest", None);
            refusals.push((deliver_rest, 65, "DELIVER_REST_OVER_SESSION_BEGIN"));
        }
        for (action, exit, said) in refusals {
            let command = action.command();
            let report = press(&g, action).await;
            assert_eq!(report.exit_code, exit, "{command}");
            let words = format!("{:?}{:?}", report.stdout, report.stderr);
            assert!(words.contains(said), "{command}: {words}");
            assert_eq!(ledger(pool).await, before, "{command} changes nothing");
        }
        let z = answer(&g, "Z_REPORT", "z").await;
        assert_eq!(z, told(422, "SHIFT_RELEASE_NODE_MODE"));
        assert_eq!(state(&g).await, stopped);
        assert_eq!(struck.count("send"), 1);

        // After the verdict not even the rulings are.
        let rid = pending_reservation_hex(pool).await;
        deregister(&g).await;
        let before = ledger(pool).await;
        for resolution in ["not-accepted-offline", "not-accepted-offline-deliver-rest"] {
            let report = press(&g, ruling(rid.clone(), resolution, None)).await;
            assert_eq!(report.exit_code, 65, "{resolution}");
            let words = format!("{:?}", report.stderr);
            assert!(words.contains("REGISTER_DEREGISTERED"), "{words}");
            assert_eq!(ledger(pool).await, before);
        }
    }
}

/// "Not accepted" is taken over a refused question, unproven, and puts the shift back to work.
async fn rule(g: &Gateway, resolution: &str) {
    let pool = g.app.db();
    let_the_window_pass(pool).await;
    let mark = audit_mark(pool).await;
    let rid = pending_reservation_hex(pool).await;
    let report = press(g, ruling(rid, resolution, None)).await;
    assert_eq!(report.exit_code, 0);
    assert_eq!(
        rows_since(g, mark).await,
        [
            "TAX_SERVICE_REFUSED_QUESTION/ERROR",
            "NOT_ACCEPTED_RULING_UNPROVEN/WARNING",
            "OPERATOR_COMPLETION/CRITICAL",
            "DELIVERY_RESUMED_AFTER_STOP/CRITICAL",
            "OPERATOR_ACTION/INFO",
        ]
    );
    assert!(attention(g).await.is_empty());
}

/// The BEGIN ruled out: the register comes to `ONLINE`, the session closed, nothing waiting — with
/// the shift OPEN. Its close is the next document the tax service refuses: the Z `REJECTED`, the
/// shift open as it was, the next Z refused the same. Only the verdict ends it.
#[tokio::test]
async fn a_begin_ruled_out_ends_with_a_z_nobody_can_rule_on() {
    let (g, struck) = drained(-13, Taken::Nothing).await;
    rule(&g, "not-accepted-offline").await;
    minutes(&g, 1).await;
    let closest = "ONLINE | CLOSED | OPENED/OPENED | 1:SHIFT_OPEN:ACK \
                   2:OFFLINE_SESSION_BEGIN:RMR:out 3:SELL:CANCELLED 4:SELL:CANCELLED";
    assert_eq!(state(&g).await, closest);
    assert!(attention(&g).await.is_empty());

    for z in ["z-1", "z-2"] {
        let z = answer(&g, "Z_REPORT", z).await;
        assert_eq!(z, told(422, "FISCAL_REJECTED"));
    }
    minutes(&g, 10).await;
    let refused = format!("{closest} 5:Z_REPORT:REJECTED 6:Z_REPORT:REJECTED");
    assert_eq!(state(&g).await, refused);
    assert!(attention(&g).await.is_empty());
    assert!(undecided(g.app.db()).await.is_empty());
    let numbers: Vec<Option<i64>> = sqlx::query_scalar(
        "SELECT z_report_number FROM fiscal_documents WHERE doc_type = 'Z_REPORT' ORDER BY lnd",
    )
    .fetch_all(g.app.db())
    .await
    .unwrap();
    assert_eq!(
        numbers[0], numbers[1],
        "the refused Z's number is given again"
    );

    the_verdict_ends_it(g, &struck).await;
}

/// The same, but the shift is closed OFFLINE after the ruling (the register ordered offline): the
/// second session is refused like the first, and after its ruling only the shift waits — the
/// senior's release needs an answer the tax service never gives.
#[tokio::test]
async fn a_shift_closed_offline_after_the_ruling_waits_for_the_senior_s_release_for_ever() {
    let (g, struck) = drained(-13, Taken::Nothing).await;
    rule(&g, "not-accepted-offline").await;
    minutes(&g, 1).await;
    assert_eq!(press(&g, go_offline_action()).await.exit_code, 0);
    let z = answer(&g, "Z_REPORT", "offline-z").await;
    assert_eq!(z, told(200, "OFFLINE_LOCAL_ACK"));

    let g = press_everything(g, &struck).await;
    assert_eq!(
        state(&g).await,
        "ONLINE | CLOSED CLOSED | RMR/RMR | 1:SHIFT_OPEN:ACK 2:OFFLINE_SESSION_BEGIN:RMR:out \
         3:SELL:CANCELLED 4:SELL:CANCELLED 5:OFFLINE_SESSION_BEGIN:RMR:out 6:Z_REPORT:CANCELLED"
    );
    let shown = ["SHIFT_REQUIRES_MANUAL_RECONCILIATION"];
    assert_eq!(attention(&g).await, shown);
    let z = answer(&g, "Z_REPORT", "z-last").await;
    assert_eq!(z, told(503, "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE"));
    let check = press(&g, check_before_deregistration()).await;
    assert_eq!(check.exit_code, 65);
    the_verdict_ends_it(g, &struck).await;
}

/// An online sale refused before this version rests `ERROR_RETRYABLE` in the ledger: the next
/// minute still sends it to manual reconciliation and stops the register, `reset-stop-mode` lets it
/// work again, and nothing can rule on the document. The next sale is refused the new way, and only
/// the verdict ends it — over the document nobody ruled on too.
#[tokio::test]
async fn an_online_refusal_ends_with_documents_nobody_can_rule_on() {
    let (g, struck) = register().await;
    struck.strike(-13);
    let sale = answer(&g, "SELL", "sale").await;
    assert_eq!(sale, told(422, "FISCAL_REJECTED"));
    let pool = g.app.db();
    for sql in [
        "UPDATE fiscal_documents SET state = 'ERROR_RETRYABLE' WHERE doc_type = 'SELL'",
        "UPDATE ingress_inbox SET status = 'PROCESSING' WHERE status = 'REJECTED'",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    minutes(&g, 1).await;
    let stopped = "STOP_MODE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:RMR";
    assert_eq!(state(&g).await, stopped, "as an old ledger's document");
    assert!(rulings_awaited(pool).await.is_empty());

    assert_eq!(press(&g, reset_stop_mode()).await.exit_code, 0);
    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(422, "FISCAL_REJECTED"));
    assert_eq!(
        state(&g).await,
        "ONLINE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:RMR 3:SELL:REJECTED"
    );
    the_verdict_ends_it(g, &struck).await;
}

// ─── 5: the session's END, a code request ─────────────────────────────────────

/// The BEGIN was taken, the tail ruled out: the drain sends the END, which is refused too. It is
/// `REJECTED` like an END refused with any other code (it is an online document), never sent again,
/// the register `GOING_ONLINE`, and no action moves it.
#[tokio::test]
async fn a_refused_end_leaves_the_register_going_online_for_ever() {
    let (g, struck) = drained(-13, Taken::TheBegin).await;
    rule(&g, "not-accepted-offline").await;
    let mark = audit_mark(g.app.db()).await;
    minutes(&g, 10).await;
    let rests = "GOING_ONLINE | DRAINING | RMR/RMR | 1:SHIFT_OPEN:ACK \
                 2:OFFLINE_SESSION_BEGIN:ACK 3:SELL:RMR:out 4:SELL:CANCELLED \
                 5:OFFLINE_SESSION_END:REJECTED";
    assert_eq!(state(&g).await, rests);
    let rows = rows_since(&g, mark).await;
    assert!(rows.contains(&"OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL/CRITICAL".to_string()));
    let shown = ["SHIFT_REQUIRES_MANUAL_RECONCILIATION"];
    assert_eq!(attention(&g).await, shown);
    assert!(rulings_awaited(g.app.db()).await.is_empty());

    let g = press_everything(g, &struck).await;
    assert_eq!(state(&g).await, rests);
    assert_eq!(struck.count("send"), 2, "the sale and the END, once each");
    let z = answer(&g, "Z_REPORT", "z-last").await;
    assert_eq!(z, told(422, "SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE"));
    the_verdict_ends_it(g, &struck).await;
}

async fn next_lnd(g: &Gateway) -> i64 {
    sqlx::query_scalar("SELECT next_lnd FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(g.app.db())
        .await
        .unwrap()
}

/// The whole tail taken, the session's END alone refused `-14` — its signer is not registered, a
/// matter of the key, with no verdict to follow. TODAY'S BEHAVIOUR, a dead end: the register rests
/// in `rests` for ever — half an hour of every loop under the code, the key put in order and half
/// an hour more, everything a person can press (the senior's Z told `z`), a restart. The END is
/// minted once per session and sent once: no number is spent and nothing is sent in a loop. The
/// status shows `shown`; the loops write only the rows of the `kinds`.
async fn an_end_refused_14_strands_it(
    g: Gateway,
    struck: &Arc<Struck>,
    rests: &str,
    z: (u16, &str),
    shown: &[&str],
    kinds: &[&str],
) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    let mark = audit_mark(g.app.db()).await;
    let (lnd, sent) = (next_lnd(&g).await, g.tax.sends());
    assert_eq!(state(&g).await, rests, "refused");
    minutes(&g, 30).await;
    struck.forgive();
    minutes(&g, 30).await;
    assert_eq!(state(&g).await, rests, "the key put in order");
    assert_eq!(rows_since(&g, mark).await, kinds);
    assert_eq!(attention(&g).await, shown);

    a_senior(&g).await;
    let fiscal_number = FN.to_string();
    for action in [
        reset_stop_mode(),
        ActionRequest::ResumeDelivery { fiscal_number },
        go_online_action(),
    ] {
        assert_eq!(press(&g, action).await.exit_code, 64);
    }
    assert_eq!(answer(&g, "Z_REPORT", "z-after").await, told(z.0, z.1));
    minutes(&g, 30).await;
    let mut g = g.restart().await;
    behind(&mut g, struck).await;
    minutes(&g, 30).await;
    assert_eq!(state(&g).await, rests, "everything pressed, started again");
    assert_eq!(attention(&g).await, shown);
    assert_eq!((next_lnd(&g).await, g.tax.sends()), (lnd, sent));
    assert_eq!(struck.count("send"), 1, "the END, once");
}

#[tokio::test]
async fn an_end_refused_14_strands_the_register_with_the_key_in_order() {
    let (g, struck) = register().await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    link_back(&g).await;
    struck.strike_at_send(-14, 2);
    let rests = "GOING_ONLINE | DRAINING | RMR/RMR | 1:SHIFT_OPEN:ACK \
                 2:OFFLINE_SESSION_BEGIN:ACK 3:SELL:ACK 4:OFFLINE_SESSION_END:REJECTED";
    let z = (422, "SHIFT_RELEASE_NO_RULING");
    let shown = ["SHIFT_REQUIRES_MANUAL_RECONCILIATION"];
    an_end_refused_14_strands_it(g, &struck, rests, z, &shown, &[]).await;
}

/// The same between two shifts: the session is a BEGIN alone, there is no shift to stop — and the
/// status shows nothing at all.
#[tokio::test]
async fn an_end_refused_14_with_no_shift_strands_the_register_in_silence() {
    use prro::db::models::enums::Protocol;
    use prro::db::models::ids::DriverId;
    use prro::runtime::ingress::handler::handle_command;
    let (g, struck) = register().await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "z-first", NO_GOODS).await;
    go_offline(&g, 10).await;
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SHIFT_OPEN","idempotency_key":"open-no-cashier","cashier_id":null,"department":null,"return_check_number":null,"payload":{NO_GOODS}}}"#
    );
    let refused = handle_command(
        &serde_json::from_str(&body).unwrap(),
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    assert_ne!(refused.http_status, 200, "fixture: the BEGIN alone");
    link_back(&g).await;
    struck.strike_at_send(-14, 1);
    let rests = "GOING_ONLINE | DRAINING | CLOSED/CLOSED | 1:SHIFT_OPEN:ACK 2:Z_REPORT:ACK \
                 3:OFFLINE_SESSION_BEGIN:ACK 4:OFFLINE_SESSION_END:REJECTED";
    let z = (503, "NODE_GOING_ONLINE");
    an_end_refused_14_strands_it(g, &struck, rests, z, &[], &[]).await;
}

/// The other ruling keeps the second sale. Before sending it the drain looks at `lastChk`, reads the
/// refusal as "the tax service cannot be asked" and is interrupted: the register goes back `OFFLINE`
/// and SELLS, the status silent, the probe failing every tick.
#[tokio::test]
async fn deliver_the_rest_puts_the_register_back_to_selling_offline() {
    let (g, struck) = drained(-13, Taken::TheBegin).await;
    rule(&g, "not-accepted-offline-deliver-rest").await;
    assert_eq!(
        state(&g).await,
        "GOING_ONLINE | DRAINING | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:OFFLINE_SESSION_BEGIN:ACK \
         3:SELL:RMR:out 4:SELL:OFFLINE_LOCAL_ACK"
    );
    let mark = audit_mark(g.app.db()).await;
    minutes(&g, 10).await;
    assert_eq!(
        state(&g).await,
        "OFFLINE | OPEN | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:OFFLINE_SESSION_BEGIN:ACK \
         3:SELL:RMR:out 4:SELL:OFFLINE_LOCAL_ACK"
    );
    let rows = rows_since(&g, mark).await;
    assert!(rows.contains(&"OFFLINE_DRAIN_INTERRUPTED/WARNING".to_string()));
    assert!(rows.contains(&"RETURN_ONLINE_PROBE_FAILED/WARNING".to_string()));
    assert!(attention(&g).await.is_empty(), "the status says nothing");
    issue(&g, CASHIER_A, "SELL", "off-3", CASH_SALE).await;
    assert_eq!((struck.count("send"), struck.count("lastChk")), (1, 2));
    the_verdict_ends_it(g, &struck).await;
}

/// A refused request for codes is a refusal, not a lost answer: nothing is outstanding.
#[tokio::test]
async fn a_code_request_refused_13_changes_nothing_and_is_not_ambiguous() {
    let (g, struck) = register().await;
    let mark = audit_mark(g.app.db()).await;
    let before = ledger(g.app.db()).await;
    struck.strike(-13);
    let request = || ActionRequest::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: Some(10),
        di: 1,
    };
    let report = press(&g, request()).await;
    assert_eq!(report.exit_code, 75);
    assert!(format!("{:?}", report.stderr).contains("ERROR_NOT_REGISTERED_RRO"));
    assert_eq!(
        rows_since(&g, mark).await,
        [
            "OFFLINE_CODES_REQUEST_INTENT/INFO",
            "OFFLINE_CODES_REQUEST_REFUSED/WARNING",
            "OPERATOR_ACTION/INFO",
        ]
    );
    assert_eq!(ledger(g.app.db()).await, before);
    assert!(attention(&g).await.is_empty(), "the status says nothing");

    let g = the_verdict_ends_it(g, &struck).await;
    let report = press(&g, request()).await;
    assert_eq!(report.exit_code, 65);
    assert!(format!("{:?}", report.stderr).contains("REGISTER_DEREGISTERED"));
    assert_eq!(struck.count("codes"), 1, "not asked again");
}

// ─── 6: the probe of an OFFLINE register ──────────────────────────────────────

/// The link is back and `statusRro` is refused: the probe reads it as a FAILED probe, so the
/// register stays `OFFLINE` and goes on selling, one question a tick, and the status says nothing.
#[tokio::test]
async fn the_probe_reads_not_registered_as_a_failure_and_the_register_sells_on_offline() {
    for code in [-13, -14] {
        let (g, struck) = register().await;
        let pool = g.app.db();
        go_offline(&g, 20).await;
        issue(&g, CASHIER_A, "SELL", "off-0", CASH_SALE).await;
        struck.strike(code);
        for tick in 1..=5 {
            let mark = audit_mark(pool).await;
            probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
            assert_eq!(node_mode(pool).await, "OFFLINE", "tick {tick}");
            assert_eq!(session_states(pool).await, ["OPEN"]);
            assert_eq!(
                rows_since(&g, mark).await,
                [
                    "RETURN_ONLINE_PROBE_ATTEMPT/INFO",
                    "RETURN_ONLINE_PROBE_FAILED/WARNING",
                ]
            );
            assert!(attention(&g).await.is_empty(), "the status says nothing");
            let sale = format!("off-{tick}");
            issue(&g, CASHIER_A, "SELL", &sale, CASH_SALE).await;
            assert_eq!(struck.count("statusRro"), tick, "one question a tick");
        }
        let (_, failed) = audit_rows(pool, "RETURN_ONLINE_PROBE_FAILED")
            .await
            .pop()
            .unwrap();
        assert_eq!(failed["dps_error_class"], "Authorization");
        assert_eq!(failed["authorization_kind"], "FiscalNumberNotRegistered");

        // Every other loop beside it: the same for ten minutes.
        minutes(&g, 10).await;
        assert_eq!(node_mode(pool).await, "OFFLINE");
        issue(&g, CASHIER_A, "SELL", "off-late", CASH_SALE).await;
        assert_eq!((struck.count("send"), struck.count("lastChk")), (0, 0));
        assert!(!state(&g).await.is_empty(), "the oracle is clean");
        if code == -13 {
            the_verdict_ends_it(g, &struck).await;
        }
    }
}

/// The loops [`minutes`] does not run — the automatic Z of a shift over 24 h, the automatic request
/// for codes, the refresh of the cashiers' roles — ask or send on a register the tax service refuses,
/// and pass a deregistered one by: no call, no row, no document.
#[tokio::test]
async fn the_slower_loops_leave_a_deregistered_register_alone_too() {
    use prro::services::offline_sync::auto_replenish;
    let (g, struck) = register().await;
    let pool = g.app.db();
    let opened_at = (chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
    sqlx::query("UPDATE fiscal_documents SET business_ts = ? WHERE doc_type = 'SHIFT_OPEN'")
        .bind(opened_at)
        .execute(pool)
        .await
        .unwrap();
    struck.strike(-13);
    let fns = [FN.to_string()];
    let (_keep, shutdown) = tokio::sync::watch::channel(false);
    let settings = auto_replenish::Settings {
        enabled: true,
        min_free: 5,
        batch: 10,
        ..g.cfg.offline.auto_replenish()
    };
    let asked = |kind: &str| struck.count(kind);
    let run_them = || async {
        auto_z_tick_for_testing(&g.app, &g.registry, &fns).await;
        auto_replenish_all(
            &g.app,
            &g.registry,
            &fns,
            &shutdown,
            Some(&Reachable(AtomicUsize::new(0))),
            &settings,
            &mut auto_replenish::Memory::default(),
        )
        .await;
        refresh_all(&g.app, &g.registry, &fns, &shutdown).await
    };

    assert!(!run_them().await, "the roles were not answered");
    assert_eq!((asked("send"), asked("codes"), asked("infoRro")), (1, 1, 1));

    deregister(&g).await;
    let (before, mark, calls) = (ledger(pool).await, audit_mark(pool).await, struck.all());
    assert!(
        run_them().await,
        "it does not keep the pass from being whole"
    );
    assert_eq!(struck.all(), calls, "nobody asks and nobody sends");
    assert_eq!(rows_since(&g, mark).await, Vec::<String>::new());
    assert_eq!(ledger(pool).await, before);
}

/// The probe itself passes a deregistered register by, whoever runs it: the loop looks at the mode
/// first, but a register may be deregistered between that look and the probe's own reading.
#[tokio::test]
async fn the_probe_itself_asks_nothing_about_a_deregistered_register() {
    use prro::services::offline_sync::return_online_probe::{
        run_tick_for_fn, SkipReason, TickOutcome,
    };
    let (g, struck) = register().await;
    struck.strike(-13);
    deregister(&g).await;
    let pool = g.app.db();
    let (before, mark, calls) = (ledger(pool).await, audit_mark(pool).await, struck.all());
    let sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let outcome = run_tick_for_fn(pool, struck.as_ref(), FN, &sign)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        TickOutcome::Skipped {
            fiscal_number: FN.to_string(),
            reason: SkipReason::RegisterDeregistered,
        }
    );
    assert_eq!(struck.all(), calls);
    assert_eq!(rows_since(&g, mark).await, Vec::<String>::new());
    assert_eq!(ledger(pool).await, before);
}

// ─── 7: the automatic offline entry ───────────────────────────────────────────

/// The connection opens: the tax service is there, and it answers.
struct Reachable(AtomicUsize);
#[async_trait]
impl DpsReachability for Reachable {
    async fn reachable(&self, _: Duration) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }
}

/// The entry asks only whether a connection opens: "reachable", so the sale goes online and is
/// refused; the refusal is an answer, so nothing moves the register offline afterwards either.
#[tokio::test]
async fn the_automatic_offline_entry_is_not_taken_on_a_refused_registration() {
    let (mut g, struck) = register().await;
    assert!(g.cfg.offline.auto_enter_on_unreachable, "on by default");
    let probe = Arc::new(Reachable(AtomicUsize::new(0)));
    let binding = InlineWritePath::new(g.app.clone(), g.registry.clone());
    g.wp = Arc::new(binding.with_reachability(probe.clone()));
    // Codes in the pool: the register could work offline.
    let codes: Vec<String> = (0..10).map(|i| format!("AUTO-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .unwrap();
    let mark = audit_mark(g.app.db()).await;
    struck.strike(-13);

    let sale = answer(&g, "SELL", "sale").await;
    assert_eq!(sale, told(422, "FISCAL_REJECTED"));
    assert_eq!(probe.0.load(Ordering::SeqCst), 1, "one probe: reachable");
    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(422, "FISCAL_REJECTED"));
    assert_eq!(probe.0.load(Ordering::SeqCst), 2);
    assert_eq!(
        state(&g).await,
        "ONLINE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:REJECTED 3:SELL:REJECTED"
    );
    assert_eq!(
        rows_since(&g, mark).await,
        [
            "doc_prepared/INFO",
            "sign_inputs_pinned/INFO",
            "doc_signed/INFO",
            "STAGE_SEND_INTENT_MARKED/INFO",
            "STAGE_SEND_FN_NOT_REGISTERED/ERROR",
            "INLINE_SEND_REJECT/WARNING",
        ],
        "no row of an entry"
    );

    // After the verdict the request is refused before anybody is asked, codes or no codes.
    deregister(&g).await;
    let dead = answer(&g, "SELL", "dead").await;
    assert_eq!(dead, told(422, "REGISTER_DEREGISTERED"));
    assert_eq!(probe.0.load(Ordering::SeqCst), 2, "no probe");
    assert_eq!(session_states(g.app.db()).await, Vec::<String>::new());
}
