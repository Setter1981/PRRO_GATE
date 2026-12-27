//! A register sent offline by a command stays offline for the command's term, though the tax
//! service answers (`offline_sync::offline_hold`), and the collector may be the one to send it
//! (`offline_sync::collector_wish`).
//!
//! Driven through the doors: the operator's action runner, the REAL write path over a stub tax
//! service, the return probe as the supervisor's loop calls it, the real drain, and the telemetry
//! runner against a local stub collector. One hand-moved clock serves them all; the probe's
//! monotonic clock is moved with it or apart from it. The ledger is scanned at the end of each.

mod admin_ui_common;
mod common;
mod operator_actions_common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use prro::admin::AdminError;
use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, Protocol};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::operator_actions::{ActionOutcome, ActionRunner, Entry, OperatorAction};
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::{FiscalError, WritePathEntry};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::backlog_drain;
use prro::services::offline_sync::collector_wish;
use prro::services::offline_sync::offline_hold::{self, Deadlines, Hold};
use prro::services::offline_sync::return_online_probe::{SkipReason, TickOutcome};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::time_budget::Clock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::telemetry::runner::Runner;
use prro::telemetry::{build, consent, queue, TelemetryHandle};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::RawSendObservation;
use prro_telemetry_contract as c;

use common::{ack, det_signing_ctx, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000023";
const CASHIER: &str = "test-cashier";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
const START: &str = "2026-07-10T12:00:00Z";
const H: u32 = 3_600;
/// Nobody listens there.
const NOWHERE: &str = "http://127.0.0.1:9";

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

// ── the register ─────────────────────────────────────────────────────────────────────────────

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

/// The clock of the wall, moved by hand; beside it the monotonic one ([`Rig::pass`]).
struct Wall(Mutex<DateTime<Utc>>, Mutex<Instant>);
impl Clock for Wall {
    fn now_utc(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
    fn monotonic(&self) -> Instant {
        *self.1.lock().unwrap()
    }
}

struct Link(AtomicBool);
#[async_trait]
impl DpsReachability for Link {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A place where the first one to come after `armed` is waited for (`asked`) and waits (`release`).
#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    asked: Notify,
    release: Notify,
}

impl Gate {
    async fn pass(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.asked.notify_one();
            self.release.notified().await;
        }
    }

    async fn reached(&self) {
        tokio::time::timeout(Duration::from_secs(20), self.asked.notified())
            .await
            .expect("the gate is reached");
    }
}

/// A tax service that always says it is there; counts how often it was asked. Its answer can be
/// made to wait.
struct Answers(AtomicUsize, Gate);
#[async_trait]
impl DpsChannel for Answers {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the return probe sends nothing")
    }
    async fn send_chk_observed(
        &self,
        _: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        unreachable!("the return probe sends nothing")
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        self.1.pass().await;
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "Петренко".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("the return probe asks statusRro only")
    }
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    app: App,
    wp: InlineWritePath,
    link: Arc<Link>,
    wall: Arc<Wall>,
    /// The probe's monotonic clock, seconds since the service's start.
    mono: AtomicU64,
    start: Instant,
    actions: Arc<ActionRunner>,
    holds: Deadlines,
    tax: Answers,
    telemetry: TelemetryHandle,
}

/// A register with a shift opened ONLINE, six offline codes, the link up. `extra` — more of the
/// config.
async fn rig_with(url: &str, extra: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forced.db").display().to_string();
    let cfg = AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{path}\"\n\
         secure_db_path = \"{path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8445\"\n\n[telemetry]\nurl = \"{url}\"\npulse_seconds = 3600\n\n\
         {extra}\n"
    ))
    .unwrap();
    let telemetry = TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), t(START));
    let app = App::boot(cfg).await.unwrap();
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
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k1.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").unwrap(),
        },
    )
    .await
    .unwrap();
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))])
            .with_last_chk_queue(vec![Ok(kvt1("DPS-SFN-OPEN"))]),
    );
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
            .await
            .unwrap(),
    );
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let start = Instant::now();
    let wall = Arc::new(Wall(Mutex::new(t(START)), Mutex::new(start)));
    let link = Arc::new(Link(AtomicBool::new(true)));
    let wp = InlineWritePath::new_with_clock(app.clone(), registry.clone(), wall.clone())
        .with_reachability(link.clone());
    let actions = Arc::new(
        ActionRunner::in_service(app.clone(), RegistryHandle::fixed(registry))
            .with_clock(wall.clone()),
    );
    let holds = app.offline_holds().clone();
    let rig = Rig {
        _dir: dir,
        app,
        wp,
        link,
        wall,
        mono: AtomicU64::new(0),
        start,
        actions,
        holds,
        tax: Answers(AtomicUsize::new(0), Gate::default()),
        telemetry,
    };
    rig.codes(6).await;
    let opened = rig.request("SHIFT_OPEN", r#"{"opening_sum_kop":0}"#).await;
    assert_eq!(opened.unwrap(), DocState::Ack, "the shift is opened online");
    rig
}

async fn rig() -> Rig {
    rig_with(NOWHERE, "").await
}

impl Rig {
    fn db(&self) -> &SqlitePool {
        self.app.db()
    }

    fn now(&self) -> DateTime<Utc> {
        self.wall.now_utc()
    }

    /// The wall clock alone (set by hand, or gone on while the service stood).
    fn wall_moves(&self, secs: i64) {
        *self.wall.0.lock().unwrap() += chrono::Duration::seconds(secs);
    }

    /// Time passes: both clocks.
    fn pass(&self, secs: u32) {
        self.wall_moves(i64::from(secs));
        self.mono.fetch_add(u64::from(secs), Ordering::SeqCst);
        *self.wall.1.lock().unwrap() += Duration::from_secs(u64::from(secs));
    }

    /// The service is started again: nothing in memory is left.
    fn restart(&mut self) {
        self.holds.forget_for_testing();
        self.start = Instant::now() + Duration::from_secs(1_000_000);
        let passed = Duration::from_secs(self.mono.load(Ordering::SeqCst));
        *self.wall.1.lock().unwrap() = self.start + passed;
    }

    async fn codes(&self, n: usize) {
        let codes: Vec<String> = (0..n).map(|i| format!("TOS-CODE-{i}")).collect();
        prro::admin::seed_dps_offline_codes(self.db(), FN, &codes)
            .await
            .unwrap();
    }

    async fn request(&self, op: &str, payload: &str) -> Result<DocState, FiscalError> {
        let request_id: [u8; 16] = *RequestId::new().as_bytes();
        let entry = NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: format!("idem-{op}-{}", uuid::Uuid::from_bytes(request_id)),
            payload_json: payload.into(),
            payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some(
                self.now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            total_sum_kop: (op == "SELL").then_some(15_000),
        };
        let InboxInsertOutcome::Created(row) = inbox::insert(self.db(), &entry).await.unwrap()
        else {
            panic!("a fresh inbox row");
        };
        self.wp.fiscalize(&row).await.map(|o| o.document_state)
    }

    /// One offline sale.
    async fn sell_offline(&self) {
        assert_eq!(
            self.request("SELL", SELL_PAYLOAD).await.unwrap(),
            DocState::OfflineLocalAck
        );
    }

    /// The code the write path refuses the next sale with.
    async fn sale_refused(&self) -> &'static str {
        match self.request("SELL", SELL_PAYLOAD).await {
            Err(FiscalError::OfflineRefused { code, .. }) => code,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    async fn go_offline(&self, entry: Entry, for_s: u32) -> Result<ActionOutcome, AdminError> {
        self.actions
            .run_in_service(
                OperatorAction::GoOffline {
                    fiscal_number: FN.into(),
                    reason: "the tax service answers wrongly".into(),
                    for_s,
                },
                entry,
            )
            .await
    }

    /// A person's go-online, the backlog of `sales` taken by the tax service: ONLINE again.
    async fn go_online_and_deliver(&self, sales: usize) {
        self.actions
            .run_in_service(
                OperatorAction::GoOnline {
                    fiscal_number: FN.into(),
                    reason: "it is well again".into(),
                },
                Entry::ControlChannel,
            )
            .await
            .unwrap();
        self.deliver(sales).await;
    }

    /// The drain of a GOING_ONLINE register: BEGIN, the sales, END.
    async fn deliver(&self, sales: usize) {
        let sfn = |i: usize| format!("DPS-DRAIN-{i}-{}", self.now().timestamp());
        let n = if sales == 0 { 0 } else { sales + 2 };
        let dps = StubDpsChannel::with_queue((0..n).map(|i| Ok(ack(&sfn(i)))).collect())
            .with_last_chk_queue((0..n).map(|i| Ok(kvt1(&sfn(i)))).collect());
        let signing_ctx = det_signing_ctx();
        let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
        let view = RuntimeView {
            dps: &dps,
            signing_ctx: &signing_ctx,
            fn_sign: &fn_sign,
        };
        // By the hand-moved clock: the session's end counts in the month's offline time.
        let ran = backlog_drain::drain_with_clock(
            &common::drain_test_guard(),
            self.db(),
            &view,
            FN,
            self.wall.as_ref(),
        )
        .await
        .expect("the drain runs for a GOING_ONLINE register");
        assert!(ran.finalized(), "{ran:?}");
        assert_eq!(self.mode().await, "ONLINE");
    }

    /// The supervisor's probe of the register.
    async fn look(&self) -> TickOutcome {
        offline_hold::probe_unless_held(
            &self.app,
            &self.holds,
            self.wall.as_ref(),
            self.start + Duration::from_secs(self.mono.load(Ordering::SeqCst)),
            self.app.config().offline.enforcement_toggles(),
            &self.tax,
            FN,
            &CheckSignBlob(vec![0xAB, 0xCD]),
        )
        .await
        .unwrap()
    }

    /// The supervisor's probe of the register: was the tax service asked?
    async fn asks(&self) -> bool {
        let before = self.tax.0.load(Ordering::SeqCst);
        let mode = self.mode().await;
        let outcome = self.look().await;
        let asked = self.tax.0.load(Ordering::SeqCst) > before;
        match outcome {
            TickOutcome::Success { .. } => {
                assert!(asked);
                assert_eq!(self.mode().await, "GOING_ONLINE");
            }
            TickOutcome::Skipped { reason, .. } => {
                assert!(!asked, "passed by BEFORE the question");
                assert_eq!(reason, SkipReason::HeldOffline);
                assert_eq!(self.mode().await, mode, "and nothing moved");
            }
            other => panic!("{other:?}"),
        }
        asked
    }

    async fn mode(&self) -> String {
        self.text("SELECT mode FROM node_state").await
    }

    /// The newest document and its state, and the state of the shift.
    async fn newest_and_shift(&self) -> String {
        self.text(
            "SELECT d.doc_type || ' ' || d.state || ', shift ' || s.state FROM fiscal_documents d \
             JOIN shifts s ON s.shift_id = d.shift_id ORDER BY d.lnd DESC LIMIT 1",
        )
        .await
    }

    async fn text(&self, sql: &str) -> String {
        sqlx::query_scalar(sql).fetch_one(self.db()).await.unwrap()
    }

    async fn sql(&self, sql: &str) {
        sqlx::query(sql).execute(self.db()).await.unwrap();
    }

    /// The hold in force.
    async fn hold(&self) -> Option<Hold> {
        let toggles = self.app.config().offline.enforcement_toggles();
        offline_hold::shown(self.db(), &self.holds, self.wall.as_ref(), toggles, FN)
            .await
            .unwrap()
    }

    /// The audit rows of `event`: `(actor, payload)`, oldest first.
    async fn rows(&self, event: &str) -> Vec<(Option<String>, serde_json::Value)> {
        sqlx::query_as::<_, (Option<String>, String)>(
            "SELECT actor, event_payload_json FROM audit_log WHERE event_type = ? \
             ORDER BY audit_id",
        )
        .bind(event)
        .fetch_all(self.db())
        .await
        .unwrap()
        .into_iter()
        .map(|(actor, payload)| (actor, serde_json::from_str(&payload).unwrap()))
        .collect()
    }

    /// Why each hold removed so far was, and by whom.
    async fn removed(&self) -> Vec<(String, Option<String>)> {
        self.rows(offline_hold::REMOVED)
            .await
            .into_iter()
            .map(|(actor, p)| (p["why"].as_str().unwrap().to_string(), actor))
            .collect()
    }

    async fn ledger_is_clean(&self) {
        assert_eq!(
            prro::db::invariant_scan::scan(self.db()).await.unwrap(),
            vec![]
        );
    }
}

fn because(why: &str) -> Vec<(String, Option<String>)> {
    vec![(why.to_string(), None)]
}

// ── the hold and the probe ───────────────────────────────────────────────────────────────────

/// The term, whole: sales go on offline, the tax service is not asked; at its end it is, and the
/// register comes back by the ordinary way.
#[tokio::test]
async fn a_held_register_is_not_asked_about_until_the_term_ends() {
    let rig = rig().await;
    let done = rig.go_offline(Entry::ControlChannel, 2 * H).await.unwrap();
    let ActionOutcome::WentOffline(done) = done else {
        panic!("{done:?}");
    };
    assert_eq!(
        (done.hold_until, done.hold_for_s, done.hold_replaced),
        (Some(t("2026-07-10T14:00:00Z")), 2 * H, false)
    );
    let went = rig.rows("ADMIN_GO_OFFLINE").await;
    assert_eq!(went[0].1["hold_for_s"], 2 * H);
    let hold = rig.hold().await.unwrap();
    assert_eq!((hold.by.as_str(), hold.for_s), ("cli", 2 * H));

    assert!(!rig.asks().await);
    rig.sell_offline().await;
    rig.pass(2 * H - 1);
    assert!(!rig.asks().await, "one second left");
    rig.sell_offline().await;
    assert_eq!(rig.removed().await, []);
    rig.pass(1);
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await, because("TERM_ENDED"));
    assert_eq!(rig.hold().await, None);
    rig.deliver(2).await;
    rig.ledger_is_clean().await;
}

/// An outage the gateway found itself has no term: the probe asks at its next look.
#[tokio::test]
async fn an_automatic_offline_is_not_held() {
    let rig = rig().await;
    rig.link.0.store(false, Ordering::SeqCst);
    rig.sell_offline().await;
    assert_eq!(rig.mode().await, "OFFLINE");
    assert_eq!(rig.hold().await, None);
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await, []);
    rig.deliver(1).await;
    rig.ledger_is_clean().await;
}

/// The end is kept by the wall clock and counted by the monotonic one: a restart takes what is
/// left, never more than the term; a clock moved while the service runs changes nothing.
#[tokio::test]
async fn a_restart_counts_the_remainder_and_no_clock_prolongs_it() {
    let mut rig = rig().await;
    rig.go_offline(Entry::AdminPage, H).await.unwrap();
    assert!(!rig.asks().await);
    // Running: the wall clock is set a day back, then two hours ahead.
    rig.wall_moves(-24 * 3_600);
    rig.pass(600);
    assert!(!rig.asks().await);
    rig.wall_moves(26 * 3_600);
    assert!(!rig.asks().await, "3 000 s of it are left");
    rig.wall_moves(-2 * 3_600);

    // Stood for ten minutes, and started: 2 400 s are left.
    rig.wall_moves(600);
    rig.restart();
    assert!(!rig.asks().await);
    rig.pass(2_399);
    assert!(!rig.asks().await);

    // Started again with the clock a day behind: the row's end is a day and a second away, but
    // no more than the term is taken.
    rig.wall_moves(-24 * 3_600);
    rig.restart();
    assert!(!rig.asks().await);
    rig.pass(H - 1);
    assert!(!rig.asks().await);
    rig.pass(1);
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await, because("TERM_ENDED"));
    rig.deliver(0).await;
    rig.ledger_is_clean().await;
}

/// The term ended while the service stood: the first look asks.
#[tokio::test]
async fn a_term_that_ended_while_the_service_stood_is_over_at_the_start() {
    let mut rig = rig().await;
    rig.go_offline(Entry::AdminPage, H).await.unwrap();
    rig.wall_moves(i64::from(H));
    rig.restart();
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await, because("TERM_ENDED"));
    rig.ledger_is_clean().await;
}

/// The session's 36 hours: where the write path refuses the sale, the hold ends — by the same
/// code; with the limit lifted neither happens.
#[tokio::test]
async fn the_hold_ends_where_the_session_limit_stops_the_sales() {
    let past = "UPDATE offline_sessions SET opened_at = '2026-07-08T23:59:59Z'";
    let held = rig().await;
    held.go_offline(Entry::AdminPage, 100 * H).await.unwrap();
    held.sell_offline().await;
    held.sql("UPDATE offline_sessions SET opened_at = '2026-07-09T00:00:01Z'")
        .await;
    assert!(!held.asks().await, "a second before 36 h");
    held.sql(past).await;
    let code = held.sale_refused().await;
    assert_eq!(code, "OFFLINE_SESSION_LIMIT_EXCEEDED");
    assert!(held.asks().await);
    assert_eq!(held.removed().await, because(code));
    held.deliver(1).await;
    held.ledger_is_clean().await;

    let lifted = rig_with(NOWHERE, "[offline]\nemergency_regime = true").await;
    lifted.go_offline(Entry::AdminPage, 100 * H).await.unwrap();
    lifted.sql(past).await;
    lifted.sell_offline().await;
    assert!(
        !lifted.asks().await,
        "the sales go on, and so does the hold"
    );
    lifted.ledger_is_clean().await;
}

/// The month's 168 hours.
#[tokio::test]
async fn the_hold_ends_where_the_month_limit_stops_the_sales() {
    let rig = rig().await;
    // 167 h 50 min of the month are spent, up to this moment: a gap with no receipt registered
    // online would count as well.
    rig.sql(&format!(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, \
         closed_at) VALUES (randomblob(16), '{FN}', 'CLOSED', '2026-07-03T12:10:00Z', '{START}')"
    ))
    .await;
    rig.go_offline(Entry::AdminPage, 100 * H).await.unwrap();
    rig.sell_offline().await;
    rig.pass(300);
    assert!(!rig.asks().await);
    rig.pass(301);
    let code = rig.sale_refused().await;
    assert_eq!(code, "OFFLINE_MONTH_LIMIT_EXCEEDED");
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await, because(code));
    rig.deliver(1).await;
    rig.ledger_is_clean().await;
}

/// The codes: six, one for the session's BEGIN, one kept for the shift's Z and one for the BEGIN
/// of a next session (bd `PRRO_GATE-03el`) — three sales.
#[tokio::test]
async fn the_hold_ends_when_the_codes_run_out() {
    let rig = rig().await;
    rig.go_offline(Entry::AdminPage, 100 * H).await.unwrap();
    for _ in 0..2 {
        rig.sell_offline().await;
    }
    assert!(!rig.asks().await, "one more sale can be issued");
    rig.sell_offline().await;
    let code = rig.sale_refused().await;
    assert_eq!(code, "OFFLINE_CODE_RESERVE_HELD");
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await, because(code));
    rig.deliver(3).await;
    rig.ledger_is_clean().await;
}

/// The shift's 24 hours stop the sales, but going back online would not bring them back: the hold
/// stands.
#[tokio::test]
async fn the_shifts_24_hours_do_not_end_the_hold() {
    let rig = rig().await;
    rig.go_offline(Entry::AdminPage, 100 * H).await.unwrap();
    rig.pass(25 * H);
    assert_eq!(rig.sale_refused().await, "SHIFT_DURATION_LIMIT_EXCEEDED");
    assert!(!rig.asks().await);
    assert_eq!(rig.removed().await, []);
    rig.ledger_is_clean().await;
}

/// A term given in place of a standing one counts from its own command, in the same run of the
/// service that already counted the first: neither the longer nor the shorter keeps the old end.
#[tokio::test]
async fn a_replaced_term_counts_from_its_own_command() {
    let rig = rig().await;
    rig.go_offline(Entry::AdminPage, H).await.unwrap();
    assert!(!rig.asks().await, "the first term is being counted");
    rig.go_offline(Entry::AdminPage, 3 * H).await.unwrap();
    rig.pass(H);
    assert!(!rig.asks().await, "the first term's end is no end now");
    rig.go_offline(Entry::AdminPage, 60).await.unwrap();
    rig.pass(59);
    assert!(!rig.asks().await);
    rig.pass(1);
    assert!(rig.asks().await, "a minute, not the three hours");
    assert_eq!(rig.removed().await, because("TERM_ENDED"));
    rig.deliver(0).await;
    rig.ledger_is_clean().await;
}

/// On a register held already, a go-offline without a term or without a reason is refused as on
/// any register that is not online, and the standing term stays.
#[tokio::test]
async fn a_standing_term_is_replaced_only_by_a_term_with_a_reason() {
    let rig = rig().await;
    rig.go_offline(Entry::AdminPage, H).await.unwrap();
    let standing = rig.hold().await.unwrap();
    rig.pass(60);

    let no_term = rig.go_offline(Entry::AdminPage, 0).await;
    assert!(
        matches!(&no_term, Err(AdminError::NotInExpectedMode { observed_mode, .. }) if observed_mode == "OFFLINE"),
        "{no_term:?}"
    );
    let no_reason = rig
        .actions
        .run_in_service(
            OperatorAction::GoOffline {
                fiscal_number: FN.into(),
                reason: "  ".into(),
                for_s: 2 * H,
            },
            Entry::AdminPage,
        )
        .await;
    assert!(
        matches!(no_reason, Err(AdminError::EmptyReason)),
        "{no_reason:?}"
    );

    assert_eq!(rig.hold().await, Some(standing));
    assert_eq!(rig.rows(offline_hold::REPLACED).await, []);
    rig.ledger_is_clean().await;
}

/// A person's go-online ends it. A row of a session that is over — left behind by whatever —
/// holds no later one.
#[tokio::test]
async fn a_hold_is_of_its_own_session_only() {
    let rig = rig().await;
    rig.go_offline(Entry::AdminPage, 100 * H).await.unwrap();
    rig.sell_offline().await;
    let row = rig
        .text("SELECT value FROM gateway_meta WHERE key LIKE 'offline.hold.%'")
        .await;
    rig.go_online_and_deliver(1).await;
    assert_eq!(
        rig.removed().await,
        [("GO_ONLINE".to_string(), Some("cli".to_string()))]
    );
    assert_eq!(rig.hold().await, None);

    rig.sql(&format!(
        "INSERT INTO gateway_meta (key, value) VALUES ('{}', '{row}')",
        offline_hold::key(FN)
    ))
    .await;
    rig.pass(60);
    rig.link.0.store(false, Ordering::SeqCst);
    rig.sell_offline().await;
    assert_eq!(rig.hold().await, None, "nor is it shown");
    assert!(rig.asks().await);
    assert_eq!(rig.removed().await[1..], because("SESSION_OVER"));
    rig.deliver(1).await;
    rig.ledger_is_clean().await;
}

// ── the probe beside a sale in progress ──────────────────────────────────────────────────────

/// Signs as the register does; the gate's one signature waits.
struct Paused {
    inner: Arc<dyn CryptoProvider>,
    gate: Arc<Gate>,
}

#[async_trait]
impl CryptoProvider for Paused {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        self.gate.pass().await;
        self.inner.sign_cms_detached(request).await
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("nothing is verified here")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("nothing is unwrapped here")
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("no certificate is fetched here")
    }
}

struct PausedLoader(Arc<Gate>);
#[async_trait]
impl OperatorKeyLoader for PausedLoader {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = FixtureLoader.load(operator_id, key_path, password).await?;
        ctx.provider = Arc::new(Paused {
            inner: ctx.provider,
            gate: self.0.clone(),
        });
        Ok(ctx)
    }
}

/// The link is back while an offline sale is being signed: the sale is issued offline whatever the
/// probe does — passes the register by, or waits for the sale and moves the register then.
#[tokio::test]
async fn the_return_probe_does_not_refuse_an_offline_sale_in_progress() {
    let (rig, seen) = probed_while_signed("SELL", SELL_PAYLOAD).await;
    assert_eq!(rig.newest_and_shift().await, OFFLINE_SALE, "{seen}");
    rig.ledger_is_clean().await;
}

/// The same with the shift's Z: it is issued offline, and the shift waits for its delivery.
#[tokio::test]
async fn the_return_probe_does_not_refuse_an_offline_z_in_progress() {
    let (rig, seen) = probed_while_signed("Z_REPORT", "{}").await;
    assert_eq!(rig.newest_and_shift().await, OFFLINE_Z, "{seen}");
    rig.ledger_is_clean().await;
}

/// The probe has its answer and waits for the sale; the sale is issued offline, and the same look
/// then moves the register, whose backlog — that sale too — is delivered.
#[tokio::test]
async fn the_return_probe_waits_for_the_sale_and_moves_the_register_then() {
    let (rig, seen) = probed_while_signed("SELL", SELL_PAYLOAD).await;
    assert_eq!(rig.newest_and_shift().await, OFFLINE_SALE, "{seen}");
    assert_eq!(rig.mode().await, "GOING_ONLINE", "{seen}");
    assert_eq!(rig.rows(PROBE_MOVED).await.len(), 1, "{seen}");
    rig.deliver(2).await;
    rig.ledger_is_clean().await;
}

/// While the tax service is asked, a person brings the register back online and sends it offline
/// again, for an hour: the answer moves nothing, and the hour stands.
#[tokio::test]
async fn a_hold_written_while_the_tax_service_is_asked_stops_the_move() {
    let rig = rig().await;
    rig.link.0.store(false, Ordering::SeqCst);
    rig.sell_offline().await; // offline by itself: no hold, so the tax service is asked
    rig.tax.1.armed.store(true, Ordering::SeqCst);
    let (looked, ()) = tokio::join!(rig.look(), async {
        rig.tax.1.reached().await;
        rig.go_online_and_deliver(1).await;
        rig.go_offline(Entry::AdminPage, H).await.unwrap();
        rig.tax.1.release.notify_one();
    });
    assert_eq!(
        looked,
        TickOutcome::Skipped {
            fiscal_number: FN.into(),
            reason: SkipReason::HeldOffline,
        }
    );
    assert_eq!(rig.mode().await, "OFFLINE");
    assert_eq!(rig.hold().await.map(|h| h.by), Some("admin_ui".into()));
    assert_eq!(rig.rows(PROBE_MOVED).await, []);
    assert_eq!(rig.rows("RETURN_ONLINE_PROBE_FAILED").await, []);
    rig.ledger_is_clean().await;
}

const PROBE_MOVED: &str = "RETURN_ONLINE_PROBE_SUCCESS";
const OFFLINE_SALE: &str = "SELL OFFLINE_LOCAL_ACK, shift OPENED";
const OFFLINE_Z: &str = "Z_REPORT OFFLINE_LOCAL_ACK, shift CLOSING_LOCAL_PENDING_DRAIN";

/// A register selling offline; the probe looks at it while its next document `op` is being signed
/// (minted, not yet committed offline; the request holds the register's write lease). The second
/// value — what the request and the probe came to, in words.
async fn probed_while_signed(op: &str, payload: &str) -> (Rig, String) {
    let mut rig = rig().await;
    rig.link.0.store(false, Ordering::SeqCst);
    rig.sell_offline().await; // the session's BEGIN and a first sale
    assert_eq!(rig.mode().await, "OFFLINE", "fixture");

    let gate = Arc::new(Gate::default());
    let registry = BindingsRegistry::build_from_db(
        rig.app.db_secure(),
        rig.app.db(),
        Arc::new(StubDpsChannel::with_queue(vec![])),
        &PausedLoader(gate.clone()),
    )
    .await
    .unwrap();
    rig.wp = InlineWritePath::new_with_clock(rig.app.clone(), Arc::new(registry), rig.wall.clone())
        .with_reachability(rig.link.clone());

    gate.armed.store(true, Ordering::SeqCst);
    let (request, looked) = tokio::join!(rig.request(op, payload), async {
        gate.reached().await; // a signature is asked for
        let resting = rig.newest_and_shift().await;
        assert!(resting.starts_with(&format!("{op} PREPARED")), "{resting}");
        let mut look = Box::pin(rig.look());
        // A probe that waits for the document is not waited for: the document goes on.
        let early = tokio::time::timeout(Duration::from_secs(3), &mut look).await;
        gate.release.notify_one();
        match early {
            Ok(done) => done,
            Err(_) => look.await,
        }
    });
    let mode = rig.mode().await;
    let seen = format!("the request: {request:?}; the probe: {looked:?}; the register: {mode}");
    (rig, seen)
}

// ── the collector's wishes ───────────────────────────────────────────────────────────────────

/// A local collector that answers every request with what it wishes.
#[derive(Clone)]
struct Collector {
    url: String,
    answer: Arc<Mutex<String>>,
}

impl Collector {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let me = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            answer: Arc::default(),
        };
        me.wishes(vec![], vec![]);
        let s = me.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let s = s.clone();
                tokio::spawn(async move {
                    let (mut buf, mut tmp) = (Vec::new(), [0u8; 8192]);
                    // The whole request, before the answer: the head, then its declared body.
                    let mut want = None;
                    while want.is_none_or(|w| buf.len() < w) {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if want.is_none() {
                            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
                                let len: usize = head
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .map_or(0, |v| v.trim().parse().unwrap());
                                want = Some(i + 4 + len);
                            }
                        }
                    }
                    let answer = s.answer.lock().unwrap().clone();
                    let resp = format!(
                        "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        me
    }

    /// From now on it wishes these: `(fiscal number, seconds, the wish's id)`, `(fiscal number,
    /// the wish's id)`.
    fn wishes(&self, offline: Vec<(&str, u32, &str)>, back: Vec<(&str, &str)>) {
        let advice = c::Advice {
            forced_offline: offline
                .into_iter()
                .map(|(fiscal_number, for_s, wish)| c::ForcedOffline {
                    fiscal_number: fiscal_number.into(),
                    for_s,
                    wish: wish.into(),
                })
                .collect(),
            return_online: back
                .into_iter()
                .map(|(fiscal_number, wish)| c::ReturnOnline {
                    fiscal_number: fiscal_number.into(),
                    wish: wish.into(),
                })
                .collect(),
            ..c::Advice::default()
        };
        *self.answer.lock().unwrap() = serde_json::to_string(&advice).unwrap();
    }
}

/// A register whose service reports to a collector.
struct Reporting {
    rig: Rig,
    collector: Collector,
    runner: Runner,
}

impl std::ops::Deref for Reporting {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Reporting {
    async fn new(extra: &str) -> Self {
        let collector = Collector::new().await;
        let rig = rig_with(&collector.url, extra).await;
        consent::set_level(rig.db(), 1, true, &rig.telemetry.queue_dir, "test")
            .await
            .unwrap();
        let runner =
            Runner::new(rig.db().clone(), rig.telemetry.clone()).with_actions(rig.actions.clone());
        let mut me = Self {
            rig,
            collector,
            runner,
        };
        assert!(me.tick().await, "the first report");
        me
    }

    /// One look of the telemetry loop: was a report made?
    async fn tick(&mut self) -> bool {
        let now = self.rig.now();
        self.runner.tick_at(now).await.unwrap().queued
    }

    /// A quarter of an hour later: a report, and what its answer brings.
    async fn answered(&mut self) {
        self.rig.pass(900);
        assert!(self.tick().await, "a report every quarter of an hour");
    }

    /// The report half a minute after something came of a wish.
    async fn report_soon(&mut self) -> c::Report {
        self.rig.pass(30);
        assert!(self.tick().await, "what came of it is said at once");
        self.said()
    }

    /// The newest report.
    fn said(&self) -> c::Report {
        let dir = &self.rig.telemetry.queue_dir;
        assert!(queue::list(dir).is_empty(), "the collector takes them all");
        serde_json::from_slice(&queue::last_sent(dir).unwrap()).unwrap()
    }

    /// What the newest report says of the last wish: its id, and what came of it.
    fn outcome(&self) -> (String, String) {
        let said = self.said().offline_wishes;
        assert_eq!(said.len(), 1, "{said:?}");
        (said[0].wish.clone(), said[0].code.clone())
    }

    /// The refusals recorded: their codes.
    async fn refusals(&self) -> Vec<String> {
        self.rig
            .rows("COLLECTOR_OFFLINE_WISH_REFUSED")
            .await
            .into_iter()
            .map(|(actor, p)| {
                assert_eq!(actor.as_deref(), Some("collector"));
                p["code"].as_str().unwrap().to_string()
            })
            .collect()
    }
}

/// What came of the collector's wish (`c::ForcedOffline` / `c::ReturnOnline`), given to the runner
/// straight: its code.
async fn wished(rig: &Rig, away: bool, wish: &str) -> String {
    let (fiscal_number, wish) = (FN.to_string(), wish.to_string());
    let mut advice = c::Advice::default();
    if away {
        advice.forced_offline.push(c::ForcedOffline {
            fiscal_number,
            for_s: H,
            wish,
        });
    } else {
        advice.return_online.push(c::ReturnOnline {
            fiscal_number,
            wish,
        });
    }
    assert!(collector_wish::answer(&rig.actions, &advice, rig.now()).await);
    let mut said = collector_wish::for_report(rig.db()).await.unwrap();
    assert_eq!(said.len(), 1, "{said:?}");
    said.remove(0).code
}

/// Everybody who asks whether a person's hold stands is answered as the return probe is — the
/// admin page, the report, the collector's go-offline and its "return" — with the PC's clock left
/// alone, set forward past the term and set a day back, before anybody has looked at the hold;
/// while the term runs and once it is over.
#[tokio::test]
async fn everybody_is_told_of_a_hold_what_the_probe_is_told_whatever_the_pcs_clock() {
    for moved in [0, 3 * i64::from(H), -24 * i64::from(H)] {
        for ended in [false, true] {
            let rig = rig().await;
            rig.go_offline(Entry::AdminPage, 2 * H).await.unwrap();
            if ended {
                rig.pass(2 * H);
            }
            rig.wall_moves(moved);

            let admin = prro::admin_ui::AdminUiState::with_clock(
                rig.db().clone(),
                rig.app.db_secure().clone(),
                None,
                admin_ui_common::BOUND.parse().unwrap(),
                Arc::new(prro::services::time_budget::SystemClock),
                10,
            )
            .with_actions(rig.actions.clone());
            let router = prro::admin_ui::router(admin);
            let (cookie, _) = operator_actions_common::sign_in(&router).await;
            let page = admin_ui_common::get(
                &format!("/kasa/{FN}/obsluhovuvannia"),
                Some(cookie.as_str()),
            );
            let page = admin_ui_common::send(&router, page).await;
            assert_eq!(page.status.as_u16(), 200, "{}", page.body);

            let report = build::build_in_loop(
                rig.db(),
                build::Inputs {
                    handle: &rig.telemetry,
                    level: 1,
                    now: rig.now(),
                    refusals_before: &BTreeMap::new(),
                    clock: None,
                },
                None,
                None,
                Some(rig.actions.as_ref()),
            )
            .await
            .unwrap()
            .report;
            let away = wished(&rig, true, "w1").await;
            let back = wished(&rig, false, "w2").await;

            let answers = (
                page.body.contains("Офлайн за командою до"),
                report.offline_sessions[0].held_by.as_deref(),
                away.as_str(),
                back.as_str(),
                rig.asks().await,
            );
            let expected = if ended {
                (false, None, "MODE_OFFLINE", "DONE", true)
            } else {
                let refused = "HELD_BY_A_PERSON";
                (true, Some("admin_ui"), refused, refused, false)
            };
            assert_eq!(
                answers, expected,
                "(page, report, collector's go-offline, its return, is the tax service asked); \
                 clock moved by {moved} s, term over: {ended}"
            );
            let removed = if ended { because("TERM_ENDED") } else { vec![] };
            assert_eq!(rig.removed().await, removed, "moved {moved}, over {ended}");
            rig.ledger_is_clean().await;
        }
    }
}

fn said(wish: &str, code: &str) -> (String, String) {
    (wish.to_string(), code.to_string())
}

/// Sent offline by the collector: held, by its name, in the audit and in the report; carried out
/// once, however often the answer repeats it.
#[tokio::test]
async fn the_collector_sends_a_register_offline_once() {
    let mut r = Reporting::new("").await;
    r.collector.wishes(vec![(FN, 2 * H, "w1")], vec![]);
    r.answered().await;
    assert_eq!(r.mode().await, "OFFLINE");
    let hold = r.hold().await.unwrap();
    assert_eq!((hold.by.as_str(), hold.for_s), ("collector", 2 * H));
    let went = r.rows("ADMIN_GO_OFFLINE").await;
    assert_eq!(went[0].0.as_deref(), Some("collector"));
    assert_eq!(went[0].1["hold_for_s"], 2 * H);
    let calls = r.rows("OPERATOR_ACTION").await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1["via"], "collector");
    assert_eq!(calls[0].1["command"], "go-offline");

    let report = r.report_soon().await;
    assert_eq!(r.outcome(), said("w1", "DONE"));
    let session = &report.offline_sessions[0];
    assert_eq!(session.went_offline_by.as_deref(), Some("collector"));
    assert_eq!(session.held_by.as_deref(), Some("collector"));
    assert_eq!(
        session.held_until.as_deref().map(t),
        Some(t("2026-07-10T14:15:00Z"))
    );
    assert!(!r.asks().await);
    r.sell_offline().await;

    // A person brings the register back; the same wish, still repeated, is not done again.
    r.go_online_and_deliver(1).await;
    r.answered().await;
    assert_eq!(r.mode().await, "ONLINE");
    assert_eq!(r.said().offline_sessions[0].held_until, None);
    // Another wish is another matter.
    r.collector.wishes(vec![(FN, 60, "w2")], vec![]);
    r.answered().await;
    assert_eq!(r.refusals().await, [""; 0]);
    assert_eq!(r.mode().await, "OFFLINE");
    assert_eq!(r.rows("OPERATOR_ACTION").await.len(), 3);
    r.ledger_is_clean().await;
}

/// Told to wait for the collector's admission, the gateway does not look at a wish beside that
/// answer, nor at one in any answer to its card: the register stays online and nothing is
/// refused. The same wish in the ordinary answer to a pulse is carried out.
#[tokio::test]
async fn a_wish_beside_an_answer_about_admission_is_not_carried_out() {
    let mut r = Reporting::new("").await;
    r.collector.wishes(vec![(FN, 2 * H, "w1")], vec![]);
    let ordinary = r.collector.answer.lock().unwrap().clone();
    *r.collector.answer.lock().unwrap() = ordinary.replacen('{', r#"{"admission":"waiting","#, 1);
    r.answered().await; // a report
    r.answered().await; // a card
    *r.collector.answer.lock().unwrap() = ordinary;
    r.answered().await; // a card
    assert_eq!(r.mode().await, "ONLINE");
    assert_eq!(r.hold().await, None);
    assert_eq!(r.rows("OPERATOR_ACTION").await.len(), 0);
    assert_eq!(r.refusals().await, [""; 0]);

    r.answered().await; // an hour after the first: a pulse
    assert_eq!(r.mode().await, "OFFLINE");
    assert_eq!(r.hold().await.unwrap().by, "collector");
}

/// "Return" takes the hold away and does no more: the register comes back when the tax service
/// answers the probe.
#[tokio::test]
async fn the_collectors_return_only_lets_the_probe_ask() {
    let mut r = Reporting::new("").await;
    r.collector.wishes(vec![(FN, 100 * H, "w1")], vec![]);
    r.answered().await;
    assert!(!r.asks().await);
    r.collector.wishes(vec![], vec![(FN, "w2")]);
    r.report_soon().await;
    assert_eq!(r.hold().await, None);
    assert_eq!(
        r.removed().await,
        [("RETURN_WISHED".to_string(), Some("collector".to_string()))]
    );
    assert_eq!(r.mode().await, "OFFLINE", "the wish itself moves nothing");
    assert_eq!(r.rows("ADMIN_GO_ONLINE").await.len(), 0);
    r.report_soon().await;
    assert_eq!(r.outcome(), said("w2", "DONE"));
    assert!(r.asks().await);
    r.deliver(0).await;
    r.ledger_is_clean().await;
}

/// Each refusal: nothing changed, recorded once though the wish is repeated, and said in the
/// reports.
#[tokio::test]
async fn a_refused_wish_changes_nothing_and_is_recorded_once() {
    const FORBIDDEN: &str = "[offline]\ncollector_may_force = false";
    const OTHER: &str = "4000000099";
    for (extra, sql, register, code) in [
        (FORBIDDEN, "", FN, "NOT_ALLOWED"),
        ("", "", OTHER, "UNKNOWN_REGISTER"),
        (
            "",
            "UPDATE fiscal_number_config SET offline_enabled = 0",
            FN,
            "OFFLINE_DISABLED",
        ),
        ("", "DELETE FROM offline_codes", FN, "NO_OFFLINE_CODES"),
    ] {
        let mut r = Reporting::new(extra).await;
        if !sql.is_empty() {
            r.sql(sql).await;
        }
        r.collector.wishes(vec![(register, H, "w1")], vec![]);
        r.answered().await;
        r.report_soon().await;
        assert_eq!(r.outcome(), said("w1", code), "{code}");
        r.answered().await;
        assert_eq!(r.refusals().await, [code]);
        assert_eq!(r.mode().await, "ONLINE", "{code}");
        assert_eq!(r.rows("OPERATOR_ACTION").await.len(), 0, "{code}");
        assert_eq!(
            r.text("SELECT CAST(COUNT(*) AS TEXT) FROM offline_sessions")
                .await,
            "0",
            "{code}"
        );
        if code == "OFFLINE_DISABLED" {
            // The register's switch is the collector's bound, not the person's.
            r.go_offline(Entry::AdminPage, H).await.unwrap();
        }
        if code == "NO_OFFLINE_CODES" {
            // What stood in the way is gone: the same wish, repeated, is carried out.
            r.codes(8).await;
            r.answered().await;
            r.report_soon().await;
            assert_eq!(r.outcome(), said("w1", "DONE"));
            assert_eq!(r.mode().await, "OFFLINE");
        }
        r.ledger_is_clean().await;
    }
}

/// What only the go-offline itself can refuse has a code of its own in the report too: the month's
/// limit, a register in another mode, a delivery in flight.
#[tokio::test]
async fn a_go_offline_refused_by_its_own_checks_is_said_by_its_code() {
    // A document on its way: reserved, not called yet (a fixture, not a ledger a sale leaves).
    let on_its_way = format!(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
         state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
         payload_sha256_canonical) VALUES (zeroblob(16), randomblob(16), '{FN}', 99, 'SELL', \
         'SENDING', 'b', 't', 'ONLINE', '{START}', '{{}}', zeroblob(32)); \
         INSERT INTO delivery_reservation (reservation_id, document_id, fiscal_number, attempt_no, \
         dps_protocol_id, protocol_contract_version, envelope_hash) \
         VALUES (randomblob(16), zeroblob(16), '{FN}', 1, 'FSCO_ZZD', 1, zeroblob(32))"
    );
    let month_spent = format!(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, \
         closed_at) VALUES (randomblob(16), '{FN}', 'CLOSED', '2026-07-03T11:00:00Z', '{START}')"
    );
    for (sql, code, mode) in [
        (month_spent.as_str(), "MONTH_LIMIT_REACHED", "ONLINE"),
        (
            "UPDATE node_state SET mode = 'STOP_MODE'",
            "MODE_STOP_MODE",
            "STOP_MODE",
        ),
        (on_its_way.as_str(), "DELIVERY_IN_FLIGHT", "ONLINE"),
    ] {
        let mut r = Reporting::new("").await;
        r.sql(sql).await;
        r.collector.wishes(vec![(FN, H, "w1")], vec![]);
        r.answered().await;
        r.report_soon().await;
        assert_eq!(r.outcome(), said("w1", code));
        assert_eq!(r.refusals().await, [code]);
        assert_eq!(r.mode().await, mode, "{code}");
        assert_eq!(r.hold().await, None, "{code}");
    }
}

/// A register taken off the registration is not sent offline either, and the report says so by that
/// name: nothing changed, the register as it was.
#[tokio::test]
async fn a_deregistered_register_refuses_the_wish_by_its_name() {
    let mut r = Reporting::new("").await;
    r.sql("UPDATE node_state SET mode = 'DEREGISTERED'").await;
    r.collector.wishes(vec![(FN, H, "w1")], vec![]);
    r.answered().await;
    r.report_soon().await;
    assert_eq!(r.outcome(), said("w1", "REGISTER_DEREGISTERED"));
    assert_eq!(r.refusals().await, ["REGISTER_DEREGISTERED"]);
    assert_eq!(r.mode().await, "DEREGISTERED");
    assert_eq!(r.hold().await, None);
    let sessions = "SELECT CAST(COUNT(*) AS TEXT) FROM offline_sessions";
    assert_eq!(r.text(sessions).await, "0");
}

/// A wish that cannot be read — no such number, no id, a term already over — is passed over
/// without a word, and does not stand in the way of a good one for the same register.
#[tokio::test]
async fn a_wish_that_cannot_be_read_is_passed_over() {
    let long_number = "4".repeat(21);
    let long_wish = "w".repeat(65);
    let mut r = Reporting::new("").await;
    let unreadable = vec![
        ("40000000AB", H, "b1"),
        ("", H, "b2"),
        (long_number.as_str(), H, "b3"),
        (FN, H, ""),
        (FN, H, long_wish.as_str()),
        (FN, 0, "b4"),
    ];
    r.collector.wishes(unreadable.clone(), vec![]);
    r.answered().await;
    r.answered().await;
    assert_eq!(r.said().offline_wishes.len(), 0, "{:?}", r.said());
    assert_eq!(r.refusals().await, [""; 0]);
    assert_eq!(r.mode().await, "ONLINE");

    let with_a_good_one = [unreadable, vec![(FN, H, "w1")]].concat();
    r.collector.wishes(with_a_good_one, vec![]);
    r.answered().await;
    r.report_soon().await;
    assert_eq!(r.outcome(), said("w1", "DONE"));
    assert_eq!(r.mode().await, "OFFLINE");
    r.ledger_is_clean().await;
}

/// One wish a register: a return beside a go-offline wins, and the go-offline is not carried out.
#[tokio::test]
async fn a_return_beside_a_go_offline_wins() {
    let mut r = Reporting::new("").await;
    r.collector
        .wishes(vec![(FN, H, "away")], vec![(FN, "back")]);
    r.answered().await;
    assert_eq!(r.mode().await, "ONLINE");
    r.report_soon().await;
    assert_eq!(r.outcome(), said("back", "DONE"));
    assert_eq!(r.rows("ADMIN_GO_OFFLINE").await.len(), 0);
    r.ledger_is_clean().await;
}

/// The config's switch stops a return too, and a standing hold runs out by itself.
#[tokio::test]
async fn with_the_collector_forbidden_a_return_is_refused_too() {
    let mut r = Reporting::new("[offline]\ncollector_may_force = false").await;
    r.go_offline(Entry::AdminPage, H).await.unwrap();
    r.collector.wishes(vec![], vec![(FN, "w1")]);
    r.answered().await;
    r.report_soon().await;
    assert_eq!(r.outcome(), said("w1", "NOT_ALLOWED"));
    assert!(!r.asks().await);
    r.ledger_is_clean().await;
}

/// The person at the PC wins: their term replaces the collector's, and the collector neither
/// replaces nor ends it.
#[tokio::test]
async fn a_persons_term_replaces_the_collectors_and_stands() {
    let mut r = Reporting::new("").await;
    r.collector.wishes(vec![(FN, 2 * H, "w1")], vec![]);
    r.answered().await;
    // The collector's own newer wish takes the older one's place …
    r.collector.wishes(vec![(FN, 3 * H, "w2")], vec![]);
    r.report_soon().await;
    let hold = r.hold().await.unwrap();
    assert_eq!((hold.by.as_str(), hold.for_s), ("collector", 3 * H));

    // … and a person's takes the collector's.
    let done = r.go_offline(Entry::AdminPage, 10 * H).await.unwrap();
    assert!(
        matches!(&done, ActionOutcome::WentOffline(o) if o.hold_replaced && o.hold_for_s == 10 * H),
        "{done:?}"
    );
    let persons = r.hold().await.unwrap();
    assert_eq!((persons.by.as_str(), persons.for_s), ("admin_ui", 10 * H));
    assert_eq!(persons.session, hold.session, "the session goes on");
    let replaced = r.rows(offline_hold::REPLACED).await;
    assert_eq!(replaced.len(), 2);
    assert_eq!(replaced[1].0.as_deref(), Some("admin_ui"));
    assert_eq!(replaced[1].1["was_by"], "collector");

    for (wish, back) in [("w3", false), ("w4", true)] {
        if back {
            r.collector.wishes(vec![], vec![(FN, wish)]);
        } else {
            r.collector.wishes(vec![(FN, 60, wish)], vec![]);
        }
        r.answered().await;
        r.report_soon().await;
        assert_eq!(r.outcome(), said(wish, "HELD_BY_A_PERSON"));
        assert_eq!(r.hold().await.as_ref(), Some(&persons));
    }
    r.pass(5 * H);
    assert!(!r.asks().await, "past the collector's three hours");
    r.ledger_is_clean().await;
}

/// The PC's clock is set forward past a person's term, of which nothing has passed: the hold
/// stands for everybody as it does for the probe — it is shown, and the collector's "return" does
/// not end it.
#[tokio::test]
async fn a_clock_set_forward_does_not_give_a_persons_hold_to_the_collector() {
    let mut r = Reporting::new("").await;
    r.go_offline(Entry::AdminPage, 2 * H).await.unwrap();
    assert!(!r.asks().await, "the probe has seen the hold");
    r.wall_moves(3 * i64::from(H));
    assert!(!r.asks().await, "the hold stands: none of its term passed");

    let shown = r.hold().await.map(|h| h.by);
    r.collector.wishes(vec![], vec![(FN, "w1")]);
    r.answered().await; // hours later by the PC's clock: a pulse is due too
    r.answered().await; // said by now, whichever answer brought the wish
    assert_eq!(
        (shown.as_deref(), r.outcome().1.as_str(), r.asks().await),
        (Some("admin_ui"), "HELD_BY_A_PERSON", false),
        "(whose hold is shown, what came of the return, is the tax service asked); removed: {:?}",
        r.removed().await
    );
    r.ledger_is_clean().await;
}
