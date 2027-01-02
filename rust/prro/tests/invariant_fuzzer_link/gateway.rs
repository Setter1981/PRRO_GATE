//! The link lane's gateway: one to three registers (ONE cashier each — the register's primary,
//! opener of every shift, so no signer rule of the server can refuse anything) in ONE gateway
//! process over one database, booted from a config file kept in the case's folder: the real
//! ingress core and write path (`InlineWritePath` with the case's clock and the automatic offline
//! entry's reachability read from the link), the supervisor's real loops, a clean restart and a
//! kill — every channel the gateway is handed is the case's ONE [`LinkChannel`]. Made-up registers
//! and names; nothing reaches a tax server.
//!
//! **A round** ([`Lane::ticks`]) — the case's clock moves 60 s, then, in this order, each of the
//! supervisor's real loops is given its turn for every register and runs if its own schedule says
//! it is due: the return-online probe (`supervisor::probe_tick_for_testing`, the probe loop's real
//! pass: it leaves a register alone while its scheduled drain is not due; its interval is 60 s, so
//! it is due every round), the scheduled drain
//! (`supervisor::drain_tick_for_testing`: the back-off-gated `App::drain_offline_backlog_scheduled`
//! and the supervisor's own reading of it, step 3's interrupt; the loop wakes every 60 s and the
//! back-off decides), the held probe (`supervisor::HeldProbeLoopForTesting`, its state kept for the
//! life of the process: the per-register back-off and stopped window decide), then the online
//! convergence (`App::converge_online_for_fn` per register, what the convergence loop runs; 60 s,
//! no back-off). The design's list of a round's loops does not name the convergence; it is in the
//! round because production runs it, and without it an online document left `SENT` by a lost
//! `lastChk` after its acceptance never reaches `ACK` (seen: P5 red on a resting `SELL:SENT`). The
//! automatic Z is not in the round.
//!
//! **The automatic request for offline codes** is off in a gateway whose registers start with
//! [`CODES`] codes ([`Pool::Plenty`]) and on in the others ([`Pool::Few`], [`Pool::Empty`]), by the
//! config file as in production. It rides on the probe loop there
//! (`supervisor::spawn_probe_loop`: after the probe's pass, when its own schedule is due,
//! `auto_replenish_all` over the registers), and so in the round: after the probe's pass, on the
//! same `auto_replenish::Schedule` and `Memory` (the process's; a start begins them anew), with the
//! config's settings, `auto_replenish::tick_for_register` — the function `auto_replenish_all` calls
//! for each register — for each register. Not `auto_replenish_all` itself: it reads the wall clock
//! inside, and the five minutes a register rests after a lost answer would never pass here.
//!
//! The 60 s reach every clock those schedules are judged on: the write path's injected clock (the
//! time budgets), the drain's back-off (`App::advance_drain_backoff_for_testing`: its next eligible
//! moment 60 s earlier — what `App::drain_due` and the scheduled drain read), the held loop's clock
//! (`HeldProbeLoopForTesting::advance`, the lane's one `test-support` seam in `runtime/
//! supervisor.rs`: `held_probe_tick` takes its clock as a parameter, production passes
//! `tokio::time::Instant::now`), the codes loop's (`tick_for_register` takes it as a parameter) — and
//! SQLite's, on which the resend gap and the age of a lost codes answer are judged (every
//! `transport_trace` row's start and every `OFFLINE_CODES_REQUEST_AMBIGUOUS` row's time move 60 s
//! into the past). Nothing else moves the clock.
//!
//! **The registration check** runs only in the cases of the registration part
//! (`lane::registration`, [`Lane::ask_about_registration`]): the service's own look
//! (`runtime::registration_loop::pass`, its memory the process's) at the end of every round and at
//! the end of every start — a start's first look asks about every register. Its clock is the
//! rounds', and so is the age of its readings' rows (`REGISTRATION_CHECK_*`), on which the hour
//! before the verdict is judged. It asks every [`REGISTRATION_EVERY`], not every six hours: the
//! interval is a parameter of the look, and a register struck off with nothing to send is then
//! found within the settle.
//!
//! **A kill** ([`Lane::run`]): the link's kill mark makes the n-th wire call panic with
//! [`Killed`]; every step runs under `catch_unwind`; a step that died drops the whole gateway (the
//! App, its pools, its process lock, the held loop's state) and boots a new one over the same
//! database — the supervisor's start (`App::boot`, the registry, the boot reconciliation
//! `App::reconcile_pending_with`, the boot inbox-reaper sweep), as `runtime/supervisor.rs` runs it
//! (step 5c and the sweep). A kill may fire inside that start too: then it starts again.
//!
//! **The held loop's first pass is part of every start** (a clean one and one after a kill):
//! production's held loop makes its first pass at once, not after its interval
//! (`supervisor::spawn_held_probe_loop`: `next = Duration::ZERO` before the first sleep), so a
//! register the start put back to its stop over an interrupted drain's hold is asked about right
//! away and sells offline again when the tax service cannot be asked. The lane calls the same pass
//! (`HeldProbeLoopForTesting::tick`, the new process's own loop state) before the start is over;
//! the clock does not move. With no hold resting the pass makes no wire call. What the lane does
//! NOT show: in production the ingress is served from the same moment, so a request that arrives
//! before that first pass has ended is still refused by the stop.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use sqlx::SqlitePool;

use prro::app::App;
use prro::config::AppConfig;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::runtime::ingress::server::IngressState;
use prro::runtime::key_loader::build_fn_sign;
use prro::runtime::registration_loop;
use prro::runtime::supervisor::{
    drain_tick_for_testing, probe_tick_for_testing, HeldProbeLoopForTesting,
};
use prro::services::offline_sync::auto_replenish;
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::time_budget::{Clock, FixedClock};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckSignBlob;

use super::link::{Killed, LinkChannel, LinkReach};

/// One round of the supervisor's loops is this much of every clock (see the module docs).
pub const ROUND_SECS: u64 = 60;

/// How often the registration check asks about a register nothing is wrong with.
pub const REGISTRATION_EVERY: Duration = Duration::from_secs(1_800);

/// Offline codes per register under [`Pool::Plenty`] (the automatic codes request is off).
pub const CODES: usize = 300;

/// Offline codes per register under [`Pool::Few`].
pub const FEW_CODES: usize = 6;

/// A register of a small pool asks for codes when this many are left, or fewer (a one-receipt
/// outage leaves exactly so many of [`FEW_CODES`]).
pub const ASK_AT: i64 = 4;

/// ... and asks for so many.
pub const ASK_FOR: i64 = 6;

/// What the registers' offline codes begin with, and whether the service asks for more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    /// [`CODES`]; the automatic request off.
    Plenty,
    /// [`FEW_CODES`]; the automatic request on.
    Few,
    /// None; the automatic request on.
    Empty,
}

impl Pool {
    fn codes(self) -> usize {
        match self {
            Pool::Plenty => CODES,
            Pool::Few => FEW_CODES,
            Pool::Empty => 0,
        }
    }
}

/// Invented register numbers (up to three).
pub const FNS: [&str; 3] = ["4000006601", "4000006602", "4000006603"];

pub const NO_GOODS: &str = r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#;
pub const CASH_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;
pub const CASH_RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;
pub const SERVICE_IN: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":5000,"return_kopecks":0}}"#;
pub const SERVICE_OUT: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":0,"return_kopecks":1000}}"#;
pub const CASH_ADVANCE: &str = r#"{"direction":"SALE","goods":[],"payments":[{"type":"CASHLESS_1","amount_kopecks":1000,"acquirer_slip":{"payment_form_index":2,"merchant_id":"M-1","terminal_id":"T-1","operation_type":"PURCHASE","pan":"**** 4242","approval_code":"APPR1","payment_system":"Visa","transaction_code":"RRN-1","fee_kopecks":0,"cashier_signature_placeholder":false,"cardholder_signature_placeholder":false}}],"totals":{"sale_kopecks":0,"return_kopecks":0}}"#;

/// The case's clock: the wall clock at the start, moved on only by the rounds.
pub struct LaneClock(Mutex<FixedClock>);

impl LaneClock {
    fn start() -> Arc<Self> {
        Arc::new(LaneClock(Mutex::new(FixedClock::new(chrono::Utc::now()))))
    }

    fn advance(&self, seconds: i64) {
        let mut clock = self.0.lock().unwrap();
        *clock = clock.advance(seconds);
    }
}

impl Clock for LaneClock {
    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        self.0.lock().unwrap().now_utc()
    }
}

/// Every register's key, as the service loads it: an attached CMS around the document (the
/// signature value stubbed), so the server's `lastChk` content is the document's own XML.
struct Loader;

#[async_trait]
impl OperatorKeyLoader for Loader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &std::path::Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(crate::drain_stop_common::signing_ctx_for(operator_id))
            .map(|ctx| crate::lane::signing::behind_its_key(operator_id, ctx))
    }
}

/// One register of the case: its number and its one cashier.
#[derive(Debug, Clone)]
pub struct Register {
    pub fn_id: String,
    pub cashier: String,
}

/// The gateway process now running.
pub struct Gw {
    pub app: App,
    pub wp: Arc<dyn WritePathEntry>,
    pub registry: Arc<BindingsRegistry>,
    /// The held-probe loop's state (its back-off, its stopped windows): the process's.
    held: tokio::sync::Mutex<HeldProbeLoopForTesting>,
    /// The state the probe loop keeps for the automatic request for offline codes: the process's.
    codes: tokio::sync::Mutex<CodesLoop>,
    /// The registration check's loop: the process's.
    asks: tokio::sync::Mutex<RegistrationLoop>,
}

/// See [`Gw::asks`] and the module docs.
#[derive(Default)]
struct RegistrationLoop {
    memory: registration_loop::Memory,
    /// How far this process's rounds have moved the loop's clock.
    ahead: Duration,
}

impl RegistrationLoop {
    async fn look(&mut self, app: &App, registry: &BindingsRegistry, fns: &[String]) {
        let (_keep, mut shutdown) = tokio::sync::watch::channel(false);
        registration_loop::pass(
            app,
            registry,
            fns,
            REGISTRATION_EVERY,
            &mut self.memory,
            std::time::Instant::now() + self.ahead,
            &mut shutdown,
        )
        .await;
    }
}

/// See [`Gw::codes`] and the module docs.
struct CodesLoop {
    due: auto_replenish::Schedule,
    memory: auto_replenish::Memory,
    /// How far this process's rounds have moved the loop's clock.
    ahead: Duration,
}

impl CodesLoop {
    fn starting() -> Self {
        CodesLoop {
            due: auto_replenish::Schedule::starting(std::time::Instant::now()),
            memory: auto_replenish::Memory::default(),
            ahead: Duration::ZERO,
        }
    }
}

/// What the POS was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    /// The document's state on a success, the error code otherwise.
    pub code: String,
    /// Of a success, and of `AWAITS_OPERATOR_RULING` / a Z report that waits for a person.
    pub document_id: Option<String>,
    pub fiscal_id: Option<String>,
    /// The tax service's number of the document that waits for a person.
    pub server_fiscal_no: Option<String>,
    pub message: String,
    /// What a success says of the money.
    pub money: Option<crate::cash_line::Answered>,
}

impl Answer {
    /// "Done": a receipt issued (online or offline).
    pub fn done(&self) -> bool {
        self.status == 200 && matches!(self.code.as_str(), "ACK" | "OFFLINE_LOCAL_ACK")
    }
}

/// How an operator action ended, as the person reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said {
    /// Done (exit 0).
    Done,
    /// `adopt-register`: already in step, or nothing at the tax service — "nothing was changed"
    /// (exit 0).
    NothingToAdopt,
    /// `check-held` with nothing held (exit 0).
    NothingHeld,
    /// `check-held`: the resolver's pass ran and the hold stays for the operator (exit 65).
    HoldKept,
    /// `check-before-deregistration`: "NOT yet", or the tax service could not be asked.
    NotYet,
    /// Refused (`recheck-tip`'s "stays BLOCKED" included).
    Refused,
}

/// What a press answered.
#[derive(Debug, Clone)]
pub struct Pressed {
    /// The action changes nothing (`OperatorAction::writes_nothing`).
    pub reads: bool,
    pub said: Said,
    pub exit_code: i32,
    /// The report, as printed.
    pub report: String,
}

fn said(
    result: &Result<prro::operator_actions::ActionOutcome, prro::admin::AdminError>,
    exit_code: i32,
) -> Said {
    use prro::admin::{AdoptRegisterOutcome, CheckHeldOutcome};
    use prro::operator_actions::ActionOutcome;
    match result {
        Err(_) => Said::Refused,
        Ok(ActionOutcome::HeldChecked(CheckHeldOutcome::NothingHeld { .. })) => Said::NothingHeld,
        Ok(ActionOutcome::HeldChecked(_)) if exit_code != 0 => Said::HoldKept,
        Ok(ActionOutcome::DeregistrationChecked(_)) if exit_code != 0 => Said::NotYet,
        Ok(ActionOutcome::RegisterAdopted(
            AdoptRegisterOutcome::AlreadyInStep { z_raised: None, .. }
            | AdoptRegisterOutcome::Genesis { z_raised: None, .. },
        )) => Said::NothingToAdopt,
        // Whatever the tax service said, it was asked and the reading is on record.
        Ok(ActionOutcome::RegistrationChecked { .. }) => Said::Done,
        Ok(_) if exit_code != 0 => Said::Refused,
        Ok(_) => Said::Done,
    }
}

/// The world of one case.
pub struct Lane {
    dir: tempfile::TempDir,
    cfg: AppConfig,
    pub registers: Vec<Register>,
    pub link: Arc<LinkChannel>,
    pub clock: Arc<LaneClock>,
    gw: Option<Gw>,
    /// Starts of the gateway process (the first one included).
    pub boots: usize,
    /// Starts whose boot reconciliation returned an error (production's `prro serve` then exits).
    pub start_errors: Vec<String>,
    /// Kills that fired (in a step or inside a start).
    pub kills: usize,
    /// Starts made while the link was not up.
    pub boots_link_down: usize,
    /// Kills that fired inside a start (its reconciliation or the held loop's first pass).
    pub kills_in_a_start: usize,
    /// The registration check runs (see the module docs).
    registration: bool,
}

/// Quiet the default panic message of a kill (a kill is the lane's own, expected panic).
fn quiet_kills() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if info.payload().downcast_ref::<Killed>().is_some() {
                return;
            }
            previous(info);
        }));
    });
}

/// Run `fut`; `Err(Killed)` when the gateway's process died inside it (any other panic goes on).
pub async fn guarded<T>(fut: impl Future<Output = T>) -> Result<T, Killed> {
    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(value) => Ok(value),
        Err(payload) => {
            if payload.downcast_ref::<Killed>().is_some() {
                Err(Killed)
            } else {
                std::panic::resume_unwind(payload)
            }
        }
    }
}

impl Lane {
    /// A gateway with `registers` registers (1..=3), each ONLINE with its shift closed, offline
    /// work enabled, [`CODES`] offline codes seeded; the link up.
    pub async fn new(registers: usize) -> Lane {
        Lane::with_pool(registers, Pool::Plenty).await
    }

    /// [`Lane::new`] with the registers' offline codes as `pool` says.
    pub async fn with_pool(registers: usize, pool: Pool) -> Lane {
        Lane::configured(registers, pool, "").await
    }

    /// [`Lane::with_pool`] with `more` lines in the config's `[offline]` part.
    pub async fn configured(registers: usize, pool: Pool, more: &str) -> Lane {
        quiet_kills();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir
            .path()
            .join("link_lane.db")
            .display()
            .to_string()
            .replace('\\', "/");
        // The automatic entry probes once (production's default: three attempts 300 ms apart on
        // the wall clock; the lane's link answers at once and the same every time). The entry
        // itself is the injected check's (`with_reachability`), whatever the key says.
        let toml_text = format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
             secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
             listen = \"127.0.0.1:8447\"\n\n[offline]\n\
             auto_enter_on_unreachable = false\nauto_enter_probe_attempts = 1\n\
             auto_enter_probe_timeout_ms = 100\nauto_replenish_codes = {}\n\
             auto_replenish_min_free = {ASK_AT}\nauto_replenish_batch = {ASK_FOR}\n\
             auto_replenish_check_interval_seconds = {ROUND_SECS}\n{more}",
            pool != Pool::Plenty
        );
        std::fs::write(dir.path().join("prro.toml"), &toml_text).unwrap();
        let cfg = AppConfig::from_toml(&toml_text).unwrap();
        let registers: Vec<Register> = FNS[..registers.clamp(1, 3)]
            .iter()
            .enumerate()
            .map(|(i, fn_id)| Register {
                fn_id: fn_id.to_string(),
                cashier: format!("r{i}-cashier"),
            })
            .collect();
        let app = App::boot(cfg.clone()).await.expect("the first start");
        let mut given = Vec::new();
        for register in &registers {
            given.push(seed_register(&app, register, pool).await);
        }
        let pairs: Vec<(String, String)> = registers
            .iter()
            .map(|r| (r.fn_id.clone(), r.cashier.clone()))
            .collect();
        let link = LinkChannel::new(app.db(), &pairs);
        for (register, codes) in registers.iter().zip(&given) {
            link.begins_with_codes(&register.fn_id, codes);
        }
        let mut lane = Lane {
            dir,
            cfg,
            registers,
            link,
            clock: LaneClock::start(),
            gw: None,
            boots: 0,
            start_errors: Vec::new(),
            kills: 0,
            boots_link_down: 0,
            kills_in_a_start: 0,
            registration: false,
        };
        lane.start(app).await;
        lane
    }

    /// From now on the registration check runs, and the tax service answers it.
    pub fn ask_about_registration(&mut self) {
        self.registration = true;
        self.link.answer_about_registration();
    }

    /// The gateway process now running.
    pub fn gw(&self) -> &Gw {
        self.gw.as_ref().expect("a gateway process is running")
    }

    pub fn db(&self) -> &SqlitePool {
        self.gw().app.db()
    }

    pub fn fns(&self) -> Vec<String> {
        self.registers.iter().map(|r| r.fn_id.clone()).collect()
    }

    /// The case's folder (the database lives there).
    pub fn folder(&self) -> &std::path::Path {
        self.dir.path()
    }

    /// The supervisor's start over a booted App: the registry, the write path, the boot
    /// reconciliation, the boot inbox-reaper sweep and the held-probe loop's first pass (see the
    /// module docs). A kill inside it: the process is dropped and started again.
    async fn start(&mut self, mut app: App) {
        loop {
            self.boots += 1;
            if self.link.state() != super::link::LinkState::Up {
                self.boots_link_down += 1;
            }
            let dps: Arc<dyn DpsChannel> = self.link.clone();
            let registry = Arc::new(
                BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &Loader)
                    .await
                    .expect("the registry"),
            );
            let wp: Arc<dyn WritePathEntry> = Arc::new(
                InlineWritePath::new_with_clock(app.clone(), registry.clone(), self.clock.clone())
                    .with_reachability(Arc::new(LinkReach(self.link.clone()))),
            );
            self.link.set_phase("boot");
            let fns = self.fns();
            let link = self.link.clone();
            let registration = self.registration;
            let started = guarded(async {
                let outcome = boot_reconciliation(&app, &registry).await;
                link.close_reads().await;
                let mut held = HeldProbeLoopForTesting::default();
                let mut asks = RegistrationLoop::default();
                // A start whose reconciliation failed spawns no loop (`prro serve` exits).
                if outcome.is_ok() {
                    link.set_phase("held");
                    held.tick(&app, &registry, &fns).await;
                    link.close_reads().await;
                    if registration {
                        link.set_phase("registration");
                        asks.look(&app, &registry, &fns).await;
                        link.close_reads().await;
                    }
                }
                link.set_phase("idle");
                (outcome, held, asks)
            })
            .await;
            match started {
                Ok((outcome, held, asks)) => {
                    if let Err(e) = outcome {
                        self.start_errors.push(e);
                    }
                    self.gw = Some(Gw {
                        app,
                        wp,
                        registry,
                        held: tokio::sync::Mutex::new(held),
                        codes: tokio::sync::Mutex::new(CodesLoop::starting()),
                        asks: tokio::sync::Mutex::new(asks),
                    });
                    return;
                }
                Err(Killed) => {
                    self.kills += 1;
                    self.kills_in_a_start += 1;
                    drop((wp, registry, app));
                    app = App::boot(self.cfg.clone())
                        .await
                        .expect("a start after a kill");
                }
            }
        }
    }

    /// The process is gone (a kill, or a clean stop): drop it and start a new one.
    async fn restart(&mut self) {
        self.gw = None;
        let app = App::boot(self.cfg.clone())
            .await
            .expect("a start over the same database");
        self.start(app).await;
    }

    /// `Reboot`: a clean restart — nothing in flight, the link as it is. A kill mark armed for
    /// this step may fire inside the new process's start (which then starts again).
    pub async fn reboot(&mut self) {
        self.restart().await;
        self.link.disarm_kill();
    }

    /// Run one step's future against the running gateway; a kill inside it restarts the gateway
    /// and gives `None`. A kill mark that did not fire is cleared after the step (it arms only the
    /// next step).
    pub async fn run<T>(
        &mut self,
        step: impl for<'a> FnOnce(&'a Lane) -> LocalBoxFuture<'a, T>,
    ) -> Option<T> {
        let outcome = guarded(step(self)).await;
        self.link.disarm_kill();
        match outcome {
            Ok(value) => Some(value),
            Err(Killed) => {
                self.kills += 1;
                self.restart().await;
                None
            }
        }
    }

    /// The POS sends `body` (see [`request_body`]) for register `reg`. `None` — the gateway's
    /// process died while serving it (and was started again).
    pub async fn submit(&mut self, reg: usize, body: &str) -> Option<Answer> {
        let fn_id = self.registers[reg].fn_id.clone();
        let body = body.to_string();
        self.run(|lane| async move { submit(lane.gw(), &fn_id, &body).await }.boxed_local())
            .await
    }

    /// The wire body of `command` with key `idem` for register `reg`, by its cashier.
    pub fn body(&self, reg: usize, command: &str, idem: &str, payload: &str) -> String {
        let r = &self.registers[reg];
        request_body(&r.fn_id, &r.cashier, command, idem, payload)
    }

    /// The POS sends `command` for register `reg` with key `idem`.
    pub async fn pos(
        &mut self,
        reg: usize,
        command: &str,
        idem: &str,
        payload: &str,
    ) -> Option<Answer> {
        let body = self.body(reg, command, idem, payload);
        self.submit(reg, &body).await
    }

    /// `n` rounds of the supervisor's loops (see the module docs). `false` — the process died in
    /// one of them (and was started again; the remaining rounds are not run).
    pub async fn ticks(&mut self, n: usize) -> bool {
        for _ in 0..n {
            let fns = self.fns();
            let ran = self
                .run(|lane| async move { lane.round(&fns).await }.boxed_local())
                .await;
            if ran.is_none() {
                return false;
            }
        }
        true
    }

    /// The person presses one button: the action through the service's ONE action runner (as
    /// `prro admin …` and the admin page run it), judged
    /// by the case's clock. `None` — the gateway's process died inside it (and was started again).
    /// The runner runs an action in its own task, where the kill's panic ends only that task; the
    /// lane's kill is the whole process's death, so a kill mark that fired inside the action is
    /// raised again here. (One `OPERATOR_ACTION` Info row is written between the two, which a dead
    /// process would not write; nothing in the lane reads it.)
    pub async fn press(
        &mut self,
        action: prro::operator_actions::ActionRequest,
    ) -> Option<Pressed> {
        // A read-only action has a phase of its own: it works on a register that is over too.
        let reads = action.parse().is_ok_and(|a| a.writes_nothing());
        self.link.set_phase(match action {
            _ if reads => crate::link::READ_ONLY_ACTION,
            prro::operator_actions::ActionRequest::Deregister { .. } => crate::link::DEREGISTRATION,
            _ => "operator",
        });
        let killable = self.link.kill_armed();
        self.run(move |lane| {
            async move {
                let gw = lane.gw();
                let runner = Arc::new(
                    prro::operator_actions::ActionRunner::in_service(
                        gw.app.clone(),
                        prro::runtime::bindings::RegistryHandle::fixed(gw.registry.clone()),
                    )
                    .with_clock(lane.clock.clone()),
                );
                let name = action.command();
                let parsed = action.parse().expect("a well-formed operator action");
                let result = runner
                    .run_in_service(parsed, prro::operator_actions::Entry::ControlChannel)
                    .await;
                if killable && !lane.link.kill_armed() {
                    std::panic::panic_any(Killed);
                }
                let report = prro::operator_actions::report(name, &result);
                Pressed {
                    reads,
                    said: said(&result, report.exit_code),
                    exit_code: report.exit_code,
                    report: format!(
                        "exit {}: {}",
                        report.exit_code,
                        [report.stdout, report.stderr]
                            .concat()
                            .join("\nTRACE       ")
                    ),
                }
            }
            .boxed_local()
        })
        .await
    }

    /// One round (see the module docs): every clock moves 60 s, then the probe, the drain and the
    /// held probe, each for every register.
    async fn round(&self, fns: &[String]) {
        let step = Duration::from_secs(ROUND_SECS);
        self.clock.advance(ROUND_SECS as i64);
        let gw = self.gw();
        for fn_id in fns {
            gw.app.advance_drain_backoff_for_testing(fn_id, step).await;
        }
        let mut held = gw.held.lock().await;
        held.advance(step);
        sqlx::query(
            "UPDATE transport_trace SET started_at = datetime(started_at, ?), \
                    wire_call_started_at = datetime(wire_call_started_at, ?)",
        )
        .bind(format!("-{ROUND_SECS} seconds"))
        .bind(format!("-{ROUND_SECS} seconds"))
        .execute(gw.app.db())
        .await
        .expect("the trace's clock moves");
        self.link.time_passes(ROUND_SECS);
        sqlx::query(
            "UPDATE audit_log SET created_at = datetime(created_at, ?) \
             WHERE event_type = 'OFFLINE_CODES_REQUEST_AMBIGUOUS' \
                OR event_type LIKE 'REGISTRATION_CHECK_%'",
        )
        .bind(format!("-{ROUND_SECS} seconds"))
        .execute(gw.app.db())
        .await
        .expect("the lost codes answer's clock moves");
        crate::lane::session_end::time_passes(gw.app.db(), ROUND_SECS).await;
        self.link.set_phase("probe");
        probe_tick_for_testing(&gw.app, &gw.registry, fns).await;
        self.link.close_reads().await;
        self.codes_pass(gw, fns, step).await;
        self.link.set_phase("drain");
        drain_tick_for_testing(&gw.app, &gw.registry, fns).await;
        self.link.close_reads().await;
        self.link.set_phase("held");
        held.tick(&gw.app, &gw.registry, fns).await;
        self.link.close_reads().await;
        // The online-convergence loop (interval 60 s, no back-off: due every round) — not in the
        // design's list of a round's loops, added because production runs it: without it an online
        // document left `SENT` by a lost `lastChk` after its acceptance never reaches `ACK`.
        self.link.set_phase("convergence");
        for fn_id in fns {
            let Some(b) = gw.registry.get(fn_id) else {
                continue;
            };
            let Ok(sign) = build_fn_sign(&b.sign_ctx.session, fn_id) else {
                continue;
            };
            let view = RuntimeView {
                dps: b.dps.as_ref(),
                signing_ctx: &b.sign_ctx,
                fn_sign: &sign,
            };
            let _ = gw.app.converge_online_for_fn(fn_id, &view).await;
            self.link.close_reads().await;
        }
        if self.registration {
            self.link.set_phase("registration");
            let mut asks = gw.asks.lock().await;
            asks.ahead += step;
            asks.look(&gw.app, &gw.registry, fns).await;
            self.link.close_reads().await;
        }
        self.link.set_phase("idle");
    }

    /// The automatic request for offline codes, as the probe loop makes it after its own pass (see
    /// the module docs).
    async fn codes_pass(&self, gw: &Gw, fns: &[String], step: Duration) {
        let settings = gw.app.config().offline.auto_replenish();
        if !settings.enabled {
            return;
        }
        let mut codes = gw.codes.lock().await;
        codes.ahead += step;
        let now = std::time::Instant::now() + codes.ahead;
        if !codes.due.is_due(now) {
            return;
        }
        self.link.set_phase("codes");
        let reach = LinkReach(self.link.clone());
        for fn_id in fns {
            let Some(b) = gw.registry.get(fn_id) else {
                continue;
            };
            auto_replenish::tick_for_register(
                &gw.app,
                b.dps.as_ref(),
                &b.sign_ctx,
                Some(&reach),
                &settings,
                fn_id,
                &mut codes.memory,
                now,
            )
            .await;
            self.link.close_reads().await;
        }
        codes.due.passed(now, settings.check_every);
    }
}

/// The wire body of one POS request.
pub fn request_body(
    fn_id: &str,
    cashier: &str,
    command: &str,
    idem: &str,
    payload: &str,
) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{fn_id}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{cashier}","department":null,"return_check_number":null,"payload":{payload}}}"#
    )
}

/// One request through the real ingress core and the write path.
pub async fn submit(gw: &Gw, fn_id: &str, body: &str) -> Answer {
    let cmd: CanonicalCommand = serde_json::from_str(body).expect("a wire command");
    let resp = handle_command(
        &cmd,
        fn_id,
        DriverId::new("drv-link").unwrap(),
        Protocol::Rest,
        gw.app.db(),
        gw.app.db_secure(),
        &*gw.wp,
    )
    .await;
    match resp.body {
        IngressBody::Success(cr) => Answer {
            status: resp.http_status,
            money: Some(crate::cash_line::Answered::of(&cr)),
            code: cr.document_state,
            document_id: Some(cr.document_id),
            fiscal_id: cr.fiscal_id,
            server_fiscal_no: None,
            message: String::new(),
        },
        IngressBody::Error(er) => Answer {
            status: resp.http_status,
            code: er.error_code,
            document_id: er.document_id,
            fiscal_id: None,
            server_fiscal_no: er.server_fiscal_no,
            message: er.error_message,
            money: None,
        },
        IngressBody::XReport(_) => unreachable!("no X-report in this lane"),
    }
}

/// `GET /v1/request/<fn_id>?key=<idem>` through the real ingress router (the lane's keys need no
/// percent-encoding).
pub async fn ask_about(gw: &Gw, fn_id: &str, idem: &str) -> Answer {
    use tower::ServiceExt as _;
    let router = prro::runtime::ingress::server::router(IngressState {
        main_pool: gw.app.db().clone(),
        secure_pool: gw.app.db_secure().clone(),
        listener_fn: fn_id.to_string(),
        driver_id: DriverId::new("drv-link").unwrap(),
        protocol: Protocol::Rest,
        write_path: gw.wp.clone(),
        key_valid_to: None,
        registry: None,
    });
    let request = axum::http::Request::get(format!("/v1/request/{fn_id}?key={idem}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = router.oneshot(request).await.expect("the router answers");
    let status = resp.status().as_u16();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("the body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("a JSON answer");
    let text = |field: &str| body[field].as_str().map(str::to_string);
    // A success alone parses as one: an error's body has no document.
    let success: Option<prro::runtime::ingress::dto::CanonicalResponse> =
        serde_json::from_value(body.clone()).ok();
    Answer {
        status,
        money: success.as_ref().map(crate::cash_line::Answered::of),
        code: text("error_code")
            .or_else(|| text("document_state"))
            .unwrap_or_default(),
        document_id: text("document_id"),
        fiscal_id: text("fiscal_id"),
        server_fiscal_no: text("server_fiscal_no"),
        message: text("error_message").unwrap_or_default(),
    }
}

/// The supervisor's start, step 5c and the boot sweep (`runtime/supervisor.rs`).
async fn boot_reconciliation(app: &App, registry: &BindingsRegistry) -> Result<(), String> {
    let mut fn_signs: HashMap<String, CheckSignBlob> = HashMap::new();
    for fn_id in registry.fns() {
        if let Some(b) = registry.get(fn_id) {
            if let Ok(sign) = build_fn_sign(&b.sign_ctx.session, fn_id) {
                fn_signs.insert(fn_id.to_string(), sign);
            }
        }
    }
    let resolver = |fn_id: &str| -> Option<RuntimeView<'_>> {
        let b = registry.get(fn_id)?;
        let s = fn_signs.get(fn_id)?;
        Some(RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: s,
        })
    };
    let runtime = ReconciliationRuntime::with_resolver(resolver);
    let summary = app.reconcile_pending_with(runtime).await;
    if summary.is_ok() {
        let _ = prro::services::reconciliation::inbox_reaper::sweep_at_start(app.db()).await;
    }
    summary.map(|_| ()).map_err(|e| format!("{e:?}"))
}

/// The fixture of one register: its config (offline enabled, test mode), its one cashier, the
/// defaults, its node row (ONLINE, the shift closed) and its offline codes (`pool`), which it gives.
async fn seed_register(app: &App, register: &Register, pool: Pool) -> Vec<String> {
    let fn_id = register.fn_id.as_str();
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: fn_id.into(),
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
            operator_id: register.cashier.clone(),
            fiscal_number: fn_id.into(),
            name: "Cashier".into(),
            key_path: format!("/tmp/k-{fn_id}-{}.dat", register.cashier),
            key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
        },
    )
    .await
    .expect("seed operator");
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fn_id)
        .await
        .expect("bootstrap FN defaults");
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(fn_id)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    // The register keeps its cash across shifts (migration 052, CARRY): the lane's float stays in
    // the drawer, so no cash floor can refuse a return or a service cash-out.
    let carried = fn_id.to_string();
    prro::db::tx::with_immediate(app.db(), move |tx| {
        Box::pin(async move {
            prro::db::repositories::cash_carry_settings::upsert(
                tx,
                &carried,
                prro::db::repositories::cash_carry_settings::CashCarryMode::Carry,
                "2026-12-21T00:00:00Z",
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .expect("the register's cash mode CARRY");
    let codes: Vec<String> = (0..pool.codes())
        .map(|i| format!("LINK-{fn_id}-{i}"))
        .collect();
    if !codes.is_empty() {
        prro::admin::seed_dps_offline_codes(app.db(), fn_id, &codes)
            .await
            .expect("seed offline codes");
    }
    codes
}

// ─── reading the ledger ─────────────────────────────────────────────────────────

/// The register's mode.
pub async fn node_mode(pool: &SqlitePool, fn_id: &str) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// One document of the ledger.
#[derive(Debug, Clone)]
pub struct LedgerDoc {
    pub document_id: String,
    pub lnd: i64,
    pub doc_type: String,
    pub state: String,
    pub hash: Option<Vec<u8>>,
    pub server_fiscal_no: Option<String>,
    pub offline_code: Option<String>,
    pub superseded: bool,
}

/// Every document of the register, by `lnd`.
pub async fn ledger(pool: &SqlitePool, fn_id: &str) -> Vec<LedgerDoc> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        i64,
        String,
        String,
        Option<Vec<u8>>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT lower(hex(document_id)), lnd, doc_type, state, unsigned_xml_sha256, \
                server_fiscal_no, offline_dps_code, chain_superseded_at \
         FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(fn_id)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(
            |(document_id, lnd, doc_type, state, hash, server_fiscal_no, offline_code, sup)| {
                LedgerDoc {
                    document_id,
                    lnd,
                    doc_type,
                    state,
                    hash,
                    server_fiscal_no,
                    offline_code,
                    superseded: sup.is_some(),
                }
            },
        )
        .collect()
}

/// The ledger oracle's violations (empty = clean).
pub async fn scan(pool: &SqlitePool) -> Vec<prro::db::invariant_scan::Violation> {
    prro::db::invariant_scan::scan(pool)
        .await
        .expect("the invariant scan")
}
