//! A client that leaves while its sale is on the wire must not leave the sale half-sent.
//!
//! The ingress handler used to drive the write path INSIDE the request future
//! (`handler.rs` → `inline_binding.rs` → `inline::run`). When the client's connection closes,
//! hyper drops that future — and with it the write path, parked inside the tax service's send
//! (`stage_send`'s `send_chk_observed`). The document then rests `SENDING`, its delivery
//! reservation `CALL_STARTED`, the register `ONLINE`, the process alive: the state of the
//! fuzzer's finding S3-F2 (`Crash(Send)` without a restart). No supervisor loop resolves a
//! `CALL_STARTED` reservation while the process runs (only the start's reservation pass does),
//! so the register's next sale is refused until a restart.
//!
//! These tests run the REAL ingress router on a real socket, the real binding and write path,
//! over a stub tax service that holds a send until the test releases it.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Notify};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::runtime::ingress::server::{serve, IngressState};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

pub const FN: &str = "4000000771";
const CASHIER: &str = "test-cashier";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── The tax service: accepts every document, and holds ONE send when armed ───

pub struct HoldingTaxService {
    hold_next: AtomicBool,
    panic_next: AtomicBool,
    reached: Notify,
    release: Notify,
    sends: AtomicUsize,
    last_id: Mutex<String>,
}

impl HoldingTaxService {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            hold_next: AtomicBool::new(false),
            panic_next: AtomicBool::new(false),
            reached: Notify::new(),
            release: Notify::new(),
            sends: AtomicUsize::new(0),
            last_id: Mutex::new(String::new()),
        })
    }
    /// The next send parks until [`Self::release`].
    pub fn hold_next_send(&self) {
        self.hold_next.store(true, Ordering::SeqCst);
    }
    /// The next send PANICS inside the write path (a defect anywhere under the write path).
    pub fn panic_next_send(&self) {
        self.panic_next.store(true, Ordering::SeqCst);
    }
    /// Resolves once the held send is on the wire.
    pub async fn send_reached(&self) {
        self.reached.notified().await;
    }
    pub fn release(&self) {
        self.release.notify_one();
    }
    pub fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for HoldingTaxService {
    async fn send_chk(&self, _envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst) + 1;
        if self.panic_next.swap(false, Ordering::SeqCst) {
            panic!("stub tax service: a panic inside the write path");
        }
        if self.hold_next.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        let id = format!("DPS-SFN-{n}");
        *self.last_id.lock().unwrap() = id.clone();
        Ok(CheckAck {
            id,
            id_sign: Vec::new(),
            data_sign: vec![0xDE; 64],
        })
    }

    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::RawSendObservation,
    ) {
        let legacy = self.send_chk(envelope).await;
        let observation = prro::transports::dps::dto::observe_faithful_from_legacy(&legacy);
        (legacy, observation)
    }

    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: self.last_id.lock().unwrap().clone(),
            id_sign: Vec::new(),
            data_sign: vec![0xDE; 64],
        })
    }

    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("stub: ping".into()))
    }

    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: String::new(),
        })
    }

    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("stub: no operator list".into()))
    }

    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("stub: no codes".into()))
    }
}

/// The automatic offline entry's connection probe: always reachable (no outage here, and no
/// real address is ever dialled).
struct Reachable;
#[async_trait]
impl DpsReachability for Reachable {
    async fn reachable(&self, _timeout: Duration) -> bool {
        true
    }
}

// ─── The register ───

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

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("disconnect.db");
    std::mem::forget(dir);
    let p = db_path.display().to_string().replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{p}\"\n\
         secure_db_path = \"{p}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8445\"\n"
    );
    App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap()
}

/// A register on a running ingress listener, its shift opened online through it.
pub struct Register {
    pub app: App,
    pub tax: Arc<HoldingTaxService>,
    pub registry: Arc<BindingsRegistry>,
    pub addr: std::net::SocketAddr,
    shutdown: watch::Sender<bool>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Register {
    pub async fn start() -> Self {
        let app = boot_app().await;
        let tax = HoldingTaxService::new();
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
                key_path: "/tmp/k-disconnect.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
            .await
            .unwrap();
        let dps: Arc<dyn DpsChannel> = tax.clone();
        let registry = Arc::new(
            BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
                .await
                .unwrap(),
        );
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
             next_lnd, backend_profile_id, transport_profile_id) \
             VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
        )
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
        let write_path: Arc<dyn WritePathEntry> = Arc::new(
            InlineWritePath::new(app.clone(), registry.clone())
                .with_reachability(Arc::new(Reachable)),
        );
        let state = IngressState {
            main_pool: app.db().clone(),
            secure_pool: app.db_secure().clone(),
            listener_fn: FN.into(),
            driver_id: DriverId::new("drv-test").unwrap(),
            protocol: Protocol::Rest,
            write_path,
            key_valid_to: None,
            registry: None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, rx) = watch::channel(false);
        let server = tokio::spawn(serve(listener, state, rx));
        let reg = Self {
            app,
            tax,
            registry,
            addr,
            shutdown,
            server,
        };
        let (status, body) = reg.post(&command_body("SHIFT_OPEN", "idem-open")).await;
        assert_eq!(status, 200, "fixture: the shift opens online: {body}");
        reg
    }

    /// POST a command and read the whole answer.
    pub async fn post(&self, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(self.addr).await.unwrap();
        s.write_all(request(body).as_bytes()).await.unwrap();
        let mut out = String::new();
        // A connection closed without an answer reads as status 0 (see the panic pin).
        let _ = s.read_to_string(&mut out).await;
        let status = out
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (status, out)
    }

    /// POST a command, wait until its send is on the wire, then close the connection.
    pub async fn post_and_leave_mid_send(&self, body: &str) {
        self.tax.hold_next_send();
        let mut s = TcpStream::connect(self.addr).await.unwrap();
        s.write_all(request(body).as_bytes()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.tax.send_reached())
            .await
            .expect("the sale's send reached the tax service");
        drop(s); // the client is gone
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(10), self.server).await;
    }

    pub fn pool(&self) -> &SqlitePool {
        self.app.db()
    }
}

fn request(body: &str) -> String {
    format!(
        "POST /v1/ingress/webcheck HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A wire command with no goods (SHIFT_OPEN / Z_REPORT).
pub fn command_body(command_type: &str, idem: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}","idempotency_key":"{idem}","cashier_id":"{CASHIER}","department":null,"return_check_number":null,"payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
    )
}

/// A cash sale of one item.
pub fn sale_body(idem: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SELL","idempotency_key":"{idem}","cashier_id":"{CASHIER}","department":null,"return_check_number":null,"payload":{{"direction":"SALE","goods":[{{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}}],"payments":[{{"type":"CASH","amount_kopecks":1500}}],"totals":{{"sale_kopecks":1500,"return_kopecks":0}}}}}}"#
    )
}

pub async fn scalar(pool: &SqlitePool, sql: &str) -> String {
    sqlx::query_scalar::<_, String>(sql)
        .bind(FN)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or_else(|| "-".into())
}

pub async fn sale_state(pool: &SqlitePool) -> String {
    scalar(
        pool,
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL' \
         ORDER BY lnd LIMIT 1",
    )
    .await
}

pub async fn reservation_states(pool: &SqlitePool) -> String {
    scalar(
        pool,
        "SELECT group_concat(state || '/' || COALESCE(apply_state, '-'), ' ') \
         FROM delivery_reservation WHERE fiscal_number = ?",
    )
    .await
}

async fn wait_for_sale(pool: &SqlitePool, state: &str) -> String {
    for _ in 0..50 {
        let s = sale_state(pool).await;
        if s == state {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sale_state(pool).await
}

/// The client leaves while its sale is on the wire; the tax service then accepts it. The sale
/// must still complete: `ACK`, its reservation settled, the register trading — the next sale is
/// accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sale_whose_client_left_mid_send_still_completes() {
    let reg = Register::start().await;
    reg.post_and_leave_mid_send(&sale_body("idem-left")).await;
    let in_flight = (
        sale_state(reg.pool()).await,
        reservation_states(reg.pool()).await,
    );
    reg.tax.release();
    let sale = wait_for_sale(reg.pool(), "ACK").await;
    let reservations = reservation_states(reg.pool()).await;
    let mode = scalar(
        reg.pool(),
        "SELECT mode FROM node_state WHERE fiscal_number = ?",
    )
    .await;
    let (next_status, next_body) = reg.post(&sale_body("idem-next")).await;
    let next_body = next_body.replace("\r\n", " ");
    assert_eq!(
        sale, "ACK",
        "the sale whose client left mid-send: in flight {in_flight:?}; after the tax service \
         answered: sale {sale}, reservations {reservations}, mode {mode}; the next sale got \
         {next_status}: {next_body}"
    );
    assert_eq!(next_status, 200, "the next sale: {next_body}");
    assert_eq!(
        reg.tax.sends(),
        3,
        "SHIFT_OPEN + the sale + the next sale — no re-send"
    );
    let _ = (NodeMode::Online, ShiftState::Opened);
    reg.stop().await;
}

/// Invariant #9 — graceful shutdown waits for a write path that runs detached because its client
/// left: the supervisor's shutdown returns only after the sale completed (`ACK`), not with the
/// sale cut off on the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_shutdown_waits_for_a_sale_whose_client_left() {
    let reg = Register::start().await;
    reg.post_and_leave_mid_send(&sale_body("idem-shutdown"))
        .await;
    let Register {
        app,
        tax,
        shutdown,
        server,
        ..
    } = reg;
    let releaser = {
        let tax = tax.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            tax.release();
        })
    };
    let pool = app.db().clone();
    prro::runtime::supervisor::supervise_task_set(
        app,
        async {},
        shutdown,
        vec![prro::runtime::supervisor::SupervisedTask::graceful(
            "ingress", server,
        )],
    )
    .await
    .expect("a clean shutdown");
    assert_eq!(
        sale_state(&pool).await,
        "ACK",
        "the shutdown returned while the sale whose client left was still on the wire"
    );
    releaser.await.unwrap();
}

/// While the sale whose client left is still on the wire, a retry with the SAME idempotency key
/// gets the in-progress answer and makes no second write; once it completed, the retry gets the
/// completed answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_while_the_left_sale_is_on_the_wire_is_answered_in_progress() {
    let reg = Register::start().await;
    reg.post_and_leave_mid_send(&sale_body("idem-retry")).await;
    let (status, body) = reg.post(&sale_body("idem-retry")).await;
    assert_eq!(status, 202, "a retry while the sale is on the wire: {body}");
    assert!(body.contains("IN_PROGRESS"), "{body}");
    assert_eq!(reg.tax.sends(), 2, "SHIFT_OPEN + the one send of the sale");
    reg.tax.release();
    assert_eq!(wait_for_sale(reg.pool(), "ACK").await, "ACK");
    let (status, body) = reg.post(&sale_body("idem-retry")).await;
    assert_eq!(status, 200, "a retry after the sale completed: {body}");
    assert_eq!(reg.tax.sends(), 2, "no second write");
    reg.stop().await;
}

/// A panic inside the write path propagates exactly as it did when the write path ran inside
/// the request future: the request's connection task unwinds, the client's connection closes
/// WITHOUT an answer (status 0 here), and the server goes on serving. The detached task must not
/// turn the panic into an ordinary answer (e.g. `500 DISPATCH_INTERNAL`) that hides the defect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_the_write_path_still_closes_the_connection_without_an_answer() {
    let reg = Register::start().await;
    reg.tax.panic_next_send();
    let (status, answer) = reg.post(&sale_body("idem-panic")).await;
    assert_eq!(status, 0, "the panicking request got an answer: {answer:?}");
    assert!(answer.is_empty(), "{answer:?}");
    let (status, answer) = reg
        .post(&command_body("Z_REPORT", "idem-after-panic"))
        .await;
    assert_ne!(
        status, 0,
        "the server stopped serving after the panic: {answer:?}"
    );
    reg.stop().await;
}

// ─── S3-F2: no offline entry while a delivery is in flight ───────────────────

/// The converted (signer-format) payload of a cash sale, for driving `inline::run` directly.
const SIGNER_SALE: &str = r#"{"items":[{"code":"item-1","name":"Item","price_kop":1500,"quantity_thousandths":1000,"sum_kop":1500}],"payments":[{"name":"Cash","sum_kop":1500,"type_code":"0"}]}"#;

/// A connection probe that never reaches the tax service (an outage).
struct Unreachable;
#[async_trait]
impl DpsReachability for Unreachable {
    async fn reachable(&self, _timeout: Duration) -> bool {
        false
    }
}

impl Register {
    /// Leave the residue of a write path CANCELLED while its sale was on the wire — what a
    /// client disconnect left before the write path ran detached, and what a crash leaves
    /// until the start: the sale `SENDING` under a `CALL_STARTED` reservation, the register's
    /// lock free, the register `ONLINE`.
    async fn leave_a_cancelled_send(&self) {
        use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome};
        let request_id: [u8; 16] = *prro::db::models::ids::RequestId::new().as_bytes();
        let entry = inbox::NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: "SELL".into(),
            idempotency_key: "idem-cancelled".into(),
            payload_json: SIGNER_SALE.into(),
            payload_sha256_canonical: <sha2::Sha256 as sha2::Digest>::digest(
                SIGNER_SALE.as_bytes(),
            )
            .into(),
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some(chrono::Utc::now().to_rfc3339()),
            total_sum_kop: Some(1500),
        };
        let row = match inbox::insert(self.pool(), &entry).await.unwrap() {
            InboxInsertOutcome::Created(r) => r,
            _ => panic!("a fresh inbox row"),
        };
        self.tax.hold_next_send();
        let app = self.app.clone();
        let registry = self.registry.clone();
        let task = tokio::spawn(async move {
            let b = registry.get(FN).expect("binding");
            let sign_ctx = b.signer_for(Some(CASHIER)).expect("signer");
            let fn_sign =
                prro::runtime::key_loader::build_fn_sign(&b.sign_ctx.session, FN).expect("fn_sign");
            let gate = app.acquire_fn_gate(FN).await;
            let _ = prro::services::write_path::inline::run(
                app.db(),
                app.db_secure(),
                b.dps.as_ref(),
                sign_ctx,
                &fn_sign,
                &gate,
                &row,
                prro::services::time_budget::system_gate(),
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(10), self.tax.send_reached())
            .await
            .expect("the sale's send reached the tax service");
        task.abort();
        let _ = task.await;
        assert_eq!(
            sale_state(self.pool()).await,
            "SENDING",
            "fixture: the residue"
        );
        assert!(
            reservation_states(self.pool())
                .await
                .contains("CALL_STARTED"),
            "fixture: the reservation in flight"
        );
    }

    async fn seed_codes(&self) {
        let codes: Vec<String> = (0..6).map(|i| format!("F2-CODE-{i}")).collect();
        prro::admin::seed_dps_offline_codes(self.pool(), FN, &codes)
            .await
            .unwrap();
    }

    /// The start resolves the in-flight delivery into a hold (`STOP_MODE`), and the operator
    /// rules it not accepted: the register is `ONLINE` again with nothing in flight.
    async fn resolve_the_delivery(&self) {
        use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
        let b = self.registry.get(FN).expect("binding");
        let fn_sign =
            prro::runtime::key_loader::build_fn_sign(&b.sign_ctx.session, FN).expect("fn_sign");
        let view = RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: &fn_sign,
        };
        let runtime =
            ReconciliationRuntime::with_resolver(move |f: &str| (f == FN).then_some(view));
        let set = std::collections::HashSet::from([FN.to_string()]);
        self.app
            .reconcile_pending_for(runtime, &set)
            .await
            .expect("the start");
        let rid: Vec<u8> = sqlx::query_scalar(
            "SELECT reservation_id FROM delivery_reservation \
             WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
        )
        .bind(FN)
        .fetch_one(self.pool())
        .await
        .expect("the start turned the in-flight delivery into a hold");
        prro::admin::resolve_operator_pending(
            self.pool(),
            FN,
            rid.try_into().unwrap(),
            prro::db::repositories::delivery_reservation::OperatorResolution::NotAccepted,
        )
        .await
        .expect("the operator's ruling");
    }
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Fix 1 — the operator's GO_OFFLINE and the automatic entry are both refused while a delivery
/// is in flight, and write nothing; once the delivery is resolved the register goes offline and
/// its session's BEGIN mints normally with the first offline sale (the F2 sequence, closed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn going_offline_waits_for_the_delivery_in_flight() {
    let reg = Register::start().await;
    reg.seed_codes().await;
    reg.leave_a_cancelled_send().await;

    let refused = prro::admin::go_offline(reg.pool(), FN, "the tax service is unreachable").await;
    assert!(
        matches!(
            refused,
            Err(prro::admin::AdminError::DeliveryInFlight { .. })
        ),
        "the operator's go-offline over a delivery in flight: {refused:?}"
    );
    // The operator reads WHY, in words (the CLI prints this text).
    let text = refused.as_ref().unwrap_err().to_string();
    assert!(
        text.contains("still on its way to the tax service"),
        "the refusal states its reason: {text:?}"
    );
    let probe = Unreachable;
    let auto = prro::services::offline_sync::auto_entry::AutoEntry {
        probe: &probe,
        attempts: 1,
        timeout: Duration::from_millis(10),
        pause: Duration::ZERO,
    };
    let entered = prro::services::offline_sync::auto_entry::ensure(
        reg.pool(),
        &auto,
        &prro::services::time_budget::SystemClock,
        prro::services::time_budget::EnforcementToggles::default(),
        FN,
    )
    .await
    .expect("the automatic entry decides");
    assert_eq!(
        entered,
        prro::services::offline_sync::auto_entry::Outcome::NotEntered(
            prro::services::offline_sync::auto_entry::NotEntered::DeliveryInFlight
        )
    );
    assert_eq!(
        count(
            reg.pool(),
            "SELECT COUNT(*) FROM audit_log WHERE entity_id = ? \
               AND event_type = 'AUTO_GO_OFFLINE_NOT_ENTERED' \
               AND json_extract(event_payload_json, '$.why') = 'DELIVERY_IN_FLIGHT'"
        )
        .await,
        1,
        "the automatic entry records why it did not go offline"
    );
    assert_eq!(
        scalar(
            reg.pool(),
            "SELECT mode FROM node_state WHERE fiscal_number = ?"
        )
        .await,
        "ONLINE"
    );
    assert_eq!(
        count(
            reg.pool(),
            "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ?"
        )
        .await,
        0,
        "nothing written"
    );

    reg.resolve_the_delivery().await;
    assert_eq!(
        scalar(
            reg.pool(),
            "SELECT mode FROM node_state WHERE fiscal_number = ?"
        )
        .await,
        "ONLINE"
    );
    prro::admin::go_offline(reg.pool(), FN, "the tax service is unreachable")
        .await
        .expect("going offline once the delivery is resolved");
    let (status, body) = reg.post(&sale_body("idem-offline")).await;
    assert_eq!(status, 200, "the first offline sale: {body}");
    assert_eq!(
        count(
            reg.pool(),
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
               AND doc_type = 'OFFLINE_SESSION_BEGIN' AND state = 'OFFLINE_LOCAL_ACK'"
        )
        .await,
        1,
        "the session's BEGIN minted normally"
    );
    reg.stop().await;
}

/// Fix 2 — should a register still be offline over a delivery in flight (opened before fix 1,
/// or by any path that skips it), the first offline sale is refused BEFORE its session's BEGIN
/// is minted: `OFFLINE_SESSION_BEGIN_PENDING`, no BEGIN row at all — not an ABORTED BEGIN its
/// session could never replace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_begin_is_not_minted_while_a_delivery_is_in_flight() {
    let reg = Register::start().await;
    reg.seed_codes().await;
    reg.leave_a_cancelled_send().await;
    // The state fix 1 now prevents, as `go_offline` used to leave it.
    sqlx::query("UPDATE node_state SET mode = 'OFFLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(reg.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', ?)",
    )
    .bind(&prro::db::models::ids::RequestId::new().as_bytes()[..])
    .bind(FN)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(reg.pool())
    .await
    .unwrap();
    let (status, body) = reg.post(&sale_body("idem-fenced")).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("OFFLINE_SESSION_BEGIN_PENDING"), "{body}");
    assert_eq!(
        count(
            reg.pool(),
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
               AND doc_type = 'OFFLINE_SESSION_BEGIN'"
        )
        .await,
        0,
        "no BEGIN minted (and none ABORTED)"
    );
    reg.stop().await;
}

/// An outage that counts how many times the connection was tried.
struct CountedOutage(AtomicUsize);
#[async_trait]
impl DpsReachability for CountedOutage {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        false
    }
}

/// A register stopped for a reason that is NOT a resting online document is left alone by the
/// automatic entry: the connection is not even tried, nothing is recorded, the stop stays. Only a
/// stop over a resting online document is asked whether the register may sell offline over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_without_a_resting_online_document_is_left_alone_by_the_automatic_entry() {
    let reg = Register::start().await;
    reg.seed_codes().await;
    sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(reg.pool())
        .await
        .unwrap();
    assert_eq!(
        count(
            reg.pool(),
            "SELECT COUNT(*) FROM delivery_reservation \
             WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'"
        )
        .await,
        0,
        "the premise: no document rests as a hold"
    );

    let probe = CountedOutage(AtomicUsize::new(0));
    let auto = prro::services::offline_sync::auto_entry::AutoEntry {
        probe: &probe,
        attempts: 1,
        timeout: Duration::from_millis(10),
        pause: Duration::ZERO,
    };
    let outcome = prro::services::offline_sync::auto_entry::ensure(
        reg.pool(),
        &auto,
        &prro::services::time_budget::SystemClock,
        prro::services::time_budget::EnforcementToggles::default(),
        FN,
    )
    .await
    .expect("the automatic entry decides");

    assert_eq!(
        outcome,
        prro::services::offline_sync::auto_entry::Outcome::NotNeeded,
        "a stop that is not over a resting online document is not the automatic entry's"
    );
    assert_eq!(
        probe.0.load(Ordering::SeqCst),
        0,
        "the connection is not tried for such a register"
    );
    assert_eq!(
        count(
            reg.pool(),
            "SELECT COUNT(*) FROM audit_log WHERE entity_id = ? \
               AND event_type = 'AUTO_GO_OFFLINE_NOT_ENTERED'"
        )
        .await,
        0,
        "nothing is recorded about it"
    );
    assert_eq!(
        scalar(
            reg.pool(),
            "SELECT mode FROM node_state WHERE fiscal_number = ?"
        )
        .await,
        "STOP_MODE"
    );
    reg.stop().await;
}
