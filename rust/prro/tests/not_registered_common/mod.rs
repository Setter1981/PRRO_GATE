//! A gateway of one register over a tax service that may say "this register is not registered"
//! (`-13`) to `infoRro`, and its registration loop: the drain tests' stub behind [`Says`]. Time:
//! [`Stand::asks_after`] moves the loop's clock and the rows of the readings together.
#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::registration_loop::{pass, Memory};
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro::transports::dps::raw_reply::RawSendObservation;
use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::drain_stop_common::*;

pub const MINUTE: Duration = Duration::from_secs(60);
pub const REASON: &str = "REGISTRATION_NOT_CONFIRMED";
pub const CASH_RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;
pub const SERVICE_IN: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":5000,"return_kopecks":0}}"#;

// ─── the tax service ──────────────────────────────────────────────────────────

/// What `infoRro` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Info {
    Holds,
    Code(i32),
    NoLink,
}

pub struct Says {
    tax: Arc<TaxService>,
    info: Mutex<Info>,
    pub code_requests: AtomicUsize,
    /// How many times `statusRro` (the return probe's question) was asked.
    pub status_asked: AtomicUsize,
    /// How many times `infoRro` was asked.
    pub info_asked: AtomicUsize,
}

#[async_trait]
impl DpsChannel for Says {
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
        self.status_asked.fetch_add(1, Ordering::SeqCst);
        self.tax.status_rro(sign).await
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.info_asked.fetch_add(1, Ordering::SeqCst);
        let says = *self.info.lock().unwrap();
        match says {
            Info::Holds => Ok(RroInfo {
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
            }),
            Info::Code(code) => Err(DpsError::Authorization {
                code,
                kind: AuthorizationKind::FiscalNumberNotRegistered,
                message: "stub".into(),
            }),
            Info::NoLink => Err(DpsError::Transport("stub: no link".into())),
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
pub struct Stand {
    pub g: Gateway,
    pub says: Arc<Says>,
    memory: Memory,
    now: Instant,
}

/// `g` with its register asking through [`Says`].
pub async fn behind(mut g: Gateway) -> Stand {
    let says = Arc::new(Says {
        tax: g.tax.clone(),
        info: Mutex::new(Info::Holds),
        code_requests: AtomicUsize::new(0),
        status_asked: AtomicUsize::new(0),
        info_asked: AtomicUsize::new(0),
    });
    let dps: Arc<dyn DpsChannel> = says.clone();
    let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
        .await
        .expect("build_from_db");
    g.registry = Arc::new(registry);
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
    Stand {
        g,
        says,
        memory: Memory::default(),
        now: Instant::now(),
    }
}

/// A register with its shift opened online, the tax service checking the chain of every document;
/// `extra` — more of the config file.
pub async fn register_with(extra: &str) -> Stand {
    let s = behind(gateway_with(Seam::Closed, extra).await).await;
    s.g.tax.check_the_chain();
    issue_online(&s.g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    s
}

pub async fn register() -> Stand {
    register_with("").await
}

impl Stand {
    pub fn pool(&self) -> &SqlitePool {
        self.g.app.db()
    }

    /// `secs` pass on the loop's clock and in the rows of the readings, then the loop looks.
    pub async fn asks_after(&mut self, secs: u64) {
        self.readings_age(secs).await;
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

    /// Every reading recorded so far was `secs` seconds earlier.
    pub async fn readings_age(&self, secs: u64) {
        sqlx::query(
            "UPDATE audit_log SET created_at = datetime(created_at, ?) \
             WHERE event_type LIKE 'REGISTRATION_CHECK_%'",
        )
        .bind(format!("-{secs} seconds"))
        .execute(self.pool())
        .await
        .unwrap();
    }

    pub fn answers(&self, info: Info) {
        *self.says.info.lock().unwrap() = info;
    }

    /// The first "not registered", read by the loop; the register stays in its mode.
    pub async fn suspected(&mut self) {
        let mode = self.mode().await;
        self.answers(Info::Code(-13));
        self.asks_after(21_600).await;
        assert_eq!(self.mode().await, mode, "a suspicion moves no mode");
        assert!(self.shows_the_reason().await);
    }

    /// The tax service says "registered" at the next look.
    pub async fn confirmed(&mut self) {
        self.answers(Info::Holds);
        self.asks_after(600).await;
        assert!(!self.shows_the_reason().await);
    }

    pub async fn mode(&self) -> String {
        node_mode(self.pool()).await
    }

    pub async fn put_in_mode(&self, mode: &str) {
        self.sql(&format!("UPDATE node_state SET mode = '{mode}'"))
            .await;
    }

    pub async fn sql(&self, sql: &str) {
        sqlx::query(sql).execute(self.pool()).await.unwrap();
    }

    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    pub async fn attention(&self) -> Vec<String> {
        prro::runtime::ingress::server::build_status(self.pool(), FN, None)
            .await
            .unwrap()
            .attention
    }

    pub async fn shows_the_reason(&self) -> bool {
        self.attention().await.contains(&REASON.to_string())
    }

    pub async fn codes(&self, n: usize) {
        let codes: Vec<String> = (0..n).map(|i| format!("NREG-{i}")).collect();
        prro::admin::seed_dps_offline_codes(self.pool(), FN, &codes)
            .await
            .unwrap();
    }

    /// `n` minutes of every supervisor loop that delivers.
    pub async fn minutes(&self, n: usize) {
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
            self.clean().await;
        }
    }

    /// What was sent for the register: documents, code requests.
    pub fn sent(&self) -> (usize, usize) {
        let requests = self.says.code_requests.load(Ordering::SeqCst);
        (self.g.tax.sends(), requests)
    }

    /// What a mint would leave: the documents, the next local number, the offline codes taken, the
    /// requests on record.
    pub async fn minted(&self) -> [i64; 4] {
        [
            self.count("SELECT COUNT(*) FROM fiscal_documents").await,
            self.count("SELECT SUM(next_lnd) FROM node_state").await,
            self.count("SELECT COUNT(*) FROM offline_codes WHERE consumed_at IS NOT NULL")
                .await,
            self.count("SELECT COUNT(*) FROM ingress_inbox").await,
        ]
    }

    pub async fn clean(&self) {
        prro::db::invariant_scan::assert_clean(self.pool()).await;
    }

    pub async fn sell(&self, idem: &str) -> (u16, String) {
        let answer = drive(&self.g, CASHIER_A, "SELL", idem, CASH_SALE).await;
        (answer.status, answer.code)
    }

    /// An action of a person, from the admin page.
    pub async fn press(&self, action: ActionRequest) -> ActionReport {
        let command = action.command();
        let result = runner(&self.g)
            .run_in_service(action.parse().unwrap(), Entry::AdminPage)
            .await;
        let report = operator_actions::report(command, &result);
        eprintln!(
            "TRACE {command} EXIT {} {:?} {:?}",
            report.exit_code, report.stdout, report.stderr
        );
        report
    }

    /// The register is `ONLINE` with nothing left to deliver, every session closed.
    pub async fn works_online_again(&self) {
        assert_eq!(self.mode().await, "ONLINE");
        let sessions = session_states(self.pool()).await;
        assert!(sessions.iter().all(|s| s == "CLOSED"), "{sessions:?}");
        let undelivered = "SELECT COUNT(*) FROM fiscal_documents \
                           WHERE state NOT IN ('ACK', 'REJECTED', 'ABORTED')";
        assert_eq!(self.count(undelivered).await, 0);
        self.g.tax.assert_nothing_registered_twice();
        self.clean().await;
    }
}

pub fn told(status: u16, code: &str) -> (u16, String) {
    (status, code.to_string())
}

pub fn words(report: &ActionReport) -> String {
    format!("{:?}{:?}", report.stdout, report.stderr)
}
