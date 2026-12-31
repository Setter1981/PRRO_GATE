//! A refusal that created nothing frees the request's key (PRRO_GATE-91d).
//!
//! When the write path refuses a request before anything is minted — the offline session's
//! BEGIN pending, the close reserve, the tax service unreachable, a time limit, a fault before the
//! mint (the binding's own before `inline::run` included) — the request's inbox row used to stay
//! `NEW`: the same request sent again heard `202 IN_PROGRESS` for 15–20 minutes, then
//! `422 INBOX_REJECTED` for ever, with a Critical inbox-reaper row for a routine refusal. Now the
//! production binding releases the still-`NEW` row at ONE place — the end of its detached task
//! (`inline::release_refused_request`) — with one Info audit row: the same request sent again is a
//! first request, refused again while the cause stands, carried out once it is gone, and answered
//! as the replay of that document after that.
//!
//! The same for a refusal "try again later" (`503`) decided after the lease — the node's mode, an
//! unsettled older document, an offline shift document with no session or no code, a Z over
//! unsettled receipts: its row used to be recorded `REJECTED`, so the request the caller was told
//! to repeat was answered `422 INBOX_REJECTED` for ever. It is deleted in the refusal's own
//! transaction (`write_path::refused_key`), unless a document of the request stands.
//!
//! Pinned here through the REAL ingress router on a real socket, the real binding and write path,
//! over a stub tax service and a stub connection probe; plus the release itself on a row in each
//! inbox status. Made-up register and names; nothing leaves the machine.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Notify};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, Protocol};
use prro::db::models::ids::{DriverId, RequestId};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, InboxRow};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryPublisher,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::{FiscalError, WritePathEntry};
use prro::runtime::ingress::server::{serve, IngressState};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::reconciliation::inbox_reaper;
use prro::services::time_budget::{Clock, FixedClock, SystemClock};
use prro::services::write_path::inline::release_refused_request;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

use common::det_signing_ctx_for;

const FN: &str = "4000000911";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const BEGIN_PENDING: &str = "OFFLINE_SESSION_BEGIN_PENDING";
const RESERVE_HELD: &str = "OFFLINE_CODE_RESERVE_HELD";
const TOO_FEW_FOR_SHIFT: &str = "OFFLINE_CODES_TOO_FEW_FOR_SHIFT";
const UNREACHABLE: &str = "DPS_UNREACHABLE";
const SHIFT_24H: &str = "SHIFT_DURATION_LIMIT_EXCEEDED";
const SESSION_36H: &str = "OFFLINE_SESSION_LIMIT_EXCEEDED";
const MONTH_168H: &str = "OFFLINE_MONTH_LIMIT_EXCEEDED";
const RELEASED: &str = "INGRESS_NEW_ROW_RELEASED";

/// The 168 h case's clock: late in a month, so a CLOSED session of 168 h fits inside it.
const CLOCK_MONTH: &str = "2026-07-20T12:30:00Z";

// ─── the tax service: accepts every document ─────────────────────────────────

struct TaxService {
    sends: AtomicUsize,
    last_id: Mutex<String>,
}

impl TaxService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sends: AtomicUsize::new(0),
            last_id: Mutex::new(String::new()),
        })
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, _envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst) + 1;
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

// ─── the connection probe of the automatic offline entry: switchable, and parkable ───

struct Probe {
    reachable: AtomicBool,
    park_next: AtomicBool,
    reached: Notify,
    release: Notify,
}

impl Probe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reachable: AtomicBool::new(true),
            park_next: AtomicBool::new(false),
            reached: Notify::new(),
            release: Notify::new(),
        })
    }
    fn set(&self, reachable: bool) {
        self.reachable.store(reachable, Ordering::SeqCst);
    }
    /// The next probe waits until [`Self::release`] before it answers.
    fn park_next(&self) {
        self.park_next.store(true, Ordering::SeqCst);
    }
    async fn reached(&self) {
        self.reached.notified().await;
    }
    fn release(&self) {
        self.release.notify_one();
    }
}

#[async_trait]
impl DpsReachability for Probe {
    async fn reachable(&self, _timeout: Duration) -> bool {
        if self.park_next.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        self.reachable.load(Ordering::SeqCst)
    }
}

// ─── the register ────────────────────────────────────────────────────────────

struct FixtureLoader {
    /// The key's certificate is not one: the binding cannot build the register's own signature
    /// over its fiscal number (`SIGN_INTERNAL`, before the lease).
    broken_cert: bool,
}

#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        let cert = if self.broken_cert {
            b"not a certificate".to_vec()
        } else {
            FIXTURE_CERT_DER.to_vec()
        };
        ctx.session = SigningSession::new_for_test(operator_id.to_string(), [7u8; 32], cert);
        Ok(ctx)
    }
}

/// What the write path's registry holds when the listener starts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keys {
    /// The register with its cashier's key.
    Loaded,
    /// A registry built before the register was added: the register is unknown to it.
    Unknown,
    /// The register with a key whose certificate is broken.
    Broken,
}

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("refusal_frees_key.db");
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

async fn registry(app: &App, dps: Arc<dyn DpsChannel>, broken_cert: bool) -> BindingsRegistry {
    BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        dps,
        &FixtureLoader { broken_cert },
    )
    .await
    .expect("build_from_db")
}

/// An ingress answer: the HTTP status, the error code (`OK` for a success) and the body.
#[derive(Debug)]
struct Answer {
    status: u16,
    code: String,
    body: Value,
}

impl Answer {
    fn of(raw: &str) -> Self {
        // A connection closed without an answer reads as status 0.
        let status = raw
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let body = match (raw.find('{'), raw.rfind('}')) {
            (Some(a), Some(b)) if a <= b => {
                serde_json::from_str(&raw[a..=b]).unwrap_or(Value::Null)
            }
            _ => Value::Null,
        };
        let code = match body.get("error_code").and_then(Value::as_str) {
            Some(code) => code.to_string(),
            None if body.get("ok") == Some(&Value::Bool(true)) => "OK".to_string(),
            None => format!("<no answer: {raw:?}>"),
        };
        Self { status, code, body }
    }
    fn status_and_code(&self) -> (u16, &str) {
        (self.status, self.code.as_str())
    }
    fn document_id(&self) -> String {
        self.body
            .get("document_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

fn request(body: &str) -> String {
    format!(
        "POST /v1/ingress/webcheck HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn post_to(addr: std::net::SocketAddr, body: &str) -> Answer {
    send_to(addr, &request(body)).await
}

async fn send_to(addr: std::net::SocketAddr, request: &str) -> Answer {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out).await;
    Answer::of(&out)
}

/// A wire command with no goods (SHIFT_OPEN / Z_REPORT).
fn command_body(command_type: &str, idem: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}","idempotency_key":"{idem}","cashier_id":"{CASHIER}","department":null,"return_check_number":null,"payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
    )
}

/// A cash sale of one item.
fn sale_body(idem: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SELL","idempotency_key":"{idem}","cashier_id":"{CASHIER}","department":null,"return_check_number":null,"payload":{{"direction":"SALE","goods":[{{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}}],"payments":[{{"type":"CASH","amount_kopecks":1500}}],"totals":{{"sale_kopecks":1500,"return_kopecks":0}}}}}}"#
    )
}

/// `hours` before now, as the gateway stores times.
fn hours_ago(hours: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::hours(hours))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A register on a running ingress listener.
struct Register {
    app: App,
    tax: Arc<TaxService>,
    probe: Arc<Probe>,
    publisher: RegistryPublisher,
    write_path: Arc<dyn WritePathEntry>,
    addr: std::net::SocketAddr,
    shutdown: watch::Sender<bool>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Register {
    /// Boot, record the register (ONLINE, no shift) and its cashier, start the listener over
    /// the production binding with `clock`; open the shift online through it if `open_shift`.
    async fn start(clock: Arc<dyn Clock>, keys: Keys, open_shift: bool) -> Self {
        let app = boot_app().await;
        let tax = TaxService::new();
        let dps: Arc<dyn DpsChannel> = tax.clone();
        let unknown = registry(&app, dps.clone(), false).await;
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
                key_path: "/tmp/k-refusal.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
             next_lnd, backend_profile_id, transport_profile_id) \
             VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
        )
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
        let initial = match keys {
            Keys::Unknown => unknown,
            Keys::Loaded => registry(&app, dps.clone(), false).await,
            Keys::Broken => registry(&app, dps.clone(), true).await,
        };
        let (publisher, handle) = registry_channel(Arc::new(initial));
        let probe = Probe::new();
        let write_path: Arc<dyn WritePathEntry> = Arc::new(
            InlineWritePath::new_live(app.clone(), handle, clock).with_reachability(probe.clone()),
        );
        let state = IngressState {
            main_pool: app.db().clone(),
            secure_pool: app.db_secure().clone(),
            listener_fn: FN.into(),
            driver_id: DriverId::new(DRIVER).unwrap(),
            protocol: Protocol::Rest,
            write_path: write_path.clone(),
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
            probe,
            publisher,
            write_path,
            addr,
            shutdown,
            server,
        };
        if open_shift {
            let open = reg.post(&command_body("SHIFT_OPEN", "idem-open")).await;
            assert_eq!(
                open.status_and_code(),
                (200, "OK"),
                "fixture: the shift opens online: {open:?}"
            );
        }
        reg
    }

    async fn post(&self, body: &str) -> Answer {
        post_to(self.addr, body).await
    }

    /// The registry with the register's good key published — what a reload does once the
    /// register (or its renewed key) is in place.
    async fn publish_the_register(&self) {
        let dps: Arc<dyn DpsChannel> = self.tax.clone();
        self.publisher
            .publish(Arc::new(registry(&self.app, dps, false).await));
    }

    fn pool(&self) -> &SqlitePool {
        self.app.db()
    }

    async fn count(&self, sql: &str, arg: &str) -> i64 {
        sqlx::query_scalar(sql)
            .bind(FN)
            .bind(arg)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    /// The inbox rows holding the idempotency key `idem`.
    async fn rows_of_key(&self, idem: &str) -> i64 {
        self.count(
            "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
            idem,
        )
        .await
    }

    async fn statuses_of_key(&self, idem: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT status FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
        )
        .bind(FN)
        .bind(idem)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    async fn docs(&self, doc_type: &str) -> i64 {
        self.count(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
            doc_type,
        )
        .await
    }

    /// The Info rows recording the release of a refused request's row with the refusal `code`.
    async fn releases(&self, code: &str) -> i64 {
        self.count(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'INGRESS_NEW_ROW_RELEASED' \
             AND severity = 'INFO' AND json_extract(event_payload_json, '$.fiscal_number') = ? \
             AND json_extract(event_payload_json, '$.code') = ?",
            code,
        )
        .await
    }

    async fn audit_rows(&self, event_type: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
            .bind(event_type)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    async fn exec(&self, sql: &str) {
        sqlx::query(sql).execute(self.pool()).await.unwrap();
    }

    async fn set_mode(&self, mode: &str) {
        self.exec(&format!("UPDATE node_state SET mode = '{mode}'"))
            .await;
    }

    /// What `GET /v1/request/:fn?key=` answers about the request sent under `idem`.
    async fn ask(&self, idem: &str) -> Answer {
        send_to(
            self.addr,
            &format!(
                "GET /v1/request/{FN}?key={idem} HTTP/1.1\r\nHost: localhost\r\n\
                 Connection: close\r\n\r\n"
            ),
        )
        .await
    }

    async fn go_offline(&self) {
        prro::admin::go_offline(self.pool(), FN, "net drop")
            .await
            .expect("GO_OFFLINE opens the offline session");
    }

    async fn seed_codes(&self, tag: &str, n: usize) {
        let codes: Vec<String> = (0..n).map(|i| format!("{tag}-CODE-{i}")).collect();
        prro::admin::seed_dps_offline_codes(self.pool(), FN, &codes)
            .await
            .expect("seed codes");
    }

    async fn anchor_session(&self, opened_at: &str) {
        let n = sqlx::query(
            "UPDATE offline_sessions SET opened_at = ? WHERE fiscal_number = ? AND state = 'OPEN'",
        )
        .bind(opened_at)
        .bind(FN)
        .execute(self.pool())
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(n, 1, "one OPEN session to re-anchor");
    }

    async fn anchor_shift_open(&self, business_ts: &str) {
        let n = sqlx::query(
            "UPDATE fiscal_documents SET business_ts = ? \
             WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN'",
        )
        .bind(business_ts)
        .bind(FN)
        .execute(self.pool())
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(n, 1, "one SHIFT_OPEN to re-anchor");
    }

    /// Wait (at most 10 s) until `n` releases with `code` are recorded.
    async fn wait_for_releases(&self, code: &str, n: i64) -> i64 {
        for _ in 0..100 {
            let got = self.releases(code).await;
            if got >= n {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.releases(code).await
    }

    async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(10), self.server).await;
    }
}

/// ONE key's refusal, twice: the first answer `(status, code)`, the same key at once the same
/// answer — never `202 IN_PROGRESS`; afterwards no inbox row holds the key, the inbox reaper
/// finds nothing to end (no Critical row for a routine refusal), and each refusal left ONE Info
/// row naming its code.
async fn refused_twice_and_the_key_is_free(
    reg: &Register,
    body: &str,
    idem: &str,
    status: u16,
    code: &str,
) {
    let first = reg.post(body).await;
    let again = reg.post(body).await;
    assert_eq!(
        (first.status_and_code(), again.status_and_code()),
        ((status, code), (status, code)),
        "the first answer and the same key sent again at once: {first:?} / {again:?}"
    );
    assert_eq!(
        reg.rows_of_key(idem).await,
        0,
        "no inbox row is left for the refused key"
    );
    let reaped = inbox_reaper::sweep(reg.pool(), None)
        .await
        .expect("the inbox reaper sweeps");
    assert_eq!(reaped.no_doc_terminalised, 0, "{reaped:?}");
    assert_eq!(reg.audit_rows("INBOX_REAPER_NO_DOC_TERMINALISED").await, 0);
    assert_eq!(reg.releases(code).await, 2, "one Info row per refusal");
}

/// The cause is gone: the SAME key is carried out — one document — and sent once more it is
/// answered as the replay of that document.
async fn served_once_then_replayed(reg: &Register, body: &str, doc_type: &str) {
    let docs_before = reg.docs(doc_type).await;
    let served = reg.post(body).await;
    assert_eq!(served.status_and_code(), (200, "OK"), "{served:?}");
    let replay = reg.post(body).await;
    assert_eq!(replay.status_and_code(), (200, "OK"), "{replay:?}");
    assert!(!served.document_id().is_empty(), "{served:?}");
    assert_eq!(
        replay.document_id(),
        served.document_id(),
        "the replay answers the document the request was carried out with"
    );
    assert_eq!(
        reg.docs(doc_type).await,
        docs_before + 1,
        "one document for the request"
    );
}

// ─── each refusal that created nothing ───────────────────────────────────────

/// Offline with no code: the session's BEGIN cannot be issued — `503
/// OFFLINE_SESSION_BEGIN_PENDING`, twice; once codes arrive the same key is the sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_begin_pending_refusal_frees_the_key_and_the_sale_is_issued_once_codes_arrive() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.go_offline().await;
    refused_twice_and_the_key_is_free(
        &reg,
        &sale_body("idem-begin"),
        "idem-begin",
        503,
        BEGIN_PENDING,
    )
    .await;
    assert_eq!(
        reg.docs("OFFLINE_SESSION_BEGIN").await,
        0,
        "no BEGIN minted"
    );
    reg.seed_codes("BEGIN", 5).await;
    served_once_then_replayed(&reg, &sale_body("idem-begin"), "SELL").await;
    assert_eq!(reg.docs("OFFLINE_SESSION_BEGIN").await, 1);
    reg.stop().await;
}

/// Offline with two codes, the BEGIN not yet issued: the sale's code would starve the close
/// (BEGIN + Z + a next session's BEGIN) — `503 OFFLINE_CODE_RESERVE_HELD`, twice; once more codes
/// arrive the same key is the sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_reserve_refusal_frees_the_key_and_the_sale_is_issued_once_codes_arrive() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.go_offline().await;
    reg.seed_codes("RESERVE-A", 2).await;
    refused_twice_and_the_key_is_free(
        &reg,
        &sale_body("idem-reserve"),
        "idem-reserve",
        503,
        RESERVE_HELD,
    )
    .await;
    reg.seed_codes("RESERVE-B", 3).await;
    served_once_then_replayed(&reg, &sale_body("idem-reserve"), "SELL").await;
    reg.stop().await;
}

/// Offline with no shift and two codes, the BEGIN not yet issued: the shift open would leave its
/// close too few (BEGIN + open + Z + a next session's BEGIN = 4) — `503
/// OFFLINE_CODES_TOO_FEW_FOR_SHIFT`, twice, the answer naming the codes held and needed; nothing
/// minted (no BEGIN either), no code drawn. Two codes more arrive: the same key opens the shift
/// (operator's decision 2, 2026-12-20).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codes_too_few_for_the_shift_refusal_frees_the_key_and_the_open_is_issued_once_codes_arrive(
) {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, false).await;
    reg.go_offline().await;
    reg.seed_codes("SHIFT-A", 2).await;
    let body = command_body("SHIFT_OPEN", "idem-too-few");
    refused_twice_and_the_key_is_free(&reg, &body, "idem-too-few", 503, TOO_FEW_FOR_SHIFT).await;
    assert_eq!(
        reg.docs("OFFLINE_SESSION_BEGIN").await,
        0,
        "no BEGIN minted"
    );
    assert_eq!(reg.docs("SHIFT_OPEN").await, 0, "no shift open minted");
    let free: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? \
         AND consumed_at IS NULL AND dps_code IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(reg.pool())
    .await
    .unwrap();
    assert_eq!(free, 2, "no code drawn");
    let told = reg.post(&body).await;
    let message = told
        .body
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    assert!(
        message.contains("holds 2 offline code") && message.contains("needs 4"),
        "the answer says how many codes there are and how many the open needs: {told:?}"
    );

    reg.seed_codes("SHIFT-B", 2).await;
    served_once_then_replayed(&reg, &body, "SHIFT_OPEN").await;
    assert_eq!(reg.docs("OFFLINE_SESSION_BEGIN").await, 1);
    reg.stop().await;
}

/// Offline with one code, the BEGIN not yet issued: the Z would open its session and have no code
/// of its own — `503 OFFLINE_CODES_TOO_FEW_TO_CLOSE`, twice, the answer saying the two numbers;
/// nothing minted, no code drawn. One code more arrives: the same key is the Z (PRRO_GATE-03el).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codes_too_few_to_close_refusal_frees_the_key_and_the_z_is_issued_once_a_code_arrives() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.go_offline().await;
    reg.seed_codes("CLOSE-A", 1).await;
    let body = command_body("Z_REPORT", "idem-few-to-close");
    refused_twice_and_the_key_is_free(
        &reg,
        &body,
        "idem-few-to-close",
        503,
        "OFFLINE_CODES_TOO_FEW_TO_CLOSE",
    )
    .await;
    assert_eq!(reg.docs("OFFLINE_SESSION_BEGIN").await, 0, "no BEGIN");
    assert_eq!(reg.docs("Z_REPORT").await, 0, "no Z");
    let told = reg.post(&body).await;
    let message = told
        .body
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    assert!(
        message.contains("офлайн-кодів 1, потрібно 2"),
        "the answer says how many codes there are and how many the close needs: {told:?}"
    );

    reg.seed_codes("CLOSE-B", 1).await;
    served_once_then_replayed(&reg, &body, "Z_REPORT").await;
    assert_eq!(reg.docs("OFFLINE_SESSION_BEGIN").await, 1);
    reg.stop().await;
}

/// Online, the tax service unreachable and no offline code: `503 DPS_UNREACHABLE`, twice, the
/// register left ONLINE; once the service answers again the same key is the sale, online.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_service_refusal_frees_the_key_and_the_sale_goes_once_it_answers() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.probe.set(false);
    refused_twice_and_the_key_is_free(
        &reg,
        &sale_body("idem-unreachable"),
        "idem-unreachable",
        503,
        UNREACHABLE,
    )
    .await;
    reg.probe.set(true);
    served_once_then_replayed(&reg, &sale_body("idem-unreachable"), "SELL").await;
    reg.stop().await;
}

/// Online, the shift opened 25 h ago: `503 SHIFT_DURATION_LIMIT_EXCEEDED`, twice; after the Z
/// and a new shift the same key is the sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shift_limit_refusal_frees_the_key_and_the_sale_is_issued_after_the_z_and_a_new_shift() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.anchor_shift_open(&hours_ago(25)).await;
    refused_twice_and_the_key_is_free(&reg, &sale_body("idem-24"), "idem-24", 503, SHIFT_24H).await;
    let z = reg.post(&command_body("Z_REPORT", "idem-24-z")).await;
    assert_eq!(z.status_and_code(), (200, "OK"), "the Z: {z:?}");
    let open = reg.post(&command_body("SHIFT_OPEN", "idem-24-open")).await;
    assert_eq!(
        open.status_and_code(),
        (200, "OK"),
        "the new shift: {open:?}"
    );
    served_once_then_replayed(&reg, &sale_body("idem-24"), "SELL").await;
    reg.stop().await;
}

/// Offline in a session 37 h old: `503 OFFLINE_SESSION_LIMIT_EXCEEDED`, twice; with the session
/// fresh — the test's stand-in for a session that ended and a new one — the same key is the sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_limit_refusal_frees_the_key_and_the_sale_is_issued_in_a_fresh_session() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.go_offline().await;
    reg.seed_codes("S36", 5).await;
    reg.anchor_session(&hours_ago(37)).await;
    refused_twice_and_the_key_is_free(&reg, &sale_body("idem-36"), "idem-36", 503, SESSION_36H)
        .await;
    reg.anchor_session(&hours_ago(0)).await;
    served_once_then_replayed(&reg, &sale_body("idem-36"), "SELL").await;
    reg.stop().await;
}

/// Offline with the month's 168 h used: `503 OFFLINE_MONTH_LIMIT_EXCEEDED`, twice; with the
/// month's earlier session gone — the test's stand-in for the month's turn — the same key is the
/// sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_month_limit_refusal_frees_the_key_and_the_sale_is_issued_once_the_month_allows() {
    let reg = Register::start(
        Arc::new(FixedClock::from_rfc3339(CLOCK_MONTH)),
        Keys::Loaded,
        true,
    )
    .await;
    // The shift and the live session fresh by the fixed clock, so only the month is judged.
    reg.anchor_shift_open("2026-07-20T12:00:00Z").await;
    reg.go_offline().await;
    reg.seed_codes("M168", 5).await;
    reg.anchor_session("2026-07-20T12:00:00Z").await;
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', '2026-07-13T12:00:00Z', '2026-07-20T12:00:00Z')",
    )
    .bind(FN)
    .execute(reg.pool())
    .await
    .unwrap();
    refused_twice_and_the_key_is_free(&reg, &sale_body("idem-168"), "idem-168", 503, MONTH_168H)
        .await;
    reg.exec("DELETE FROM offline_sessions WHERE state = 'CLOSED'")
        .await;
    served_once_then_replayed(&reg, &sale_body("idem-168"), "SELL").await;
    reg.stop().await;
}

/// A register the write path's registry does not know yet (added while the service runs, the
/// reload not yet published): `500 MISSING_PROFILE_BINDING`, twice — a refusal of the binding
/// itself, before `inline::run`; once the registry is published the same key opens the shift.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_of_the_binding_before_the_write_path_frees_the_key_too() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Unknown, false).await;
    let open = command_body("SHIFT_OPEN", "idem-unknown");
    refused_twice_and_the_key_is_free(&reg, &open, "idem-unknown", 500, "MISSING_PROFILE_BINDING")
        .await;
    reg.publish_the_register().await;
    served_once_then_replayed(&reg, &open, "SHIFT_OPEN").await;
    reg.stop().await;
}

/// The register's key carries a certificate that is not one: the binding cannot build the
/// register's signature over its fiscal number — `500 SIGN_INTERNAL`, twice, before the lease;
/// once a good key is published the same key opens the shift.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signing_setup_fault_before_the_lease_frees_the_key() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Broken, false).await;
    let open = command_body("SHIFT_OPEN", "idem-broken-key");
    refused_twice_and_the_key_is_free(&reg, &open, "idem-broken-key", 500, "SIGN_INTERNAL").await;
    reg.publish_the_register().await;
    served_once_then_replayed(&reg, &open, "SHIFT_OPEN").await;
    reg.stop().await;
}

/// A fault of a gate before the mint: the automatic offline entry cannot record why it did not
/// go offline (a test trigger refuses that row) — `500 ACQUIRE_INTERNAL`, twice; with the fault
/// gone and the service answering, the same key is the sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_of_a_gate_before_the_mint_frees_the_key() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.probe.set(false);
    reg.exec(
        "CREATE TRIGGER refuse_the_note BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'AUTO_GO_OFFLINE_NOT_ENTERED' \
         BEGIN SELECT RAISE(ABORT, 'test: the note cannot be written'); END",
    )
    .await;
    refused_twice_and_the_key_is_free(
        &reg,
        &sale_body("idem-fault"),
        "idem-fault",
        500,
        "ACQUIRE_INTERNAL",
    )
    .await;
    reg.exec("DROP TRIGGER refuse_the_note").await;
    reg.probe.set(true);
    served_once_then_replayed(&reg, &sale_body("idem-fault"), "SELL").await;
    reg.stop().await;
}

// ─── one key twice at once; a client that hung up ────────────────────────────

/// Two requests with one key at the same moment, the first refused: while the first is still
/// in the write path (parked in the connection probe) the second finds its row and hears
/// `202 IN_PROGRESS` — the first IS in progress; the first is then refused `503 DPS_UNREACHABLE`
/// and frees the key. No document, no row left, ONE release row, no panic: the server answers the
/// key again (refused again), and serves it once the service answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_key_twice_at_once_the_first_refused_leaves_nothing_and_the_key_free() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.probe.set(false);
    reg.probe.park_next();
    let body = sale_body("idem-at-once");
    let first = {
        let (addr, body) = (reg.addr, body.clone());
        tokio::spawn(async move { post_to(addr, &body).await })
    };
    tokio::time::timeout(Duration::from_secs(10), reg.probe.reached())
        .await
        .expect("the first request reached the connection probe");
    let second = reg.post(&body).await;
    reg.probe.release();
    let first = first.await.expect("the first request's client");
    assert_eq!(
        (first.status_and_code(), second.status_and_code()),
        ((503, UNREACHABLE), (202, "IN_PROGRESS")),
        "(the first, the second sent while the first was in the write path)"
    );
    assert_eq!(reg.rows_of_key("idem-at-once").await, 0, "no row left");
    assert_eq!(reg.docs("SELL").await, 0, "no document");
    assert_eq!(
        reg.releases(UNREACHABLE).await,
        1,
        "one release: the first's"
    );
    let third = reg.post(&body).await;
    assert_eq!(third.status_and_code(), (503, UNREACHABLE), "{third:?}");
    reg.probe.set(true);
    served_once_then_replayed(&reg, &body, "SELL").await;
    reg.stop().await;
}

/// A client that hangs up before its refusal: the write path goes on in its detached task, is
/// refused, and releases the row all the same — no `NEW` row is left, and the same key sent
/// again is refused again (not `202`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_hangs_up_before_the_refusal_leaves_no_new_row() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.probe.set(false);
    reg.probe.park_next();
    let body = sale_body("idem-hung-up");
    let mut s = TcpStream::connect(reg.addr).await.unwrap();
    s.write_all(request(&body).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), reg.probe.reached())
        .await
        .expect("the request reached the connection probe");
    drop(s); // the client is gone
    tokio::time::sleep(Duration::from_millis(300)).await;
    reg.probe.release();
    assert_eq!(
        reg.wait_for_releases(UNREACHABLE, 1).await,
        1,
        "the refusal of the request whose client left released its row"
    );
    assert_eq!(
        reg.rows_of_key("idem-hung-up").await,
        0,
        "no NEW row is left"
    );
    let again = reg.post(&body).await;
    assert_eq!(again.status_and_code(), (503, UNREACHABLE), "{again:?}");
    reg.stop().await;
}

// ─── what is never released ──────────────────────────────────────────────────

/// A refusal that terminalised its row (a sale with no open shift — `422 NO_OPEN_SHIFT`, the
/// row `REJECTED` with its audit row) keeps it: nothing is released, and the same key is
/// answered from the row as before (`422 INBOX_REJECTED`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_that_terminalised_its_row_keeps_it() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, false).await;
    let first = reg.post(&sale_body("idem-no-shift")).await;
    assert_eq!(first.status_and_code(), (422, "NO_OPEN_SHIFT"), "{first:?}");
    assert_eq!(
        reg.statuses_of_key("idem-no-shift").await,
        vec!["REJECTED".to_string()]
    );
    let again = reg.post(&sale_body("idem-no-shift")).await;
    assert_eq!(
        again.status_and_code(),
        (422, "INBOX_REJECTED"),
        "{again:?}"
    );
    assert_eq!(
        reg.statuses_of_key("idem-no-shift").await,
        vec!["REJECTED".to_string()]
    );
    assert_eq!(reg.audit_rows(RELEASED).await, 0, "nothing released");
    reg.stop().await;
}

/// A refusal the caller must act on (`422`): a shift open by a cashier the register does not have
/// (one that names nobody is the primary's, `request_without_a_cashier.rs`), a Z by a cashier who
/// neither opened the shift nor is a senior one. Refused, nothing issued, and recorded: the same
/// key is answered the recorded refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_over_the_cashier_is_a_422_and_keeps_its_row() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, false).await;
    let nobody = command_body("SHIFT_OPEN", "idem-nobody").replace(
        &format!("\"cashier_id\":\"{CASHIER}\""),
        "\"cashier_id\":\"nobody-here\"",
    );
    let first = reg.post(&nobody).await;
    assert_eq!(
        first.status_and_code(),
        (422, "CASHIER_NOT_REGISTERED"),
        "{first:?}"
    );
    assert_eq!(reg.docs("SHIFT_OPEN").await, 0);

    let open = reg
        .post(&command_body("SHIFT_OPEN", "idem-by-cashier"))
        .await;
    assert_eq!(open.status_and_code(), (200, "OK"), "{open:?}");
    reg.exec("UPDATE shifts SET opened_by_cashier_id = 'somebody-else'")
        .await;
    let z = command_body("Z_REPORT", "idem-not-mine");
    let refused = reg.post(&z).await;
    assert_eq!(
        refused.status_and_code(),
        (422, "SHIFT_CLOSE_BY_OTHER_CASHIER"),
        "{refused:?}"
    );
    assert_eq!(reg.docs("Z_REPORT").await, 0);

    for (body, idem) in [(&nobody, "idem-nobody"), (&z, "idem-not-mine")] {
        assert_eq!(reg.statuses_of_key(idem).await, ["REJECTED"]);
        let again = reg.post(body).await;
        assert_eq!(again.status_and_code(), (422, "INBOX_REJECTED"));
    }
    assert_eq!(reg.audit_rows(RELEASED).await, 0, "nothing released");
    reg.stop().await;
}

// ─── "try again later" decided after the lease ───────────────────────────────

/// The contract of every `503` that made no document, on ONE key: refused twice with the same
/// answer, no row left ([`refused_twice_and_the_key_is_free`]); `GET /v1/request/:fn` says the
/// register holds no such request; and what a support person still finds is beside the release
/// row, under the same request id — the refusal's own row `event`, one per refusal.
async fn refused_try_again(reg: &Register, body: &str, idem: &str, code: &str, event: &str) {
    refused_twice_and_the_key_is_free(reg, body, idem, 503, code).await;
    let asked = reg.ask(idem).await;
    assert_eq!(
        asked.status_and_code(),
        (404, "REQUEST_NOT_FOUND"),
        "{asked:?}"
    );
    let named: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT r.entity_id) FROM audit_log r JOIN audit_log a \
           ON a.entity_type = r.entity_type AND a.entity_id = r.entity_id \
         WHERE r.event_type = 'INGRESS_NEW_ROW_RELEASED' \
           AND json_extract(r.event_payload_json, '$.code') = ? AND a.event_type = ?",
    )
    .bind(code)
    .bind(event)
    .fetch_one(reg.pool())
    .await
    .unwrap();
    assert_eq!(named, 2, "each refusal's own audit row {event} is kept");
}

/// Each node mode that refuses a sale (`503 NODE_*`): the key is free, and once the register is
/// back in a selling mode the same request is the sale — one document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_mode_refusal_frees_the_key_and_the_sale_goes_once_the_register_sells_again() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    for (mode, code, event) in [
        (
            "GOING_ONLINE",
            "NODE_GOING_ONLINE",
            "STAGE_ACQUIRE_GOING_ONLINE_REFUSED",
        ),
        ("BLOCKED", "NODE_BLOCKED", "STAGE_ACQUIRE_BLOCKED_REFUSED"),
        (
            "STOP_MODE",
            "NODE_STOP_MODE",
            "STAGE_ACQUIRE_STOP_MODE_REFUSED",
        ),
        (
            "CRYPTO_DEGRADED",
            "NODE_CRYPTO_DEGRADED",
            "STAGE_ACQUIRE_CRYPTO_DEGRADED_REFUSED",
        ),
    ] {
        let idem = format!("idem-mode-{mode}");
        reg.set_mode(mode).await;
        refused_try_again(&reg, &sale_body(&idem), &idem, code, event).await;
        reg.set_mode("ONLINE").await;
        served_once_then_replayed(&reg, &sale_body(&idem), "SELL").await;
    }
    reg.stop().await;
}

/// An older sale of the register is not settled (`503 WRITE_GATE_SIBLING_PENDING`): the key is
/// free, and once that sale is settled the same request is the next sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_sibling_refusal_frees_the_key_and_the_sale_goes_once_the_sibling_is_settled() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    served_once_then_replayed(&reg, &sale_body("idem-older"), "SELL").await;
    let number: String =
        sqlx::query_scalar("SELECT server_fiscal_no FROM fiscal_documents WHERE doc_type = 'SELL'")
            .fetch_one(reg.pool())
            .await
            .unwrap();
    reg.exec(
        "UPDATE fiscal_documents SET state = 'ERROR_RETRYABLE', server_fiscal_no = NULL \
         WHERE doc_type = 'SELL'",
    )
    .await;
    refused_try_again(
        &reg,
        &sale_body("idem-sibling"),
        "idem-sibling",
        "WRITE_GATE_SIBLING_PENDING",
        "WRITE_GATE_SIBLING_PENDING",
    )
    .await;
    assert_eq!(reg.docs("SELL").await, 1, "nothing minted");
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'ACK', server_fiscal_no = ? WHERE doc_type = 'SELL'",
    )
    .bind(number)
    .execute(reg.pool())
    .await
    .unwrap();
    served_once_then_replayed(&reg, &sale_body("idem-sibling"), "SELL").await;
    reg.stop().await;
}

/// A shift open on an OFFLINE register that has no offline session (`503
/// OFFLINE_LIFECYCLE_NO_SESSION`): the key is free, and once a session is open the same request
/// opens the shift.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_session_refusal_frees_the_key_and_the_shift_opens_once_a_session_is_open() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, false).await;
    reg.seed_codes("NOSESSION", 5).await;
    let body = command_body("SHIFT_OPEN", "idem-no-session");
    reg.set_mode("OFFLINE").await;
    refused_try_again(
        &reg,
        &body,
        "idem-no-session",
        "OFFLINE_LIFECYCLE_NO_SESSION",
        "OFFLINE_LIFECYCLE_NO_ACTIVE_SESSION_REFUSED",
    )
    .await;
    assert_eq!(reg.docs("SHIFT_OPEN").await, 0, "nothing minted");
    reg.set_mode("ONLINE").await;
    reg.go_offline().await;
    served_once_then_replayed(&reg, &body, "SHIFT_OPEN").await;
    reg.stop().await;
}

/// An offline Z with no offline code left for it (`503 OFFLINE_LIFECYCLE_POOL_EMPTY`): the key
/// is free, and once codes arrive the same request is the Z.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_empty_refusal_frees_the_key_and_the_z_goes_once_codes_arrive() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.go_offline().await;
    reg.seed_codes("POOL-A", 4).await;
    // The session's BEGIN is issued with this sale; then the free codes are gone.
    served_once_then_replayed(&reg, &sale_body("idem-pool-sale"), "SELL").await;
    reg.exec("DELETE FROM offline_codes WHERE consumed_at IS NULL")
        .await;
    let body = command_body("Z_REPORT", "idem-pool-z");
    refused_try_again(
        &reg,
        &body,
        "idem-pool-z",
        "OFFLINE_LIFECYCLE_POOL_EMPTY",
        "OFFLINE_LIFECYCLE_CODE_POOL_EMPTY_REFUSED",
    )
    .await;
    assert_eq!(reg.docs("Z_REPORT").await, 0, "nothing minted");
    reg.seed_codes("POOL-B", 2).await;
    served_once_then_replayed(&reg, &body, "Z_REPORT").await;
    reg.stop().await;
}

/// A register whose shift's sale is not settled yet, and its Z under `idem`, refused `503
/// Z_QUIESCENCE_PENDING` twice; the sale is then settled.
async fn a_z_refused_over_an_unsettled_sale(idem: &str) -> Register {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    served_once_then_replayed(&reg, &sale_body("idem-unsettled"), "SELL").await;
    reg.exec("UPDATE fiscal_documents SET state = 'SENT' WHERE doc_type = 'SELL'")
        .await;
    refused_try_again(
        &reg,
        &command_body("Z_REPORT", idem),
        idem,
        "Z_QUIESCENCE_PENDING",
        "INLINE_Z_QUIESCENCE_PENDING",
    )
    .await;
    assert_eq!(reg.docs("Z_REPORT").await, 0, "nothing minted");
    // Which receipt it waits for: a row of its own beside the refusal's, for each refusal.
    let blockers: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'INLINE_Z_QUIESCENCE_PENDING' \
         AND event_payload_json LIKE '%SENT%'",
    )
    .fetch_one(reg.pool())
    .await
    .unwrap();
    assert_eq!(blockers, 2);
    reg.exec("UPDATE fiscal_documents SET state = 'ACK' WHERE doc_type = 'SELL'")
        .await;
    reg
}

/// A Z refused over an unsettled sale: the SAME key closes the shift once the sale is settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiescence_refusal_frees_the_key_and_the_same_key_is_the_z_once_the_sale_settles() {
    let reg = a_z_refused_over_an_unsettled_sale("idem-q").await;
    served_once_then_replayed(&reg, &command_body("Z_REPORT", "idem-q"), "Z_REPORT").await;
    assert_eq!(reg.docs("Z_REPORT").await, 1);
    reg.stop().await;
}

/// …and so does a NEW key (what the older contract asked for): one Z. The first key, sent after
/// it, finds no open shift — never a second Z.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_quiescence_refusal_a_new_key_is_the_z_too_and_the_first_makes_no_second() {
    let reg = a_z_refused_over_an_unsettled_sale("idem-q-first").await;
    served_once_then_replayed(&reg, &command_body("Z_REPORT", "idem-q-new"), "Z_REPORT").await;
    let late = reg.post(&command_body("Z_REPORT", "idem-q-first")).await;
    assert_eq!(late.status_and_code(), (422, "NO_OPEN_SHIFT"), "{late:?}");
    assert_eq!(reg.docs("Z_REPORT").await, 1, "one Z");
    reg.stop().await;
}

/// The key freed, two repeats at once: the inbox row is the one arbiter. The second, sent while
/// the first is in the write path (parked in the connection probe), hears `202 IN_PROGRESS`; the
/// first is the sale; ONE document. Then eight copies of another freed request at the same
/// moment, nothing parked: one document again, every answer the sale or `202`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_repeats_of_a_freed_key_at_once_are_one_document() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.set_mode("STOP_MODE").await;
    for idem in ["idem-race", "idem-crowd"] {
        let refused = reg.post(&sale_body(idem)).await;
        assert_eq!(refused.status_and_code(), (503, "NODE_STOP_MODE"));
        assert_eq!(reg.rows_of_key(idem).await, 0);
    }
    reg.set_mode("ONLINE").await;

    reg.probe.park_next();
    let body = sale_body("idem-race");
    let first = {
        let (addr, body) = (reg.addr, body.clone());
        tokio::spawn(async move { post_to(addr, &body).await })
    };
    tokio::time::timeout(Duration::from_secs(10), reg.probe.reached())
        .await
        .expect("the first repeat reached the connection probe");
    let second = {
        let (addr, body) = (reg.addr, body.clone());
        tokio::spawn(async move { post_to(addr, &body).await })
    };
    // The second is answered while the first is parked; were it carried out too, it would wait
    // for the register's lease instead — so it is given time, then the first goes on.
    tokio::time::sleep(Duration::from_millis(500)).await;
    reg.probe.release();
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    assert_eq!(
        (first.status_and_code(), second.status_and_code()),
        ((200, "OK"), (202, "IN_PROGRESS"))
    );
    assert_eq!(reg.docs("SELL").await, 1, "one document for the request");

    let crowd: Vec<_> = (0..8)
        .map(|_| {
            let (addr, body) = (reg.addr, sale_body("idem-crowd"));
            tokio::spawn(async move { post_to(addr, &body).await })
        })
        .collect();
    for one in crowd {
        let answer = one.await.unwrap();
        assert!(
            [(200, "OK"), (202, "IN_PROGRESS")].contains(&answer.status_and_code()),
            "{answer:?}"
        );
    }
    assert_eq!(reg.docs("SELL").await, 2, "one document more");
    reg.stop().await;
}

/// A `503` decided AFTER the document was made (the register stops between the signature and the
/// send) is not touched: the document is `ABORTED`, the row stays `REJECTED`, and the same key —
/// the register selling again — is answered the recorded refusal; a new key is the sale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_again_refusal_after_the_mint_keeps_its_row() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.exec(
        "CREATE TRIGGER stop_after_the_signature AFTER UPDATE OF state ON fiscal_documents \
         WHEN NEW.doc_type = 'SELL' AND NEW.state = 'SIGNED' \
         BEGIN UPDATE node_state SET mode = 'STOP_MODE'; END",
    )
    .await;
    let body = sale_body("idem-minted");
    let first = reg.post(&body).await;
    assert_eq!(first.status_and_code(), (503, "NODE_STOP_MODE"));
    reg.exec("DROP TRIGGER stop_after_the_signature").await;
    reg.set_mode("ONLINE").await;
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE doc_type = 'SELL'")
            .fetch_all(reg.pool())
            .await
            .unwrap();
    assert_eq!(states, ["ABORTED"]);
    assert_eq!(reg.statuses_of_key("idem-minted").await, ["REJECTED"]);
    let again = reg.post(&body).await;
    let asked = reg.ask("idem-minted").await;
    assert_eq!(
        (again.status_and_code(), asked.status_and_code()),
        ((422, "INBOX_REJECTED"), (422, "INBOX_REJECTED"))
    );
    assert_eq!(reg.audit_rows(RELEASED).await, 0, "nothing released");
    served_once_then_replayed(&reg, &sale_body("idem-minted-new"), "SELL").await;
    reg.stop().await;
}

/// The guard itself: a request whose document stands is never freed, even by a refusal decided
/// before the mint. Its row is put back to `NEW` by hand (nothing in the gateway does that) and
/// the write path asked again on a stopped register: refused, the row `REJECTED`, not deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_has_a_document_is_never_freed() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    let body = sale_body("idem-has-document");
    served_once_then_replayed(&reg, &body, "SELL").await;
    sqlx::query("UPDATE ingress_inbox SET status = 'NEW' WHERE idempotency_key = ?")
        .bind("idem-has-document")
        .execute(reg.pool())
        .await
        .unwrap();
    reg.set_mode("STOP_MODE").await;
    let row = inbox::find_by_key(reg.pool(), FN, "idem-has-document")
        .await
        .unwrap()
        .expect("the request's row");
    let refused = reg.write_path.fiscalize(&row).await;
    assert!(
        matches!(
            refused,
            Err(FiscalError::OfflineRefused {
                code: "NODE_STOP_MODE",
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(reg.statuses_of_key("idem-has-document").await, ["REJECTED"]);
    assert_eq!(reg.audit_rows(RELEASED).await, 0);
    reg.stop().await;
}

/// The gateway's own request inside a client's one — the session BEGIN of the first offline sale,
/// here refused `NODE_STOP_MODE` as the register stops under it — keeps its recorded row
/// (its attempts are counted by their rows); the client's request leaves none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gateways_own_refused_request_keeps_its_row() {
    let reg = Register::start(Arc::new(SystemClock), Keys::Loaded, true).await;
    reg.go_offline().await;
    reg.seed_codes("OWN", 5).await;
    reg.exec(
        "CREATE TRIGGER stop_under_the_begin AFTER INSERT ON ingress_inbox \
         WHEN NEW.operation_type = 'OFFLINE_SESSION_BEGIN' \
         BEGIN UPDATE node_state SET mode = 'STOP_MODE'; END",
    )
    .await;
    let refused = reg.post(&sale_body("idem-own")).await;
    assert_eq!(refused.status_and_code(), (503, BEGIN_PENDING));
    let begins: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM ingress_inbox WHERE operation_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .fetch_all(reg.pool())
    .await
    .unwrap();
    assert_eq!(begins, ["REJECTED"], "the BEGIN's refused attempt is kept");
    assert_eq!(reg.audit_rows("STAGE_ACQUIRE_STOP_MODE_REFUSED").await, 1);
    assert_eq!(reg.rows_of_key("idem-own").await, 0);
    reg.stop().await;
}

// ─── the release itself ──────────────────────────────────────────────────────

async fn inbox_row(pool: &SqlitePool, idem: &str) -> InboxRow {
    let payload = r#"{"items":[]}"#;
    let entry = inbox::NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SELL".into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some(hours_ago(0)),
        total_sum_kop: Some(1500),
    };
    match inbox::insert(pool, &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("a fresh inbox row: {other:?}"),
    }
}

async fn statuses_of(pool: &SqlitePool, row: &InboxRow) -> Vec<String> {
    sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
        .bind(&row.request_id[..])
        .fetch_all(pool)
        .await
        .unwrap()
}

fn refusal(row: &InboxRow) -> FiscalError {
    FiscalError::OfflineRefused {
        request_id: row.request_id,
        code: "DPS_UNREACHABLE",
    }
}

/// The release itself: of a row in each inbox status only the `NEW` one is deleted, with ONE
/// Info row keyed by its request id that names the refusal's code and the document type; a
/// `PROCESSING`, `DONE` or `REJECTED` row is never deleted and leaves no row.
#[tokio::test]
async fn the_release_deletes_only_a_new_row_and_records_it_once() {
    let app = boot_app().await;
    let pool = app.db();
    let mut seen = Vec::new();
    let mut new_row = None;
    for status in ["NEW", "PROCESSING", "DONE", "REJECTED"] {
        let row = inbox_row(pool, &format!("idem-release-{status}")).await;
        sqlx::query("UPDATE ingress_inbox SET status = ? WHERE request_id = ?")
            .bind(status)
            .bind(&row.request_id[..])
            .execute(pool)
            .await
            .unwrap();
        release_refused_request(pool, &row, &refusal(&row)).await;
        seen.push((status, statuses_of(pool, &row).await));
        if status == "NEW" {
            new_row = Some(row);
        }
    }
    let kept = |s: &str| vec![s.to_string()];
    assert_eq!(
        seen,
        vec![
            ("NEW", Vec::new()),
            ("PROCESSING", kept("PROCESSING")),
            ("DONE", kept("DONE")),
            ("REJECTED", kept("REJECTED")),
        ],
        "(the status before the release, the statuses after)"
    );
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT entity_id, severity, event_payload_json FROM audit_log WHERE event_type = ?",
    )
    .bind(RELEASED)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let new_row = new_row.unwrap();
    let id_hex: String = sqlx::query_scalar("SELECT lower(hex(?))")
        .bind(&new_row.request_id[..])
        .fetch_one(pool)
        .await
        .unwrap();
    let payload: Value = serde_json::from_str(&rows[0].2).unwrap();
    assert_eq!(
        (
            rows[0].0.as_str(),
            rows[0].1.as_str(),
            payload["code"].as_str(),
            payload["operation_type"].as_str(),
            payload["fiscal_number"].as_str(),
        ),
        (
            id_hex.as_str(),
            "INFO",
            Some("DPS_UNREACHABLE"),
            Some("SELL"),
            Some(FN)
        )
    );
}

/// A release that fails (here a test trigger refuses the delete — as a busy or broken database
/// would) is recorded (`INGRESS_NEW_ROW_RELEASE_FAILED`) and leaves the row `NEW`, as before the
/// change: the inbox reaper then ends it. No release row is written.
#[tokio::test]
async fn a_failed_release_is_recorded_and_leaves_the_row_new() {
    let app = boot_app().await;
    let pool = app.db();
    let row = inbox_row(pool, "idem-release-fails").await;
    sqlx::query(
        "CREATE TRIGGER refuse_the_delete BEFORE DELETE ON ingress_inbox \
         BEGIN SELECT RAISE(ABORT, 'test: the database refuses'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    release_refused_request(pool, &row, &refusal(&row)).await;
    assert_eq!(statuses_of(pool, &row).await, vec!["NEW".to_string()]);
    let failed: Vec<(String, String)> = sqlx::query_as(
        "SELECT severity, event_payload_json FROM audit_log \
         WHERE event_type = 'INGRESS_NEW_ROW_RELEASE_FAILED'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "WARNING");
    assert!(failed[0].1.contains("DPS_UNREACHABLE"), "{}", failed[0].1);
    let released: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(RELEASED)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(released, 0);
}
