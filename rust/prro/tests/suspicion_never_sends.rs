//! While the tax service's "not registered" (`-13`) stands (`registration_check::suspicion_stands`)
//! the gateway may ASK it about the register and SENDS nothing for it: no document, first send or
//! resend, and no code request (the tax service takes one as a link of the chain). The checks stand
//! in the three doors to the wire: `stage_send::run`, `delivery_reservation::authorize_resend`,
//! `offline_code_replenish::replenish_signed_by`.
//!
//! The tax service is the drain tests' stub behind [`Asked`], which answers `infoRro` and counts the
//! code requests.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use drain_stop_common::*;
use prro::admin::AdminError;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::registration_loop::{pass, Memory};
use prro::runtime::supervisor::{
    auto_replenish_all, convergence_tick_for_testing, drain_tick_for_testing,
    probe_tick_for_testing, HeldProbeLoopForTesting,
};
use prro::services::offline_sync::auto_replenish::{self, ask_once_after_adoption, Outcome, Why};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro::transports::dps::raw_reply::RawSendObservation;
use sqlx::SqlitePool;
use tokio::sync::watch;

const MINUTE: Duration = Duration::from_secs(60);
const REASON: &str = "REGISTRATION_NOT_CONFIRMED";

// ─── the tax service ──────────────────────────────────────────────────────────

struct Asked {
    tax: Arc<TaxService>,
    /// `infoRro` says the register is not registered.
    not_registered: AtomicBool,
    code_requests: AtomicUsize,
}

#[async_trait]
impl DpsChannel for Asked {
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
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        if self.not_registered.load(Ordering::SeqCst) {
            says_not_registered()
        } else {
            Ok(RroInfo {
                status_rro: 1,
                open_shift: true,
                online: true,
                last_signer: "stub".into(),
                name: "stub".into(),
                name_to: "stub".into(),
                addr: "stub".into(),
                single_tax: false,
                offline_allowed: true,
                add_num: 0,
                pn: String::new(),
                operators: Vec::new(),
                tins: String::new(),
                lnum: 1,
                name_pay: String::new(),
            })
        }
    }
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.code_requests.fetch_add(1, Ordering::SeqCst);
        self.tax.ask_offline_codes(envelope).await
    }
}

fn says_not_registered() -> Result<RroInfo, DpsError> {
    Err(DpsError::Authorization {
        code: -13,
        kind: AuthorizationKind::FiscalNumberNotRegistered,
        message: "stub".into(),
    })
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

/// A gateway and its registration loop (memory, clock).
struct Stand {
    g: Gateway,
    asked: Arc<Asked>,
    memory: Memory,
    now: Instant,
}

/// `g` with its register asking through [`Asked`].
async fn behind(mut g: Gateway) -> Stand {
    let asked = Arc::new(Asked {
        tax: g.tax.clone(),
        not_registered: AtomicBool::new(false),
        code_requests: AtomicUsize::new(0),
    });
    let dps: Arc<dyn DpsChannel> = asked.clone();
    let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
        .await
        .expect("build_from_db");
    g.registry = Arc::new(registry);
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
    Stand {
        g,
        asked,
        memory: Memory::default(),
        now: Instant::now(),
    }
}

/// A register with its shift opened online.
async fn register() -> Stand {
    let s = behind(gateway(Seam::Closed).await).await;
    issue_online(&s.g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    s
}

impl Stand {
    fn pool(&self) -> &SqlitePool {
        self.g.app.db()
    }

    /// `secs` pass on the loop's clock and in the rows of the readings, then the loop looks.
    async fn asks_after(&mut self, secs: u64) {
        sqlx::query(
            "UPDATE audit_log SET created_at = datetime(created_at, ?) \
             WHERE event_type LIKE 'REGISTRATION_CHECK_%'",
        )
        .bind(format!("-{secs} seconds"))
        .execute(self.g.app.db())
        .await
        .unwrap();
        self.now += Duration::from_secs(secs);
        let (_keep, mut shutdown) = watch::channel(false);
        pass(
            &self.g.app,
            &self.g.registry,
            &[FN.to_string()],
            Duration::from_secs(21_600),
            &mut self.memory,
            self.now,
            &mut shutdown,
        )
        .await;
    }

    /// The first "not registered"; `mode` — where it leaves the register.
    async fn suspected(&mut self, mode: &str) {
        self.asked.not_registered.store(true, Ordering::SeqCst);
        self.asks_after(21_600).await;
        assert_eq!(node_mode(self.pool()).await, mode);
        self.shows_the_reason().await;
    }

    /// The first "not registered" met the register in `CRYPTO_DEGRADED`, which has ended since: in
    /// `mode` under a standing suspicion.
    async fn suspected_in(&mut self, mode: &str) {
        self.put_in_mode("CRYPTO_DEGRADED").await;
        self.suspected("CRYPTO_DEGRADED").await;
        self.put_in_mode(mode).await;
    }

    async fn put_in_mode(&self, mode: &str) {
        sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
            .bind(mode)
            .bind(FN)
            .execute(self.pool())
            .await
            .unwrap();
    }

    /// The tax service says "registered" at the next look.
    async fn lifted(&mut self) {
        self.asked.not_registered.store(false, Ordering::SeqCst);
        self.asks_after(600).await;
        assert!(!self.reasons().await.contains(&REASON.to_string()));
    }

    async fn reasons(&self) -> Vec<String> {
        prro::runtime::ingress::server::build_status(self.pool(), FN, None)
            .await
            .unwrap()
            .attention
    }

    async fn shows_the_reason(&self) {
        let reasons = self.reasons().await;
        assert!(reasons.contains(&REASON.to_string()), "{reasons:?}");
    }

    /// `n` minutes of every supervisor loop that delivers.
    async fn minutes(&self, n: usize) {
        let g = &self.g;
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

    /// What was sent for the register: documents, code requests, and the attempts on record.
    async fn sent(&self) -> (usize, usize, i64) {
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM transport_trace WHERE is_probe = 0")
                .fetch_one(self.pool())
                .await
                .unwrap();
        let requests = self.asked.code_requests.load(Ordering::SeqCst);
        (self.g.tax.sends(), requests, attempts)
    }

    /// Five minutes of the loops leave the register exactly as it is: nothing sent, no attempt on
    /// record, no mode moved, no row of a resend or of a verdict for a person. The tax service was
    /// asked `lastChk` all the same.
    async fn nothing_is_sent_over_the_hold(&self) {
        let pool = self.pool();
        let (sent, before) = (self.sent().await, ledger(pool).await);
        let (mark, asked) = (audit_mark(pool).await, self.g.tax.last_chks());
        self.minutes(5).await;
        assert_eq!(self.sent().await, sent);
        assert_eq!(ledger(pool).await, before);
        assert!(self.g.tax.last_chks() > asked, "the question stays");
        let rows = audit_since(pool, mark).await;
        let resend = |event: &str| event.contains("RESEND") || event.contains("NEEDS_A_PERSON");
        assert!(!rows.iter().any(|(e, _)| resend(e)), "{rows:?}");
        self.shows_the_reason().await;
        self.clean().await;
    }

    async fn clean(&self) {
        prro::db::invariant_scan::assert_clean(self.pool()).await;
    }

    async fn press(&self, action: ActionRequest) -> ActionReport {
        let command = action.command();
        let result = runner(&self.g)
            .run_in_service(action.parse().unwrap(), Entry::AdminPage)
            .await;
        operator_actions::report(command, &result)
    }

    /// `action` is refused by the suspicion's name, and changes and sends nothing.
    async fn refuses(&self, action: ActionRequest) {
        let (sent, before) = (self.sent().await, ledger(self.pool()).await);
        let report = self.press(action).await;
        assert_eq!(report.exit_code, 75, "{report:?}");
        assert!(report.stderr.join("\n").contains(REASON), "{report:?}");
        assert_eq!(self.sent().await, sent);
        assert_eq!(ledger(self.pool()).await, before);
    }
}

fn send_again() -> ActionRequest {
    ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    }
}

/// An online sale held (`held`): lost on its way, or taken with its answer lost.
async fn held_online(taken: bool) -> Stand {
    let s = register().await;
    match taken {
        true => s.g.tax.lose_answer_in(0),
        false => s.g.tax.drop_send_in(0),
    }
    s.g.tax.last_chk_down(true);
    drive(&s.g, CASHIER_A, "SELL", "held", CASH_SALE).await;
    assert_eq!(node_mode(s.pool()).await, "STOP_MODE", "fixture");
    assert_eq!(doc_state(s.pool(), "held").await, "SENDING", "fixture");
    s.g.tax.last_chk_down(false);
    s
}

/// An offline sale held (`held`) by the drain, which the lost link has interrupted since: the
/// register `OFFLINE`. The link is back.
async fn held_in_an_interrupted_drain(taken: bool) -> Stand {
    let s = register().await;
    go_offline(&s.g, 10).await;
    for idem in ["off-1", "held", "off-3"] {
        issue(&s.g, CASHIER_A, "SELL", idem, CASH_SALE).await;
    }
    link_back(&s.g).await;
    // The BEGIN, the first sale, the second.
    match taken {
        true => s.g.tax.lose_answer_in(2),
        false => s.g.tax.drop_send_in(2),
    }
    stop(&s.g).await;
    s.g.tax.last_chk_down(true);
    HeldProbeLoopForTesting::default()
        .tick(&s.g.app, &s.g.registry, &[FN.to_string()])
        .await;
    assert_eq!(node_mode(s.pool()).await, "OFFLINE", "fixture");
    assert_eq!(doc_state(s.pool(), "held").await, "SENDING", "fixture");
    s.g.tax.last_chk_down(false);
    s
}

// ─── the held document ────────────────────────────────────────────────────────

/// Over a stop: `lastChk` shows what stood before the held sale, so the resolver would send it again
/// — and does not while the suspicion stands; a person's «Передати ще раз» is refused by name. After
/// "registered" the resolver sends it and it is taken.
#[tokio::test]
async fn a_held_sale_is_not_sent_again_over_a_stop() {
    let mut s = held_online(false).await;
    s.suspected("STOP_MODE").await;
    s.nothing_is_sent_over_the_hold().await;
    s.refuses(send_again()).await;

    s.lifted().await;
    let before = s.g.tax.sends();
    s.minutes(1).await;
    assert_eq!(s.g.tax.sends(), before + 1);
    assert_eq!(doc_state(s.pool(), "held").await, "ACK");
    assert_eq!(node_mode(s.pool()).await, "ONLINE");
    s.g.tax.assert_nothing_registered_twice();
    s.clean().await;
}

/// On a register that sells offline: the drain's held sale, the drain interrupted, the first "not
/// registered" — the register stays `OFFLINE`. After "registered" the backlog is delivered.
#[tokio::test]
async fn a_held_sale_of_an_interrupted_drain_is_not_sent_again_over_the_block() {
    let mut s = held_in_an_interrupted_drain(false).await;
    s.suspected("OFFLINE").await;
    s.nothing_is_sent_over_the_hold().await;
    s.refuses(send_again()).await;

    s.lifted().await;
    s.minutes(4).await;
    for idem in ["off-1", "held", "off-3"] {
        assert_eq!(doc_state(s.pool(), idem).await, "ACK", "{idem}");
    }
    assert_eq!(node_mode(s.pool()).await, "ONLINE");
    assert_eq!(session_states(s.pool()).await, ["CLOSED"]);
    s.g.tax.assert_nothing_registered_twice();
    s.clean().await;
}

/// The tax service DID take the held sale: the question settles it while the suspicion stands, and
/// nothing is sent. The register that was selling offline goes on in its session: the settled hold
/// would have the drain go on, and it does not run.
#[tokio::test]
async fn a_held_sale_the_tax_service_took_is_settled_by_the_question() {
    let mut online = held_online(true).await;
    online.suspected("STOP_MODE").await;
    let mut offline = held_in_an_interrupted_drain(true).await;
    offline.suspected("OFFLINE").await;
    for (s, mode) in [(online, "ONLINE"), (offline, "OFFLINE")] {
        let sent = s.sent().await;
        s.minutes(3).await;
        assert_eq!(s.sent().await, sent, "{mode}");
        assert_ne!(doc_state(s.pool(), "held").await, "SENDING", "{mode}");
        assert!(server_number(s.pool(), "held").await.is_some(), "{mode}");
        assert_eq!(node_mode(s.pool()).await, mode);
        s.shows_the_reason().await;
        s.clean().await;
    }
}

/// A person ends the register an hour later: the loops send nothing and write nothing over its held
/// sale.
#[tokio::test]
async fn after_the_verdict_nothing_is_sent_and_nothing_changes() {
    for (mut s, mode) in [
        (held_online(false).await, "STOP_MODE"),
        (held_in_an_interrupted_drain(false).await, "OFFLINE"),
    ] {
        s.suspected(mode).await;
        s.asks_after(3_601).await;
        assert_eq!(
            node_mode(s.pool()).await,
            mode,
            "the answer alone ends nothing"
        );
        let ended = ActionRequest::Deregister {
            fiscal_number: FN.into(),
            i_am_sure: true,
        };
        assert_eq!(s.press(ended).await.exit_code, 0);
        assert_eq!(node_mode(s.pool()).await, "DEREGISTERED");
        let now = |s: &Stand| (s.g.tax.sends(), s.g.tax.last_chks());
        let (asked, before) = (now(&s), ledger(s.pool()).await);
        let mark = audit_mark(s.pool()).await;
        s.minutes(3).await;
        assert_eq!(now(&s), asked, "{mode}: neither sent nor asked");
        assert_eq!(ledger(s.pool()).await, before, "{mode}");
        assert_eq!(audit_mark(s.pool()).await, mark, "{mode}: no row");
        s.clean().await;
    }
}

/// No suspicion — nobody has asked, or the last word is "registered": the held sale is sent again at
/// the first pass, as before.
#[tokio::test]
async fn a_register_without_a_suspicion_is_served_as_before() {
    for has_been_asked in [false, true] {
        let mut s = held_online(false).await;
        if has_been_asked {
            s.asks_after(21_600).await;
        }
        let before = s.g.tax.sends();
        s.minutes(1).await;
        assert_eq!(s.g.tax.sends(), before + 1, "{has_been_asked}");
        assert_eq!(doc_state(s.pool(), "held").await, "ACK");
        s.clean().await;
    }
}

// ─── the END of an offline session ────────────────────────────────────────────

/// The session's END refused, its next attempt due, the register `GOING_ONLINE` under a suspicion:
/// neither the drain nor a person makes a new END. After "registered" it is made and the session
/// closes.
#[tokio::test]
async fn no_new_end_of_a_session_is_made_under_a_suspicion() {
    let mut s = register().await;
    go_offline(&s.g, 10).await;
    issue(&s.g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    link_back(&s.g).await;
    s.g.tax.reject_send_with(2, -14);
    drain_tick(&s.g).await.expect("the drain tick");
    let refused = "SELECT COUNT(*) FROM fiscal_documents \
                   WHERE doc_type = 'OFFLINE_SESSION_END' AND state = 'REJECTED'";
    let refused: i64 = sqlx::query_scalar(refused)
        .fetch_one(s.pool())
        .await
        .unwrap();
    assert_eq!(refused, 1, "fixture");
    s.suspected_in("GOING_ONLINE").await;
    end_refused_ago(s.pool(), 7_200).await;

    let (sent, before) = (s.sent().await, ledger(s.pool()).await);
    s.minutes(3).await;
    assert_eq!(s.sent().await, sent);
    assert_eq!(ledger(s.pool()).await, before);
    s.refuses(send_again()).await;

    s.lifted().await;
    s.minutes(2).await;
    assert_eq!(node_mode(s.pool()).await, "ONLINE");
    assert_eq!(session_states(s.pool()).await, ["CLOSED"]);
    s.clean().await;
}

// ─── the first send of a document a dead process left signed ──────────────────

/// A process died between the signature and the send. The next start sends such a document of an
/// `ONLINE` register — not while the suspicion stands: it rests as it was, and the start after
/// "registered" sends it.
#[tokio::test]
async fn a_start_does_not_send_a_signed_document_under_a_suspicion() {
    let mut s = register().await;
    let cut = "CREATE TRIGGER susp_dies_before_the_send BEFORE UPDATE ON fiscal_documents \
               WHEN NEW.state IN ('SENDING', 'ABORTED') BEGIN SELECT RAISE(ABORT, 'the process died'); END";
    sqlx::query(cut).execute(s.pool()).await.unwrap();
    drive(&s.g, CASHIER_A, "SELL", "signed", CASH_SALE).await;
    sqlx::query("DROP TRIGGER susp_dies_before_the_send")
        .execute(s.pool())
        .await
        .unwrap();
    assert_eq!(doc_state(s.pool(), "signed").await, "SIGNED", "fixture");
    s.suspected_in("ONLINE").await;

    let sends = s.g.tax.sends();
    let mut s = behind(s.g.restart().await).await;
    assert_eq!(s.g.tax.sends(), sends);
    assert_eq!(doc_state(s.pool(), "signed").await, "SIGNED");
    assert_eq!(node_mode(s.pool()).await, "ONLINE");
    let errors = audit_rows(s.pool(), "BOOT_DISPATCH_ERROR").await;
    assert!(
        errors
            .iter()
            .any(|(_, row)| row.to_string().contains(REASON)),
        "{errors:?}"
    );

    s.lifted().await;
    let s = behind(s.g.restart().await).await;
    assert_eq!(s.g.tax.sends(), sends + 1);
    s.minutes(1).await;
    assert_eq!(doc_state(s.pool(), "signed").await, "ACK");
    s.clean().await;
}

// ─── the code request ─────────────────────────────────────────────────────────

fn settings() -> auto_replenish::Settings {
    auto_replenish::Settings {
        enabled: true,
        min_free: 50,
        batch: 500,
        check_every: Duration::from_secs(300),
        backoff: Duration::from_secs(3_600),
        reach_timeout: Duration::from_millis(200),
    }
}

impl Stand {
    /// One look of the service at the register's codes, with nothing remembered.
    async fn looks_at_the_codes(&self) {
        let (_keep, shutdown) = watch::channel(false);
        auto_replenish_all(
            &self.g.app,
            &self.g.registry,
            &[FN.to_string()],
            &shutdown,
            None,
            &settings(),
            &mut auto_replenish::Memory::default(),
        )
        .await;
    }

    fn code_requests(&self) -> usize {
        self.asked.code_requests.load(Ordering::SeqCst)
    }
}

/// An `ONLINE` register short of codes, under a suspicion: the service, periodically and after an
/// adoption, asks for none, and its periodic looks leave no row. After "registered" it asks.
#[tokio::test]
async fn no_code_request_is_sent_under_a_suspicion() {
    let mut s = register().await;
    s.suspected_in("ONLINE").await;
    let mark = audit_mark(s.pool()).await;
    for _ in 0..3 {
        s.looks_at_the_codes().await;
    }
    assert_eq!(s.code_requests(), 0);
    assert_eq!(audit_since(s.pool(), mark).await, []);

    let key = signing_ctx_for(CASHIER_A);
    let dps = s.asked.as_ref();
    let after = ask_once_after_adoption(&s.g.app, dps, &key, None, &settings(), FN).await;
    assert_eq!(after, Outcome::NotAsked(Why::RegistrationNotConfirmed));
    assert_eq!(s.code_requests(), 0);
    s.clean().await;

    s.lifted().await;
    s.looks_at_the_codes().await;
    assert_eq!(s.code_requests(), 1);
}

/// A person's «Запросити офлайн-коди» on the same register is refused `REGISTRATION_NOT_CONFIRMED`,
/// exit 75, before the request is built: no intent on record. After "registered" it is sent.
#[tokio::test]
async fn a_persons_code_request_is_refused_by_name_under_a_suspicion() {
    let request = || ActionRequest::RequestOfflineCodes {
        fiscal_number: FN.into(),
        size: Some(10),
        di: 1,
    };
    let mut s = register().await;
    s.suspected_in("ONLINE").await;
    s.refuses(request()).await;
    let intents = audit_rows(s.pool(), "OFFLINE_CODES_REQUEST_INTENT").await;
    assert!(intents.is_empty(), "{intents:?}");
    s.clean().await;

    s.lifted().await;
    s.press(request()).await;
    assert_eq!(s.code_requests(), 1);
}

/// A code request refused before the wire is told as that refusal, never as a request that failed:
/// offline documents still to be delivered, "not registered" not confirmed yet, the register ended
/// while the request waited for its lease.
#[tokio::test]
async fn a_code_request_refused_before_the_wire_is_not_told_as_a_failed_one() {
    let request = |s: &Stand| {
        let action = ActionRequest::RequestOfflineCodes {
            fiscal_number: FN.into(),
            size: Some(10),
            di: 1,
        };
        let (runner, action) = (runner(&s.g), action.parse().unwrap());
        async move { runner.run_in_service(action, Entry::AdminPage).await }
    };

    let undelivered = register().await;
    go_offline(&undelivered.g, 10).await;
    issue(&undelivered.g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    let refused = request(&undelivered).await.unwrap_err();
    assert!(
        matches!(refused, AdminError::ReplenishRefusedDrainFirst(_)),
        "{refused:?}"
    );
    assert_eq!((refused.exit_code(), undelivered.code_requests()), (64, 0));

    let mut suspected = register().await;
    suspected.suspected_in("ONLINE").await;
    let refused = request(&suspected).await.unwrap_err();
    assert!(
        matches!(&refused, AdminError::RegistrationNotConfirmed(register) if register == FN),
        "{refused:?}"
    );
    assert_eq!((refused.exit_code(), suspected.code_requests()), (75, 0));

    let ended = register().await;
    let (reconcile, lease) = ended.g.app.deregistration_gates(FN).await;
    let mut waits = tokio::spawn(request(&ended));
    let early = tokio::time::timeout(Duration::from_secs(1), &mut waits).await;
    assert!(early.is_err(), "it waits for the lease: {early:?}");
    // Shared with the transaction, as in production: the lease outlives the commit, or the request
    // takes it before the commit and still reads the register as it was.
    let lease = Arc::new(lease);
    let held = lease.clone();
    prro::db::tx::with_immediate(ended.pool(), move |tx| {
        Box::pin(async move {
            let readings = not_registered_twice();
            prro::services::deregistered::deregister_tx(tx, &held, FN, &readings, None).await
        })
    })
    .await
    .unwrap();
    drop(lease);
    drop(reconcile);
    let refused = waits.await.unwrap().unwrap_err();
    assert!(
        matches!(&refused, AdminError::RegisterDeregistered(register) if register == FN),
        "{refused:?}"
    );
    assert_eq!((refused.exit_code(), ended.code_requests()), (65, 0));
}

/// The suspicion is named before anything else that is missing: «Передати ще раз» on a register
/// whose cashier key is not loaded is refused by it, not by the key.
#[tokio::test]
async fn the_suspicion_is_named_before_a_missing_key() {
    let mut s = held_online(false).await;
    s.suspected("STOP_MODE").await;
    let dps: Arc<dyn DpsChannel> = s.asked.clone();
    let registry = BindingsRegistry::build_from_db(s.g.app.db_secure(), s.pool(), dps, &Loader)
        .await
        .expect("build_from_db");
    s.g.registry = Arc::new(registry.only(&std::collections::HashSet::new()));
    assert!(!runner(&s.g).key_loaded(FN), "fixture");
    s.refuses(send_again()).await;
}

/// A code request's answer was lost before the suspicion: the question settles it (the tax service's
/// latest check is that request) and no other request follows.
#[tokio::test]
async fn a_lost_code_request_is_settled_by_the_question_and_none_follows() {
    let mut s = register().await;
    s.g.tax.last_chk_down(true);
    s.looks_at_the_codes().await;
    assert_eq!(s.code_requests(), 1, "fixture");
    s.g.tax.last_chk_down(false);
    s.g.tax.process_code_request();
    s.suspected_in("ONLINE").await;

    s.looks_at_the_codes().await;
    let settled =
        "SELECT COUNT(*) FROM chain_seed_transitions WHERE source = 'T112_CONFIRMED_LATE'";
    let settled: i64 = sqlx::query_scalar(settled)
        .fetch_one(s.pool())
        .await
        .unwrap();
    assert_eq!((settled, s.code_requests()), (1, 1));
    s.clean().await;
}

// ─── every way to the wire ────────────────────────────────────────────────────

fn sources() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// The production lines of a source: no comments, nothing from the file's first test module on.
fn code_of(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    let tests_begin = text
        .match_indices("\nmod ")
        .find(|(at, _)| text[*at..].lines().nth(1).unwrap().contains("test"))
        .map_or(text.len(), |(at, _)| at);
    let lines = text[..tests_begin].lines();
    lines
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Where the gateway sends for a register. A new line here needs the reason it cannot send while
/// "not registered" stands: it goes through one of the three doors, and each door asks.
#[test]
fn every_way_to_the_wire_goes_through_a_door_that_asks() {
    let ways = [
        "send_chk(",
        "send_chk_observed(",
        "ask_offline_codes(",
        ".ping(",
        "submit_authorized(",
        "resubmit_held(",
        "authorize_resend(",
        "resend_held(",
        "stage_send::run(",
        "replenish_signed_by(",
    ];
    let mut found = BTreeMap::new();
    let mut folders = vec![sources()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(sources()).unwrap().display().to_string();
            let name = name.replace('\\', "/");
            // The channel itself.
            if name == "transports/dps" {
                continue;
            }
            if path.is_dir() {
                folders.push(path);
            } else if name.ends_with(".rs") {
                let code = code_of(&path);
                for way in ways {
                    // A call, not the definition of a function of that name.
                    let is_call = |l: &&str| l.contains(way) && !l.contains("fn ");
                    let calls = code.lines().filter(is_call).count();
                    if calls > 0 {
                        found.insert((name.clone(), way), calls);
                    }
                }
            }
        }
    }
    let watch = "services/registration_watch.rs";
    let stage_send = "services/write_path/stage_send.rs";
    let submit = "services/write_path/submit.rs";
    let codes = "services/offline_sync/offline_code_replenish.rs";
    let the_look = "services/offline_sync/auto_replenish.rs";
    let the_start = "services/reconciliation/boot_phase.rs";
    let drain = "services/offline_sync/backlog_drain.rs";
    let resolver = "services/reconciliation/held_resolution.rs";
    let permit = "db/repositories/delivery_reservation.rs";
    let expected = [
        // The watch passes each call on to the channel.
        (watch, "send_chk(", 1),
        (watch, "send_chk_observed(", 1),
        (watch, "ask_offline_codes(", 1),
        (watch, ".ping(", 1),
        // The wire of a document, under the permit of a first send or of a resend.
        (submit, "send_chk_observed(", 1),
        (submit, "resubmit_held(", 1),
        (stage_send, "submit_authorized(", 1),
        (stage_send, "resubmit_held(", 1),
        // Door 1, a first send: the write path, the start (two), the drain (a document, the END).
        ("services/write_path/inline.rs", "stage_send::run(", 1),
        (the_start, "stage_send::run(", 2),
        (drain, "stage_send::run(", 2),
        // Door 2, a resend: the held resolver's and a person's; the other two are the tests'.
        (resolver, "resend_held(", 1),
        (stage_send, "authorize_resend(", 1),
        (permit, "authorize_resend(", 2),
        // Door 3, a code request: a person's, the service's (periodic, after an adoption or an
        // addition), the command line's.
        (codes, "ask_offline_codes(", 1),
        (codes, "replenish_signed_by(", 1),
        ("operator_actions.rs", "replenish_signed_by(", 1),
        (the_look, "replenish_signed_by(", 1),
    ];
    let expected = expected.map(|(file, way, count)| ((file.to_string(), way), count));
    assert_eq!(found, BTreeMap::from(expected));

    for (file, door) in [
        (stage_send, "async fn run_one_attempt("),
        (permit, "async fn authorize_resend("),
        (codes, "async fn replenish_signed_by("),
    ] {
        let code = code_of(&sources().join(file));
        let body = &code[code.find(door).expect(door)..];
        let asks = body.find("registration_check::suspicion_stands");
        let next = body[1..].find("\npub").unwrap_or(body.len());
        assert!(asks.is_some_and(|at| at < next), "{file}: {door}");
    }
}
