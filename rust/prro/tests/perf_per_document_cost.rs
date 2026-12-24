//! **The cost of ONE document must not grow with the register's history** (bd PRRO_GATE-xbc).
//!
//! A replay of real traffic measured ~55 documents/s on a fresh ledger and ~6/s at ~29 000
//! documents, CPU-bound: statements on the per-document path walked the whole register. A
//! register that has worked for a year must not get slower every day.
//!
//! The stand is the production path minus the socket: the ingress handler (`handle_command` —
//! policy, convert, the inbox) over the production write-path binding
//! (`production_write_path_with_clock` — the per-FN gate, `inline::run`, every stage) with a
//! stub tax service that accepts everything. The history is seeded straight into the ledger
//! (closed shifts of 200 documents, each one issued `ACK`, a consistent chain and
//! `node_state`), so 50 000 documents take a second instead of an hour.
//!
//! Every statement sqlx runs is captured from its `sqlx::query` tracing event (SQL text,
//! elapsed, rows returned) while a window is open, and `EXPLAIN QUERY PLAN` is asked of it.
//!
//! - [`no_statement_on_the_per_document_path_reads_the_whole_ledger`] — the regression pin
//!   (always on, a second): no plan of any captured statement scans `fiscal_documents` or
//!   searches it by the register alone. It names the offending statement and its plan.
//! - [`per_document_cost_curve`] (`#[ignore]`, run on demand) prints the curve: shift open,
//!   receipt (split at the tax-service calls), Z and offline receipt at 1k / 10k / 50k
//!   documents, the costliest statements, and the plan of every statement they ran.
//!   `cargo nextest run -p prro --features test-support --locked --test perf_per_document_cost --run-ignored only --no-capture`
//!   (`PERF_LEDGER_SIZES=1000,10000,50000` and `PERF_RECEIPTS=20` override the defaults).
//!
//! Statements outside `fiscal_documents` that still read their table's whole history are
//! printed as `WALKS` by the curve but not pinned (offline_sessions; see bd PRRO_GATE-xbc).

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sqlx::{Row, SqlitePool};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, Protocol};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::handle_command;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;

use common::det_signing_ctx_for;

const FN: &str = "4000000001";
const CASHIER: &str = "perf-cashier";
const DRIVER: &str = "drv-perf";
/// Documents per seeded historical shift (SHIFT_OPEN, 198 SELL, Z_REPORT).
const PER_SHIFT: i64 = 200;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── statement capture ─────────────────────────────────────────────────────

/// One statement sqlx ran: its SQL, how long it took (prepare → last row) and the rows it
/// returned.
#[derive(Clone, Debug)]
struct Stmt {
    sql: String,
    elapsed_secs: f64,
    rows_returned: u64,
}

static RECORDING: AtomicBool = AtomicBool::new(false);
static CAPTURED: Mutex<Vec<Stmt>> = Mutex::new(Vec::new());

/// A layer that sees only `sqlx::query` events (every other callsite is disabled, so the
/// stand's own logging costs nothing) and keeps them while [`RECORDING`] is on.
struct SqlCapture;

impl<S: tracing::Subscriber> Layer<S> for SqlCapture {
    fn register_callsite(
        &self,
        meta: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if meta.target() == "sqlx::query" {
            tracing::subscriber::Interest::always()
        } else {
            tracing::subscriber::Interest::never()
        }
    }

    fn enabled(&self, meta: &tracing::Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        meta.target() == "sqlx::query"
    }

    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" || !RECORDING.load(Ordering::SeqCst) {
            return;
        }
        let mut v = StmtVisitor::default();
        event.record(&mut v);
        // sqlx puts the whole SQL in `db.statement` when it differs from the summary, and
        // leaves `db.statement` empty when the summary IS the whole SQL.
        let sql = if v.statement.trim().is_empty() {
            v.summary
        } else {
            v.statement.trim().to_string()
        };
        CAPTURED.lock().unwrap().push(Stmt {
            sql,
            elapsed_secs: v.elapsed_secs,
            rows_returned: v.rows_returned,
        });
    }
}

#[derive(Default)]
struct StmtVisitor {
    summary: String,
    statement: String,
    elapsed_secs: f64,
    rows_returned: u64,
}

impl Visit for StmtVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "summary" => self.summary = value.to_string(),
            "db.statement" => self.statement = value.to_string(),
            _ => {}
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "elapsed_secs" {
            self.elapsed_secs = value;
        }
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "rows_returned" {
            self.rows_returned = value;
        }
    }
    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

/// Install the capture as the process's global subscriber (sqlx runs each SQLite connection
/// on its own worker thread, so a thread-local default would miss every statement).
fn install_capture() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let subscriber = tracing_subscriber::registry().with(SqlCapture);
        tracing::subscriber::set_global_default(subscriber)
            .expect("one global subscriber per test process");
    });
}

fn start_recording() {
    CAPTURED.lock().unwrap().clear();
    RECORDING.store(true, Ordering::SeqCst);
}

fn stop_recording() -> Vec<Stmt> {
    RECORDING.store(false, Ordering::SeqCst);
    std::mem::take(&mut *CAPTURED.lock().unwrap())
}

/// `EXPLAIN QUERY PLAN` of `sql` (parameters left unbound — the plan does not depend on
/// them: no `sqlite_stat*` tables exist, the gateway never runs `ANALYZE`). Asked of the main
/// database first, of the secure one when the main one has no such table.
async fn explain(main: &SqlitePool, secure: &SqlitePool, sql: &str) -> Vec<String> {
    let q = format!("EXPLAIN QUERY PLAN {sql}");
    let mut last_error = String::new();
    for pool in [main, secure] {
        match sqlx::query(&q).persistent(false).fetch_all(pool).await {
            Ok(rows) => return rows.iter().map(|r| r.get::<String, _>("detail")).collect(),
            Err(e) => last_error = e.to_string(),
        }
    }
    vec![format!("<no plan: {last_error}>")]
}

/// Does this plan read a table's whole history? Any `SCAN` of a table (with or without an
/// index — `SCAN t USING INDEX i` walks all of `i`), an `AUTOMATIC` index (built from a scan
/// of the table, for every execution), or a search of `fiscal_documents` keyed on the register
/// alone (`ux_fd_fn_lnd` / `ix_fd_fn_lnd` with `(fiscal_number=?)` and no bound on `lnd`),
/// which visits every document the register ever issued unless the statement stops early.
fn plan_walks_ledger(plan: &[String]) -> bool {
    plan.iter().any(|line| plan_line_walks(line))
}

fn plan_line_walks(line: &str) -> bool {
    let l = line.trim();
    let full_scan =
        l.starts_with("SCAN ") && !l.starts_with("SCAN CONSTANT ROW") && !l.starts_with("SCAN (");
    let automatic = l.contains("AUTOMATIC");
    let register_walk = (l.contains("INDEX ux_fd_fn_lnd ") || l.contains("INDEX ix_fd_fn_lnd "))
        && l.ends_with("(fiscal_number=?)");
    full_scan || automatic || register_walk
}

// ─── the stub tax service ────────────────────────────────────────────────────

/// Accepts every document: `send_chk` → a fresh fiscal number, `last_chk` → that number with
/// KVT1 evidence. Remembers when each call arrived, for the stage split.
#[derive(Default)]
struct AcceptAll {
    seq: AtomicUsize,
    last_sfn: Mutex<String>,
    sent_at: Mutex<Option<Instant>>,
    last_at: Mutex<Option<Instant>>,
}

#[async_trait]
impl DpsChannel for AcceptAll {
    async fn send_chk(&self, _envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        *self.sent_at.lock().unwrap() = Some(Instant::now());
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        let sfn = format!("PERF-SFN-{n}");
        *self.last_sfn.lock().unwrap() = sfn.clone();
        Ok(CheckAck {
            id: sfn,
            id_sign: vec![],
            data_sign: vec![],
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
        *self.last_at.lock().unwrap() = Some(Instant::now());
        Ok(CheckAck {
            id: self.last_sfn.lock().unwrap().clone(),
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
        })
    }

    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("perf stub: no ping".into()))
    }

    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Err(DpsError::Transport("perf stub: no status".into()))
    }

    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("perf stub: no operator list".into()))
    }

    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("perf stub: no offline codes".into()))
    }
}

// ─── the stand ─────────────────────────────────────────────────────────────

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

/// Wall time of one command, split at the tax-service calls: before the send (handler,
/// inbox, acquire, sign), from the send to the `last_chk` (the send stage), and from the
/// `last_chk` to the answer (finalize).
#[derive(Clone, Copy, Debug)]
struct Timing {
    total: Duration,
    pre_wire: Duration,
    send: Duration,
    finalize: Duration,
}

struct Stand {
    app: App,
    write_path: Arc<dyn WritePathEntry>,
    dps: Arc<AcceptAll>,
    idem: AtomicUsize,
    /// The next receipt's excise stamp number.
    stamp: AtomicUsize,
    _dir: tempfile::TempDir,
}

impl Stand {
    /// A booted gateway with one register whose ledger already holds `history` issued
    /// documents (a multiple of [`PER_SHIFT`]) in closed shifts; node `ONLINE`, shift
    /// `CLOSED`, `next_lnd` / the chain seed / `next_z_report_number` consistent with it.
    async fn new(history: i64) -> Self {
        assert_eq!(history % PER_SHIFT, 0, "history is whole shifts");
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("perf.db");
        let db = db_path.display().to_string().replace('\\', "/");
        let toml_text = format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\n\
             listen = \"127.0.0.1:8444\"\n"
        );
        let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
            .await
            .unwrap();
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
                key_path: "/tmp/perf.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
        // What `admin add-fn` seeds: the tax groups (А = 20 % …) and the payment forms
        // (1 = cash …) the receipts below use.
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
            .await
            .unwrap();
        let dps = Arc::new(AcceptAll::default());
        let registry = BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            dps.clone() as Arc<dyn DpsChannel>,
            &FixtureLoader,
        )
        .await
        .unwrap();
        seed_history(app.db(), history).await;
        let write_path = production_write_path_with_clock(
            app.clone(),
            Arc::new(registry),
            Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(
                "2026-06-09T12:30:00Z",
            )),
        );
        Self {
            app,
            write_path,
            dps,
            idem: AtomicUsize::new(0),
            stamp: AtomicUsize::new(1),
            _dir: dir,
        }
    }

    async fn run(&self, command_type: &str, payload: &str) -> Timing {
        let n = self.idem.fetch_add(1, Ordering::SeqCst);
        let cmd: CanonicalCommand = serde_json::from_str(&format!(
            r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}",
                "idempotency_key":"perf-{n}","cashier_id":"{CASHIER}","department":null,
                "return_check_number":null,"payload":{payload}}}"#
        ))
        .unwrap();
        *self.dps.sent_at.lock().unwrap() = None;
        *self.dps.last_at.lock().unwrap() = None;
        let t0 = Instant::now();
        let r = handle_command(
            &cmd,
            FN,
            DriverId::new(DRIVER).unwrap(),
            Protocol::Rest,
            self.app.db(),
            self.app.db_secure(),
            &*self.write_path,
        )
        .await;
        let t1 = Instant::now();
        if r.http_status != 200 {
            let audit: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT event_type, event_payload_json FROM audit_log \
                 ORDER BY audit_id DESC LIMIT 6",
            )
            .fetch_all(self.app.db())
            .await
            .unwrap();
            panic!("{command_type} must be issued: {r:?}\nlatest audit rows: {audit:#?}");
        }
        // An offline document never reaches the tax service: all of it is "before the wire".
        let sent = self.dps.sent_at.lock().unwrap().unwrap_or(t1);
        let last = self.dps.last_at.lock().unwrap().unwrap_or(t1);
        Timing {
            total: t1 - t0,
            pre_wire: sent - t0,
            send: last - sent,
            finalize: t1 - last,
        }
    }

    /// The link is down: an open offline session for the register (opened at the stand's
    /// clock, so no time budget is spent), the node `OFFLINE`, and `codes` unused offline
    /// codes after the ones the register already has.
    async fn go_offline(&self, codes: i64) {
        let pool = self.app.db();
        let session = prro::db::models::ids::OfflineSessionId::new();
        sqlx::query(
            "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
             VALUES (?, ?, 'OPEN', '2026-06-09T12:29:00Z')",
        )
        .bind(prro::db::types::DbOfflineSessionId(session))
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE node_state SET mode = 'OFFLINE', current_offline_session_id = ? \
             WHERE fiscal_number = ?",
        )
        .bind(prro::db::types::DbOfflineSessionId(session))
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE s(k) AS ( \
                 SELECT COALESCE((SELECT MAX(code_lnd) FROM offline_codes WHERE fiscal_number = ?1), 0) + 1 \
                 UNION ALL SELECT k + 1 FROM s \
                 WHERE k < COALESCE((SELECT MAX(code_lnd) FROM offline_codes WHERE fiscal_number = ?1), 0) + ?2) \
             INSERT INTO offline_codes (fiscal_number, code_lnd, dps_code) \
             SELECT ?1, k, 'PERF-' || k FROM s",
        )
        .bind(FN)
        .bind(codes)
        .execute(pool)
        .await
        .unwrap();
    }

    /// One pass of the online convergence tick for the register (the supervisor runs it
    /// periodically; on an idle register it only reads).
    async fn convergence_tick(&self) {
        let sign_ctx = det_signing_ctx_for(CASHIER);
        let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
        let view = prro::services::reconciliation::RuntimeView {
            dps: &*self.dps,
            signing_ctx: &sign_ctx,
            fn_sign: &fn_sign,
        };
        prro::services::reconciliation::online_convergence::run_tick_for_fn(
            self.app.db(),
            &view,
            FN,
        )
        .await
        .unwrap();
    }

    async fn shift_open(&self) -> Timing {
        self.run(
            "SHIFT_OPEN",
            r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#,
        )
        .await
    }

    /// A receipt whose line carries a fresh excise stamp, so every receipt also looks its stamp up
    /// in the stamp ledger and writes its mark (migration 055) — the plan pin sees those
    /// statements too.
    async fn sell(&self) -> Timing {
        let stamp = format!("PERF{:06}", self.stamp.fetch_add(1, Ordering::SeqCst));
        self.run(
            "SELL",
            &format!(
                r#"{{"direction":"SALE",
                    "goods":[{{"name":"Bread","quantity_milli":1000,"price_kopecks":10000,
                              "tax_group_1":1,"tax_group_2":0,"article_code":42,
                              "excise_stamps":["{stamp}"]}}],
                    "payments":[{{"type":"CASH","amount_kopecks":10000}}],
                    "totals":{{"sale_kopecks":10000,"return_kopecks":0}}}}"#
            ),
        )
        .await
    }

    async fn z_report(&self) -> Timing {
        self.run(
            "Z_REPORT",
            r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#,
        )
        .await
    }

    async fn close(self) {
        self.app.db().close().await;
        self.app.db_secure().close().await;
    }
}

/// `history` issued documents in `history / PER_SHIFT` closed shifts, lnd `1..=history`, the
/// chain linked (`previous_hash` of lnd `i` = `unsigned_xml_sha256` of lnd `i-1`), and
/// `node_state` exactly where the live flow would leave it after the last Z.
async fn seed_history(pool: &SqlitePool, history: i64) {
    let shifts = history / PER_SHIFT;
    let mut tx = pool.begin().await.unwrap();
    if shifts > 0 {
        sqlx::query(
            "WITH RECURSIVE s(k) AS (SELECT 1 UNION ALL SELECT k + 1 FROM s WHERE k < ?1) \
             INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, opened_at, \
                                 closed_at, cash_balance_kop, opened_by_cashier_id) \
             SELECT CAST(printf('S%015d', k) AS BLOB), ?2, k, 'CLOSED', 'ONLINE', \
                    '2025-01-01T08:00:00Z', '2025-01-01T20:00:00Z', 0, ?3 FROM s",
        )
        .bind(shifts)
        .bind(FN)
        .bind(CASHIER)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < ?1) \
             INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, shift_id, lnd, \
                 doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                 server_fiscal_no, server_fiscal_date, total_sum_kop, payload_json, \
                 payload_sha256_canonical, source_sha256, unsigned_xml_sha256, previous_hash, \
                 z_report_number, signed_by_cashier_id, submission_attempted_at) \
             SELECT CAST(printf('D%015d', i) AS BLOB), CAST(printf('R%015d', i) AS BLOB), ?2, \
                 CAST(printf('S%015d', (i - 1) / ?3 + 1) AS BLOB), i, \
                 CASE WHEN (i - 1) % ?3 = 0 THEN 'SHIFT_OPEN' \
                      WHEN i % ?3 = 0 THEN 'Z_REPORT' ELSE 'SELL' END, \
                 'ACK', 'b', 't', 'ONLINE', '2025-01-01T12:00:00Z', 'HIST-' || i, \
                 '2025-01-01T12:00:00Z', \
                 CASE WHEN (i - 1) % ?3 = 0 OR i % ?3 = 0 THEN NULL ELSE 10000 END, ?4, \
                 CAST(printf('P%031d', i) AS BLOB), CAST(printf('P%031d', i) AS BLOB), \
                 CAST(printf('U%031d', i) AS BLOB), \
                 CASE WHEN i = 1 THEN NULL ELSE CAST(printf('U%031d', i - 1) AS BLOB) END, \
                 CASE WHEN i % ?3 = 0 THEN i / ?3 ELSE NULL END, ?5, '2025-01-01T12:00:00Z' \
             FROM s",
        )
        .bind(history)
        .bind(FN)
        .bind(PER_SHIFT)
        .bind(
            r#"{"items":[{"code":"42","name":"Bread","price_kop":10000,"quantity_thousandths":1000,"sum_kop":10000}],"payments":[{"name":"Готівка","sum_kop":10000,"type_code":"0"}]}"#,
        )
        .bind(CASHIER)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    let seed: Option<Vec<u8>> = (history > 0).then(|| format!("U{history:031}").into_bytes());
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
             backend_profile_id, transport_profile_id, last_known_unsigned_xml_sha256, \
             next_z_report_number) \
         VALUES (?, 'ONLINE', 'CLOSED', NULL, ?, 'b', 't', ?, ?)",
    )
    .bind(FN)
    .bind(history + 1)
    .bind(seed)
    .bind(shifts + 1)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

// ─── the curve ─────────────────────────────────────────────────────────────

fn ledger_sizes() -> Vec<i64> {
    std::env::var("PERF_LEDGER_SIZES")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().parse().expect("PERF_LEDGER_SIZES: integers"))
                .collect()
        })
        .unwrap_or_else(|| vec![1_000, 10_000, 50_000])
}

fn receipts() -> usize {
    std::env::var("PERF_RECEIPTS")
        .ok()
        .map(|s| s.parse().expect("PERF_RECEIPTS: integer"))
        .unwrap_or(20)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[s.len() / 2]
}

/// Per distinct statement: (SQL, count, total seconds, rows returned), costliest first.
fn by_statement(stmts: &[Stmt]) -> Vec<(String, usize, f64, u64)> {
    let mut m: BTreeMap<String, (usize, f64, u64)> = BTreeMap::new();
    for s in stmts {
        let e = m.entry(s.sql.clone()).or_default();
        e.0 += 1;
        e.1 += s.elapsed_secs;
        e.2 += s.rows_returned;
    }
    let mut v: Vec<_> = m.into_iter().map(|(k, (c, t, r))| (k, c, t, r)).collect();
    v.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap());
    v
}

fn one_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn short(sql: &str, n: usize) -> String {
    one_line(sql).chars().take(n).collect()
}

/// The curve: one register, N issued documents of history, then a shift opened and receipts
/// issued through the real path, each one timed; then the Z. Prints the table, the stage
/// split of a receipt, the costliest statements and (on the largest ledger) the plan of every
/// statement the receipts and the Z ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark: run on demand (see the module doc)"]
async fn per_document_cost_curve() {
    install_capture();
    let sizes = ledger_sizes();
    let k = receipts();
    let largest = *sizes.iter().max().unwrap();
    let mut table = Vec::new();
    for &n in &sizes {
        let stand = Stand::new(n).await;
        start_recording();
        let open = stand.shift_open().await;
        let open_stmts = stop_recording();
        for _ in 0..3 {
            stand.sell().await; // warm the statement caches
        }
        let (mut walls, mut pre_wire, mut send, mut finalize) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        start_recording();
        for _ in 0..k {
            let t = stand.sell().await;
            walls.push(ms(t.total));
            pre_wire.push(ms(t.pre_wire));
            send.push(ms(t.send));
            finalize.push(ms(t.finalize));
        }
        let sell_stmts = stop_recording();
        start_recording();
        let z_first = stand.z_report().await;
        let z_stmts = stop_recording();
        // A Z closes the shift, so it is timed once per shift: two more short shifts, and the
        // median of the three (one sample is at the mercy of the page cache).
        let mut zs = vec![ms(z_first.total)];
        for _ in 0..2 {
            stand.shift_open().await;
            stand.sell().await;
            zs.push(ms(stand.z_report().await.total));
        }
        let z = Duration::from_secs_f64(median(&zs) / 1000.0);
        // The offline lane: a new shift, the link down, receipts issued locally.
        stand.shift_open().await;
        stand.go_offline(k as i64 + 5).await;
        stand.sell().await; // warm
        let mut offline = Vec::new();
        start_recording();
        for _ in 0..k {
            offline.push(ms(stand.sell().await.total));
        }
        let offline_stmts = stop_recording();
        let per = |v: &[Stmt], div: usize| {
            v.iter().map(|s| s.elapsed_secs).sum::<f64>() * 1000.0 / div as f64
        };
        table.push((
            n,
            ms(open.total),
            mean(&walls),
            median(&walls),
            mean(&pre_wire),
            mean(&send),
            mean(&finalize),
            per(&sell_stmts, k),
            ms(z),
            per(&z_stmts, 1),
            mean(&offline),
            per(&offline_stmts, k),
        ));
        for (what, stmts, top) in [
            ("receipts", &sell_stmts, 8),
            ("the Z", &z_stmts, 8),
            ("offline receipts", &offline_stmts, 6),
        ] {
            eprintln!(
                "\n=== ledger {n}: costliest statements of {what} (count, total ms, rows) ==="
            );
            for (sql, c, t, r) in by_statement(stmts).into_iter().take(top) {
                eprintln!("{c:>4} {:>9.2}ms {r:>8}  {}", t * 1000.0, short(&sql, 170));
            }
        }
        if n == largest {
            let mut all: Vec<String> = Vec::new();
            for v in [&open_stmts, &sell_stmts, &z_stmts, &offline_stmts] {
                all.extend(v.iter().map(|s| s.sql.clone()));
            }
            all.sort();
            all.dedup();
            eprintln!(
                "\n=== plans of the {} distinct statements (open, receipt, Z, offline receipt), ledger {n} ===",
                all.len()
            );
            for sql in &all {
                let plan = explain(stand.app.db(), stand.app.db_secure(), sql).await;
                let mark = if plan_walks_ledger(&plan) {
                    "WALKS"
                } else {
                    "  ok "
                };
                eprintln!("[{mark}] {}", short(sql, 400));
                for line in &plan {
                    eprintln!("          {line}");
                }
            }
        }
        stand.close().await;
    }
    eprintln!(
        "\n ledger | open | receipt mean | median | pre-wire | send | finalize | SQL/receipt | Z | Z SQL | offline receipt | its SQL"
    );
    for (n, open, mean_ms, med, pw, s, f, sql, z, zsql, off, offsql) in &table {
        eprintln!(
            "{n:>7} | {open:>7.2}ms | {mean_ms:>7.2}ms | {med:>7.2}ms | {pw:>7.2}ms | {s:>5.2}ms | {f:>5.2}ms | {sql:>7.2}ms | {z:>7.2}ms | {zsql:>7.2}ms | {off:>7.2}ms | {offsql:>7.2}ms"
        );
    }
}

// ─── the plan pin ────────────────────────────────────────────────────────────

/// The tables whose whole history the per-document path must never read: the ledger and the
/// excise stamp ledger (migration 055 — one row per stamp ever sold or returned, every register).
const LEDGER_TABLES: &[&str] = &["fiscal_documents", "excise_stamp_marks"];

/// The names a statement gives the ledger tables ([`LEDGER_TABLES`]): each table itself and every
/// alias it is introduced under (`fiscal_documents fd`, `excise_stamp_marks AS m`). The plan names
/// a table by its alias.
fn ledger_names(sql: &str) -> Vec<String> {
    const NOT_AN_ALIAS: &[&str] = &[
        "WHERE", "JOIN", "INNER", "LEFT", "CROSS", "ON", "SET", "ORDER", "GROUP", "LIMIT", "UNION",
        "VALUES", "INDEXED", "NOT", "USING", "AS", "(", ")",
    ];
    let words: Vec<&str> = sql
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|w| !w.is_empty())
        .collect();
    let mut names: Vec<String> = LEDGER_TABLES.iter().map(|t| t.to_string()).collect();
    for (i, w) in words.iter().enumerate() {
        if !LEDGER_TABLES.contains(w) {
            continue;
        }
        let mut j = i + 1;
        if words.get(j).is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
            j += 1;
        }
        if let Some(alias) = words.get(j) {
            let upper = alias.to_ascii_uppercase();
            if !NOT_AN_ALIAS.contains(&upper.as_str())
                && alias.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                names.push(alias.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// The plan lines of `plan` that read a WHOLE ledger ([`LEDGER_TABLES`]): a `SCAN` of it (bare,
/// or `USING [COVERING] INDEX` — a walk of the whole index), an `AUTOMATIC` index on it (built by
/// a scan, every execution), a search keyed on the register alone through `ux_fd_fn_lnd` /
/// `ix_fd_fn_lnd` — every document the register ever issued — or a search of the stamp ledger
/// keyed on the scope alone (`ix_esm_scope_stamp` without the stamp — every stamp ever sold).
fn ledger_walks(sql: &str, plan: &[String]) -> Vec<String> {
    let names = ledger_names(sql);
    plan.iter()
        .filter(|line| {
            let l = line.trim();
            let on_ledger = names.iter().any(|n| {
                let scan = l.starts_with(&format!("SCAN {n}"))
                    && (l.len() == 5 + n.len() || l[5 + n.len()..].starts_with(' '));
                let automatic = l.starts_with(&format!("SEARCH {n} ")) && l.contains("AUTOMATIC");
                scan || automatic
            });
            let register_walk = (l.contains("INDEX ux_fd_fn_lnd ")
                || l.contains("INDEX ix_fd_fn_lnd "))
                && l.ends_with("(fiscal_number=?)");
            let scope_walk = l.contains("INDEX ix_esm_scope_stamp ") && l.ends_with("(scope=?)");
            on_ledger || register_walk || scope_walk
        })
        .cloned()
        .collect()
}

/// **The plan pin (bd PRRO_GATE-xbc).** Every statement the per-document path runs — the
/// ingress handler and the write path for a shift open, online receipts, a Z and offline
/// receipts, plus the convergence tick the supervisor runs between them — is captured, and
/// none of their plans may read the whole ledger: no `SCAN` of `fiscal_documents`, no automatic
/// index on it, no search of it keyed on the register alone. (A newest-first `ORDER BY lnd DESC
/// LIMIT 1` lookup would also show as a register-keyed search while stopping at the first row;
/// none runs on this path today — if one is added, it is a reviewed exception here, not a
/// silent pass.)
///
/// The plan does not depend on how many documents the ledger holds (no `ANALYZE`, no
/// statistics), so a small ledger is enough and the test is cheap; the curve above shows what
/// a walk costs at 50 000 documents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_statement_on_the_per_document_path_reads_the_whole_ledger() {
    install_capture();
    let stand = Stand::new(2 * PER_SHIFT).await;
    let mut stmts = Vec::new();
    start_recording();
    stand.shift_open().await;
    stand.sell().await;
    stand.sell().await;
    stand.convergence_tick().await;
    stand.z_report().await;
    stand.shift_open().await;
    stmts.extend(stop_recording());
    // The BEGIN, two sales, and the two codes the close reserve keeps (PRRO_GATE-03el).
    stand.go_offline(5).await;
    start_recording();
    stand.sell().await;
    stand.sell().await;
    stmts.extend(stop_recording());

    let mut distinct: Vec<String> = stmts.into_iter().map(|s| s.sql).collect();
    distinct.sort();
    distinct.dedup();
    assert!(
        distinct.len() > 50,
        "the capture saw the path ({} statements)",
        distinct.len()
    );
    assert!(
        distinct
            .iter()
            .any(|s| one_line(s).contains("'ERROR_RETRYABLE') AND (? IS NULL OR document_id != ?)")),
        "the capture saw the D5 gate"
    );
    // The receipts carry stamps: the stamp ledger's look-up and its marks were planned too.
    for (what, needle) in [
        ("look-up", "FROM excise_stamp_marks m"),
        ("marks", "INSERT OR IGNORE INTO excise_stamp_marks"),
    ] {
        assert!(
            distinct.iter().any(|s| one_line(s).contains(needle)),
            "the capture saw the stamp ledger's {what}"
        );
    }
    let mut offenders = Vec::new();
    for sql in &distinct {
        let plan = explain(stand.app.db(), stand.app.db_secure(), sql).await;
        let walks = ledger_walks(sql, &plan);
        if !walks.is_empty() {
            offenders.push(format!(
                "{}\n      {}",
                one_line(sql),
                walks.join("\n      ")
            ));
        }
    }
    stand.close().await;
    assert!(
        offenders.is_empty(),
        "{} statement(s) on the per-document path read the whole ledger:\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}
