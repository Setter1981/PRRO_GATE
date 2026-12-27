//! What the gateway does TODAY when the tax service says the register is not registered (`-13`,
//! `ERROR_NOT_REGISTERED_RRO`) or its signer is not (`-14`). Pins of the behaviour as it is, not of
//! the behaviour wanted: a cancelled registration never comes back, so every "waits" below waits for
//! ever.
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
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::offline_sync::auto_entry::DpsReachability;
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

// ─── 1, 2: an online sale ─────────────────────────────────────────────────────

/// The sale is refused, and the cash program is told "in progress". The register is stopped by the
/// next minute's convergence tick, the sale in manual reconciliation with NOTHING that can rule on
/// it (no reservation waits for a ruling), and stays so over a restart.
async fn online_sale_refused(code: i32) {
    let (g, struck) = register().await;
    let pool = g.app.db();
    struck.strike(code);

    let mark = audit_mark(pool).await;
    assert_eq!(answer(&g, "SELL", "sale").await, told(202, "IN_PROGRESS"));
    let refused = "ONLINE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:ERROR_RETRYABLE";
    assert_eq!(state(&g).await, refused);
    assert_eq!(
        rows_since(&g, mark).await,
        [
            "doc_prepared/INFO",
            "sign_inputs_pinned/INFO",
            "doc_signed/INFO",
            "STAGE_SEND_INTENT_MARKED/INFO",
            "STAGE_SEND_FN_NOT_REGISTERED/ERROR",
        ]
    );
    assert!(attention(&g).await.is_empty(), "the status says nothing");

    let mark = audit_mark(pool).await;
    assert_eq!(answer(&g, "SELL", "sale").await, told(202, "IN_PROGRESS"));
    assert!(rows_since(&g, mark).await.is_empty());
    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(503, "WRITE_GATE_SIBLING_PENDING"));
    assert_eq!(state(&g).await, refused);

    let mark = audit_mark(pool).await;
    minutes(&g, 1).await;
    let stopped = "STOP_MODE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:RMR";
    assert_eq!(state(&g).await, stopped, "one minute later");
    let rows = rows_since(&g, mark).await;
    assert!(rows.contains(&"BOOT_ER_ESCALATED_TO_MANUAL/ERROR".to_string()));
    let shown = ["NODE_STOP_MODE", "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION"];
    assert_eq!(attention(&g).await, shown);
    assert!(rulings_awaited(pool).await.is_empty(), "nothing to rule on");

    minutes(&g, 10).await;
    let g = start_again(g, &struck).await;
    assert_eq!(state(&g).await, stopped, "ten minutes and a restart later");
    let repeat = answer(&g, "SELL", "sale").await;
    assert_eq!(repeat, told(202, "AWAITS_OPERATOR_RULING"));
    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(503, "NODE_STOP_MODE"));
    let z = answer(&g, "Z_REPORT", "z").await;
    assert_eq!(z, told(503, "NODE_STOP_MODE"));
    assert_eq!(struck.count("send"), 1, "sent once, never again");
    assert_eq!(struck.count("lastChk"), 0, "nobody asks");
}

#[tokio::test]
async fn an_online_sale_refused_13_stops_the_register_with_nothing_to_rule_on() {
    online_sale_refused(-13).await;
}

#[tokio::test]
async fn an_online_sale_refused_14_does_exactly_the_same() {
    online_sale_refused(-14).await;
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

    // And nothing a person presses moves it.
    let g = press_everything(g, &struck).await;
    assert_eq!(state(&g).await, rests);
    assert!(attention(&g).await.is_empty());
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
/// the shift OPEN. Its close is the next document the tax service refuses, and there it ends: the Z
/// in manual reconciliation with nothing to rule on it, the shift `ERROR`, the node `ONLINE`.
#[tokio::test]
async fn a_begin_ruled_out_ends_with_a_z_nobody_can_rule_on() {
    let (g, struck) = drained(-13, Taken::Nothing).await;
    rule(&g, "not-accepted-offline").await;
    minutes(&g, 1).await;
    let closest = "ONLINE | CLOSED | OPENED/OPENED | 1:SHIFT_OPEN:ACK \
                   2:OFFLINE_SESSION_BEGIN:RMR:out 3:SELL:CANCELLED 4:SELL:CANCELLED";
    assert_eq!(state(&g).await, closest);
    assert!(attention(&g).await.is_empty());

    let g = press_everything(g, &struck).await;
    assert_eq!(
        state(&g).await,
        "ONLINE | CLOSED | ERROR/CLOSED | 1:SHIFT_OPEN:ACK 2:OFFLINE_SESSION_BEGIN:RMR:out \
         3:SELL:CANCELLED 4:SELL:CANCELLED 5:Z_REPORT:RMR"
    );
    let shown = ["DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION"];
    assert_eq!(attention(&g).await, shown);
    assert!(rulings_awaited(g.app.db()).await.is_empty());
    let check = press(&g, check_before_deregistration()).await;
    assert_eq!(check.exit_code, 77);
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
}

/// An online sale refused, then everything pressed: `reset-stop-mode` lets the register sell again
/// (into the next refusal), and it ends as above, two documents with nothing to rule on them.
#[tokio::test]
async fn an_online_refusal_ends_with_documents_nobody_can_rule_on() {
    let (g, struck) = register().await;
    struck.strike(-13);
    assert_eq!(answer(&g, "SELL", "sale").await, told(202, "IN_PROGRESS"));
    minutes(&g, 1).await;
    let g = press_everything(g, &struck).await;
    assert_eq!(
        state(&g).await,
        "ONLINE |  | ERROR/CLOSED | 1:SHIFT_OPEN:ACK 2:SELL:RMR 3:Z_REPORT:RMR"
    );
    let shown = ["DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION"];
    assert_eq!(attention(&g).await, shown);
    assert!(rulings_awaited(g.app.db()).await.is_empty());
}

// ─── 5: the session's END, a code request ─────────────────────────────────────

/// The BEGIN was taken, the tail ruled out: the drain sends the END, which is refused too. It is
/// left `ERROR_RETRYABLE`, never sent again, the register `GOING_ONLINE`, and no action moves it.
#[tokio::test]
async fn a_refused_end_leaves_the_register_going_online_for_ever() {
    let (g, struck) = drained(-13, Taken::TheBegin).await;
    rule(&g, "not-accepted-offline").await;
    let mark = audit_mark(g.app.db()).await;
    minutes(&g, 10).await;
    let rests = "GOING_ONLINE | DRAINING | RMR/RMR | 1:SHIFT_OPEN:ACK \
                 2:OFFLINE_SESSION_BEGIN:ACK 3:SELL:RMR:out 4:SELL:CANCELLED \
                 5:OFFLINE_SESSION_END:ERROR_RETRYABLE";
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
    assert_eq!(z, told(422, "SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT"));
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
}

/// A refused request for codes is a refusal, not a lost answer: nothing is outstanding.
#[tokio::test]
async fn a_code_request_refused_13_changes_nothing_and_is_not_ambiguous() {
    let (g, struck) = register().await;
    let mark = audit_mark(g.app.db()).await;
    let before = ledger(g.app.db()).await;
    struck.strike(-13);
    let request = ActionRequest::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: Some(10),
        di: 1,
    };
    let report = press(&g, request).await;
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
    }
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

    assert_eq!(answer(&g, "SELL", "sale").await, told(202, "IN_PROGRESS"));
    assert_eq!(probe.0.load(Ordering::SeqCst), 1, "one probe: reachable");
    let next = answer(&g, "SELL", "next").await;
    assert_eq!(next, told(503, "WRITE_GATE_SIBLING_PENDING"));
    assert_eq!(probe.0.load(Ordering::SeqCst), 2);
    assert_eq!(
        state(&g).await,
        "ONLINE |  | OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:SELL:ERROR_RETRYABLE"
    );
    assert_eq!(
        rows_since(&g, mark).await,
        [
            "doc_prepared/INFO",
            "sign_inputs_pinned/INFO",
            "doc_signed/INFO",
            "STAGE_SEND_INTENT_MARKED/INFO",
            "STAGE_SEND_FN_NOT_REGISTERED/ERROR",
            "WRITE_GATE_SIBLING_PENDING/WARNING",
            "INGRESS_NEW_ROW_RELEASED/INFO",
        ],
        "no row of an entry"
    );
}
