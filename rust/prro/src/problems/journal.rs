//! The journal loop: reads the sources, writes the `problems` table.
//!
//! Every read is a plain pool read (no transaction is held across reads); every write a single
//! upsert on `problems` / `gateway_meta`. Nothing here takes a register's write lease, calls
//! the network or signs anything.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use super::decisions::{self, Decision};
use super::store::{self, ts, Occurrence};
use super::{
    safe_code, safe_kind, tally, ProblemClass, Source, KIND_DOC_STUCK, KIND_FAILED_STOP,
    KIND_HELD_DOCUMENT, KIND_INGRESS_REFUSED, KIND_LEDGER_INVARIANT, KIND_NODE_MODE_STUCK,
    KIND_PC_CLOCK_UNVERIFIED, KIND_UNCLEAN_STOP,
};
use crate::runtime::clock_check::ClockCheck;
use crate::services::reconciliation::boot_phase::SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT;
use crate::services::time_budget::Clock;
use crate::services::write_path::error_routing::AuditEvent;

/// `gateway_meta` key: the last audit row the journal has read.
pub const META_AUDIT_POSITION: &str = "problems.audit_position";
/// `gateway_meta` key: the run marker — `running`, `stopped` or `failed`.
pub const META_RUN_STATE: &str = "run.state";
/// `gateway_meta` key: how the previous run ended — `graceful`, `unclean` or `crash`.
pub const META_PREVIOUS_STOP: &str = "run.previous_stop";
/// `gateway_meta` key: the last starts (RFC 3339, JSON array, at most [`MAX_STARTS`]).
pub const META_STARTS: &str = "run.starts";
pub const MAX_STARTS: usize = 100;
/// `gateway_meta` key: the last crash record the journal has read.
pub const META_CRASH_SEEN: &str = "problems.crash_seen";
/// Audit rows read per batch, and batches per tick (history is read in steps).
pub const AUDIT_BATCH: i64 = 2000;
pub const AUDIT_BATCHES_PER_TICK: usize = 10;

/// Document states a document must not rest in (the in-flight ones; `OFFLINE_LOCAL_ACK`
/// legitimately rests while offline and is the drain's).
pub const NON_TERMINAL_STATES: [&str; 8] = [
    "PREPARED",
    "SIGNED",
    "ENCRYPTED",
    "SENDING",
    "SENT",
    "KVT1",
    "KVT2",
    "ERROR_RETRYABLE",
];

/// Register modes that need attention when they last.
pub const WATCHED_MODES: [&str; 5] = [
    "STOP_MODE",
    "BLOCKED",
    "CRYPTO_DEGRADED",
    "GOING_OFFLINE",
    "GOING_ONLINE",
];

/// The kinds whose NEW problem wakes the reporter though it is no defect of ours: they do not pass
/// by themselves, and support has to know of them before the client calls.
const WAKING_KINDS: [&str; 5] = [
    // The register does not sell until a person removes the cause: the tax service refused the
    // session's END, or the cashier's key did not sign it.
    crate::services::offline_sync::session_end::REFUSED_EVENT,
    crate::services::offline_sync::session_end::NOT_SIGNED_EVENT,
    SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT,
    // A document refused `-13` (the register) or `-14` (the cashier's key) — a problem each, by the
    // code.
    AuditEvent::StageSendFnNotRegistered.as_str(),
    crate::services::deregistered::REGISTER_DEREGISTERED,
];

/// The watchdog says nothing about the documents of a register the tax service no longer holds:
/// they rest for good, and its own Critical row says so once.
const NOT_DEREGISTERED_SQL: &str =
    "fiscal_number NOT IN (SELECT n.fiscal_number FROM node_state n WHERE n.mode = 'DEREGISTERED')";

// ── the ledger oracle seam ───────────────────────────────────────────────────────────────────

/// One breach a ledger check found: its kind (a token, e.g. `StuckSending`) and the register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerFinding {
    pub kind: String,
    pub fiscal_number: Option<String>,
}

/// A read-only check of the whole ledger, run by the journal on its tick.
///
/// **Production runs none.** The oracle the tests use (`db::invariant_scan`) is compiled only
/// with `test-support` and describes a ledger AT REST (its quiescence contract): on a serving
/// gateway an in-flight send (`SENDING`), a document between stages or a drain in progress
/// would be reported as breaches. It also walks every register's whole MAC chain (every
/// signed document fetched) each run — linear in the ledger. A production oracle needs an
/// in-flight-aware subset that reads incrementally; this trait is where it plugs in.
#[async_trait::async_trait]
pub trait LedgerCheck: Send + Sync {
    async fn findings(&self, pool: &SqlitePool) -> Result<Vec<LedgerFinding>, String>;
}

/// The test oracle behind the seam: `invariant_scan::scan`, each breach named by its variant.
#[cfg(any(test, feature = "test-support"))]
pub struct InvariantScanCheck;

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl LedgerCheck for InvariantScanCheck {
    async fn findings(&self, pool: &SqlitePool) -> Result<Vec<LedgerFinding>, String> {
        let found = crate::db::invariant_scan::scan(pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(found
            .iter()
            .map(|v| {
                let text = format!("{v:?}");
                let kind: String = text
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                LedgerFinding {
                    kind,
                    fiscal_number: None,
                }
            })
            .collect())
    }
}

// ── the run marker ───────────────────────────────────────────────────────────────────────────

/// At the start of a serving run: when the previous run did not end with a graceful stop,
/// record it ([`KIND_UNCLEAN_STOP`] — the marker still says `running`; [`KIND_FAILED_STOP`] —
/// it says `failed`), then mark this run `running`. Returns the kind recorded.
pub async fn note_start(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    version: &str,
) -> sqlx::Result<Option<&'static str>> {
    let previous = store::meta_get(pool, META_RUN_STATE).await?;
    let kind = match previous.as_deref() {
        Some("running") => Some(KIND_UNCLEAN_STOP),
        Some("failed") => Some(KIND_FAILED_STOP),
        _ => None,
    };
    if let Some(kind) = kind {
        let at = ts(now);
        store::record(
            pool,
            &Occurrence {
                source: Source::Process,
                kind: kind.to_string(),
                code: String::new(),
                fiscal_number: String::new(),
                count: 1,
                first_seen_at: at.clone(),
                last_seen_at: at,
                document_id: None,
            },
            version,
        )
        .await?;
    }
    let previous_stop = match previous.as_deref() {
        Some("running") => Some("unclean"),
        Some("failed") => Some("crash"),
        Some("stopped") => Some("graceful"),
        _ => None,
    };
    match previous_stop {
        Some(p) => store::meta_set(pool, META_PREVIOUS_STOP, p).await?,
        None => {
            sqlx::query("DELETE FROM gateway_meta WHERE key = ?")
                .bind(META_PREVIOUS_STOP)
                .execute(pool)
                .await?;
        }
    }
    let mut starts: Vec<String> = store::meta_get(pool, META_STARTS)
        .await?
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    starts.push(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let excess = starts.len().saturating_sub(MAX_STARTS);
    starts.drain(..excess);
    store::meta_set(
        pool,
        META_STARTS,
        &serde_json::to_string(&starts).unwrap_or_default(),
    )
    .await?;
    store::meta_set(pool, META_RUN_STATE, "running").await?;
    Ok(kind)
}

/// At the end of a serving run: `stopped` after a graceful stop, `failed` when the service
/// stopped because a task failed.
pub async fn note_stop(pool: &SqlitePool, graceful: bool) -> sqlx::Result<()> {
    store::meta_set(
        pool,
        META_RUN_STATE,
        if graceful { "stopped" } else { "failed" },
    )
    .await
}

// ── the journal ──────────────────────────────────────────────────────────────────────────────

/// The watchdog's thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    pub doc_stuck: Duration,
    pub mode_stuck: Duration,
    pub held: Duration,
}

impl Thresholds {
    pub fn from_cfg(cfg: &crate::config::ProblemsCfg) -> Self {
        let (_, d, m, h, _) = cfg.clamped();
        Self {
            doc_stuck: Duration::from_secs(d * 60),
            mode_stuck: Duration::from_secs(m * 60),
            held: Duration::from_secs(h * 60),
        }
    }
}

/// What one tick did (for tests and the log).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickSummary {
    pub recorded: usize,
    pub new_problems: usize,
    pub new_our_defects: usize,
}

type WatchKey = (Source, &'static str, String, String);

/// The journal and what it remembers between ticks.
pub struct Journal {
    pool: SqlitePool,
    thresholds: Thresholds,
    version: String,
    clock: Arc<dyn Clock>,
    clock_check: Option<ClockCheck>,
    ledger_check: Option<Arc<dyn LedgerCheck>>,
    /// Woken when a NEW problem of class "our defect suspected" is recorded, or a new one of a
    /// kind of [`WAKING_KINDS`] — no other kind (the telemetry loop reports soon after one).
    wake: Option<Arc<Notify>>,
    /// Crash records, log call sites, companions, resources (`telemetry`).
    extra: Option<Extra>,
    logs_seen: HashMap<String, u64>,
    /// The resident memory at each tick of the last 24 h (time, bytes), for "grew by N %" —
    /// only the samples taken from the 24th hour of this process's life on.
    memory_history: std::collections::VecDeque<(DateTime<Utc>, u64)>,
    /// When this process's memory was first read. Kept in memory only: a restart (an update
    /// too) starts the count again.
    memory_first_at: Option<DateTime<Utc>>,
    /// Reads the resident memory (bytes); `None` — the process's own
    /// (`telemetry::sysinfo::process_memory`), always so outside the tests.
    memory_reading: Option<Box<dyn Fn() -> Option<u64> + Send + Sync>>,
    refusals_seen: BTreeMap<(String, String), u64>,
    /// Watchdog conditions present at the last tick — a condition counts once per onset.
    active: HashSet<WatchKey>,
    /// Each register's mode and since when this process has seen it.
    modes_seen: HashMap<String, (String, DateTime<Utc>)>,
}

impl Journal {
    pub fn new(pool: SqlitePool, thresholds: Thresholds, clock: Arc<dyn Clock>) -> Self {
        Self {
            pool,
            thresholds,
            version: super::gateway_version(),
            clock,
            clock_check: None,
            ledger_check: None,
            wake: None,
            extra: None,
            logs_seen: HashMap::new(),
            memory_history: std::collections::VecDeque::new(),
            memory_first_at: None,
            memory_reading: None,
            refusals_seen: BTreeMap::new(),
            active: HashSet::new(),
            modes_seen: HashMap::new(),
        }
    }

    pub fn with_clock_check(mut self, check: ClockCheck) -> Self {
        self.clock_check = Some(check);
        self
    }

    pub fn with_ledger_check(mut self, check: Arc<dyn LedgerCheck>) -> Self {
        self.ledger_check = Some(check);
        self
    }

    /// Read crash records, log call sites, companions' heartbeats and the resources too.
    pub fn with_extra(mut self, extra: Extra) -> Self {
        self.extra = Some(extra);
        self
    }

    pub fn with_wake(mut self, wake: Arc<Notify>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Read the resident memory from `read` instead of the process: the tests of the growth
    /// rule play days of a memory that warms up, grows and restarts without allocating it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_memory_reading(
        mut self,
        read: impl Fn() -> Option<u64> + Send + Sync + 'static,
    ) -> Self {
        self.memory_reading = Some(Box::new(read));
        self
    }

    /// Read every source once and record what it found.
    pub async fn tick(&mut self) -> anyhow::Result<TickSummary> {
        let now = self.clock.now_utc();
        let mut found: Vec<Occurrence> = Vec::new();
        self.read_audit(&mut found).await?;
        self.read_refusals(now, &mut found);
        self.watch(now, &mut found).await?;
        self.read_extra(now, &mut found).await?;
        let mut summary = TickSummary::default();
        let mut a_waking_kind_is_new = false;
        for occ in merge(found) {
            let new = store::record(&self.pool, &occ, &self.version).await?;
            summary.recorded += 1;
            if new {
                summary.new_problems += 1;
                if occ.class() == ProblemClass::OurDefect {
                    summary.new_our_defects += 1;
                }
                a_waking_kind_is_new |= WAKING_KINDS.contains(&occ.kind.as_str());
            }
        }
        if summary.new_our_defects > 0 || a_waking_kind_is_new {
            if let Some(wake) = &self.wake {
                wake.notify_one();
            }
        }
        Ok(summary)
    }

    async fn known_registers(&self) -> sqlx::Result<BTreeSet<String>> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT fiscal_number FROM fiscal_number_config")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().collect())
    }

    /// New WARNING / ERROR / CRITICAL audit rows — the send stage's (`STAGE_SEND_*`) among them,
    /// read as the tax service's answers. Its two INFO rows, the intent marker written before
    /// every send and the accepted answer, are never problems; neither is a kind decided to be
    /// none ([`Decision::NotAProblem`]).
    async fn read_audit(&mut self, found: &mut Vec<Occurrence>) -> anyhow::Result<()> {
        let registers = self.known_registers().await?;
        let mut position: i64 = store::meta_get(&self.pool, META_AUDIT_POSITION)
            .await?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        for _ in 0..AUDIT_BATCHES_PER_TICK {
            // Ids are committed in order (one writer at a time): every row up to `top` is
            // visible now, so the position can move to `top` once the rows up to it are read.
            let top: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
                .fetch_one(&self.pool)
                .await?;
            if top <= position {
                break;
            }
            type Row = (
                i64,
                String,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<i64>,
            );
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT audit_id, entity_type, entity_id, event_type, created_at, \
                   CASE WHEN json_valid(event_payload_json) \
                        THEN CAST(json_extract(event_payload_json, '$.code') AS TEXT) END, \
                   CASE WHEN json_valid(event_payload_json) \
                        THEN CAST(json_extract(event_payload_json, '$.dps_code') AS TEXT) END, \
                   CASE WHEN json_valid(event_payload_json) \
                        THEN CAST(json_extract(event_payload_json, '$.error_code') AS TEXT) END, \
                   CASE WHEN json_valid(event_payload_json) \
                        THEN CAST(json_extract(event_payload_json, '$.fiscal_number') AS TEXT) END, \
                   CASE WHEN json_valid(event_payload_json) \
                        THEN CAST(json_extract(event_payload_json, '$.attempt_no') AS INTEGER) END \
                 FROM audit_log \
                 WHERE audit_id > ?1 AND audit_id <= ?2 \
                   AND severity IN ('WARNING','ERROR','CRITICAL') \
                 ORDER BY rowid ASC LIMIT ?3",
            )
            .bind(position)
            .bind(top)
            .bind(AUDIT_BATCH)
            .fetch_all(&self.pool)
            .await?;
            let full = rows.len() as i64 == AUDIT_BATCH;
            for row in &rows {
                let (
                    _,
                    entity_type,
                    entity_id,
                    event_type,
                    created_at,
                    c1,
                    c2,
                    c3,
                    payload_fn,
                    attempt,
                ) = row;
                let Some(kind) = safe_kind(event_type) else {
                    continue;
                };
                if decisions::audit(kind, "") == Some(Decision::NotAProblem) {
                    continue;
                }
                let document_id = if entity_type == "fiscal_document" {
                    parse_document_id(entity_id)
                } else {
                    None
                };
                let mut fiscal_number = if registers.contains(entity_id) {
                    entity_id.clone()
                } else if let Some(f) = payload_fn.as_ref().filter(|f| registers.contains(*f)) {
                    f.clone()
                } else {
                    String::new()
                };
                if fiscal_number.is_empty() {
                    if let Some(doc) = &document_id {
                        fiscal_number = sqlx::query_scalar(
                            "SELECT fiscal_number FROM fiscal_documents WHERE document_id = ?",
                        )
                        .bind(&doc[..])
                        .fetch_optional(&self.pool)
                        .await?
                        .unwrap_or_default();
                    }
                }
                let is_send = kind.starts_with("STAGE_SEND_");
                let (source, code) = if is_send {
                    let code = match (&document_id, attempt) {
                        (Some(doc), Some(n)) => send_code(&self.pool, doc, *n).await?,
                        _ => String::new(),
                    };
                    (Source::Dps, code)
                } else {
                    let code = [c1, c2, c3]
                        .into_iter()
                        .flatten()
                        .find_map(|c| safe_code(c))
                        .unwrap_or("")
                        .to_string();
                    (Source::Audit, code)
                };
                found.push(Occurrence {
                    source,
                    kind: kind.to_string(),
                    code,
                    fiscal_number,
                    count: 1,
                    first_seen_at: created_at.clone(),
                    last_seen_at: created_at.clone(),
                    document_id,
                });
            }
            position = if full {
                rows.last().map_or(top, |r| r.0)
            } else {
                top
            };
            store::meta_set(&self.pool, META_AUDIT_POSITION, &position.to_string()).await?;
            if !full {
                break;
            }
        }
        Ok(())
    }

    fn read_refusals(&mut self, now: DateTime<Utc>, found: &mut Vec<Occurrence>) {
        let totals = tally::totals();
        let at = ts(now);
        for ((fiscal_number, code), grew) in tally::growth(&self.refusals_seen, &totals) {
            found.push(Occurrence {
                source: Source::Refusal,
                kind: KIND_INGRESS_REFUSED.to_string(),
                code,
                fiscal_number,
                count: i64::try_from(grew).unwrap_or(i64::MAX),
                first_seen_at: at.clone(),
                last_seen_at: at.clone(),
                document_id: None,
            });
        }
        self.refusals_seen = totals;
    }

    /// The watchdog, the PC clock's "could not be checked" and the ledger seam — each
    /// condition recorded once per onset.
    async fn watch(
        &mut self,
        now: DateTime<Utc>,
        found: &mut Vec<Occurrence>,
    ) -> anyhow::Result<()> {
        let mut present: HashMap<WatchKey, Option<Vec<u8>>> = HashMap::new();

        // Documents resting in a non-terminal state — but not a `SENT` one that waits for the tax
        // service's late answer and has said so (its own Warning row, class "the tax service"):
        // one case, one problem. Without that row it is recorded: nothing else in the journal
        // would name it.
        let cutoff = ts(now - chrono::Duration::from_std(self.thresholds.doc_stuck)?);
        let states = NON_TERMINAL_STATES
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(",");
        let stuck: Vec<(String, String, Vec<u8>)> = sqlx::query_as(&format!(
            "SELECT fiscal_number, state, document_id FROM fiscal_documents \
             WHERE state IN ({states}) AND updated_at <= ? \
               AND NOT (state = 'SENT' AND EXISTS (SELECT 1 FROM audit_log a \
                        WHERE a.entity_type = 'fiscal_document' \
                          AND a.entity_id = lower(hex(fiscal_documents.document_id)) \
                          AND a.event_type = ?)) \
               AND {NOT_DEREGISTERED_SQL} \
             ORDER BY updated_at ASC, document_id ASC LIMIT 500"
        ))
        .bind(&cutoff)
        .bind(SENT_DOCUMENT_WAITS_ANSWER_BEHIND_EVENT)
        .fetch_all(&self.pool)
        .await?;
        for (fiscal_number, state, doc) in stuck {
            let Some(state) = safe_code(&state).map(str::to_string) else {
                continue;
            };
            present
                .entry((Source::Watchdog, KIND_DOC_STUCK, state, fiscal_number))
                .or_insert(Some(doc));
        }

        // Registers resting in a mode that needs attention.
        let modes: Vec<(String, String)> =
            sqlx::query_as("SELECT fiscal_number, mode FROM node_state")
                .fetch_all(&self.pool)
                .await?;
        let mode_limit = chrono::Duration::from_std(self.thresholds.mode_stuck)?;
        for (fiscal_number, mode) in modes {
            let since = match self.modes_seen.get(&fiscal_number) {
                Some((seen, since)) if *seen == mode => *since,
                _ => {
                    self.modes_seen
                        .insert(fiscal_number.clone(), (mode.clone(), now));
                    now
                }
            };
            if WATCHED_MODES.contains(&mode.as_str()) && now - since >= mode_limit {
                present.insert(
                    (Source::Watchdog, KIND_NODE_MODE_STUCK, mode, fiscal_number),
                    None,
                );
            }
        }

        // Documents held for the operator's decision.
        let held_cutoff = ts(now - chrono::Duration::from_std(self.thresholds.held)?);
        let held: Vec<(String, Vec<u8>)> = sqlx::query_as(&format!(
            "SELECT fiscal_number, document_id FROM delivery_reservation \
             WHERE state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY' \
               AND updated_at <= ? AND {NOT_DEREGISTERED_SQL} \
             ORDER BY updated_at ASC, reservation_id ASC LIMIT 500"
        ))
        .bind(&held_cutoff)
        .fetch_all(&self.pool)
        .await?;
        for (fiscal_number, doc) in held {
            present
                .entry((
                    Source::Watchdog,
                    KIND_HELD_DOCUMENT,
                    String::new(),
                    fiscal_number,
                ))
                .or_insert(Some(doc));
        }

        // The PC clock could not be checked several times in a row.
        if let Some(check) = &self.clock_check {
            if check.status().unverified() {
                present.insert(
                    (
                        Source::Watchdog,
                        KIND_PC_CLOCK_UNVERIFIED,
                        String::new(),
                        String::new(),
                    ),
                    None,
                );
            }
        }

        // Companions, memory, disk, database size.
        if let Some(extra) = self.extra.clone() {
            use crate::telemetry::companions::{component_token, read_all, Seen};
            for seen in read_all(&extra.companions_dir, now) {
                match seen {
                    Seen::Ok { companion, .. }
                        if crate::telemetry::companions::is_problem(&companion) =>
                    {
                        present.insert(
                            (
                                Source::Companion,
                                super::KIND_COMPANION_STALE,
                                component_token(&companion.component),
                                String::new(),
                            ),
                            None,
                        );
                    }
                    Seen::Ok { .. } => {}
                    // Unreadable this cycle: no new data — never a problem.
                    Seen::NoData(_) => {}
                }
            }
            let resource =
                |kind: &'static str| (Source::Resource, kind, String::new(), String::new());
            let rss = match &self.memory_reading {
                Some(read) => read(),
                None => crate::telemetry::sysinfo::process_memory().rss,
            };
            if let Some(rss) = rss {
                // "Grew by N %" compares the memory now with the oldest sample of the last 24 h,
                // when that one is at least 23 h old. Only a sample of a process that has lived
                // a day is kept for it: a gateway warms up over its first hours (seen: 21 MB
                // just started, 32 MB warm — half again by warm-up alone, 23 h after every
                // start). So the problem is possible from the 47th hour after a start on and
                // means growth after the warm-up. The limit in megabytes holds from the first
                // sample.
                let started = *self.memory_first_at.get_or_insert(now);
                if now - started >= chrono::Duration::hours(24) {
                    self.memory_history.push_back((now, rss));
                }
                while self
                    .memory_history
                    .front()
                    .is_some_and(|(t, _)| now - *t > chrono::Duration::hours(24))
                {
                    self.memory_history.pop_front();
                }
                if rss > extra.memory_limit_bytes {
                    present.insert(resource(super::KIND_MEMORY_HIGH), None);
                }
                if let Some((t0, first)) = self.memory_history.front() {
                    let grown = rss.saturating_sub(*first).saturating_mul(100) / (*first).max(1);
                    if now - *t0 >= chrono::Duration::hours(23)
                        && grown > extra.memory_growth_percent
                    {
                        present.insert(resource(super::KIND_MEMORY_GROWTH), None);
                    }
                }
            }
            if let (_, Some(free)) = crate::telemetry::sysinfo::volume(&extra.db_path) {
                if free < extra.disk_free_min_bytes {
                    present.insert(resource(super::KIND_DISK_LOW), None);
                }
            }
            if crate::telemetry::sysinfo::file_size(&extra.db_path)
                .is_some_and(|b| b > extra.db_max_bytes)
            {
                present.insert(resource(super::KIND_DB_LARGE), None);
            }
        }

        // The ledger oracle, when one is plugged in.
        if let Some(check) = &self.ledger_check {
            match check.findings(&self.pool).await {
                Ok(findings) => {
                    for f in findings {
                        let Some(kind) = token_any(&f.kind) else {
                            continue;
                        };
                        present.insert(
                            (
                                Source::Ledger,
                                KIND_LEDGER_INVARIANT,
                                kind,
                                f.fiscal_number.unwrap_or_default(),
                            ),
                            None,
                        );
                    }
                }
                Err(e) => tracing::warn!(
                    target: "prro::problems",
                    error = %e,
                    "ledger check failed; nothing recorded from it this tick"
                ),
            }
        }

        let at = ts(now);
        for (key, doc) in &present {
            if !self.active.contains(key) {
                found.push(Occurrence {
                    source: key.0,
                    kind: key.1.to_string(),
                    code: key.2.clone(),
                    fiscal_number: key.3.clone(),
                    count: 1,
                    first_seen_at: at.clone(),
                    last_seen_at: at.clone(),
                    document_id: doc.clone(),
                });
            }
        }
        self.active = present.into_keys().collect();
        Ok(())
    }
}

/// What the journal reads beyond the ledger (`telemetry`): crash records, log call sites,
/// companions' heartbeats, memory / disk / database size.
#[derive(Debug, Clone)]
pub struct Extra {
    pub crashes_dir: std::path::PathBuf,
    pub companions_dir: std::path::PathBuf,
    pub db_path: std::path::PathBuf,
    pub memory_limit_bytes: u64,
    pub memory_growth_percent: u64,
    pub disk_free_min_bytes: u64,
    pub db_max_bytes: u64,
}

impl Extra {
    pub fn from_cfg(cfg: &crate::config::AppConfig) -> Self {
        let p = &cfg.problems;
        Self {
            crashes_dir: crate::telemetry::crash::crashes_dir_for(&cfg.database.db_path),
            companions_dir: cfg.telemetry.companions_dir.clone().unwrap_or_else(|| {
                crate::telemetry::companions::default_dir(&cfg.database.db_path)
            }),
            db_path: cfg.database.db_path.clone(),
            memory_limit_bytes: p.memory_mb.max(64) * 1024 * 1024,
            memory_growth_percent: p.memory_growth_percent.max(10),
            disk_free_min_bytes: p.disk_free_min_gb * 1024 * 1024 * 1024,
            db_max_bytes: p.db_max_gb.max(1) * 1024 * 1024 * 1024,
        }
    }
}

impl Journal {
    /// New crash records and the log call sites that fired since the last tick.
    async fn read_extra(
        &mut self,
        now: DateTime<Utc>,
        found: &mut Vec<Occurrence>,
    ) -> anyhow::Result<()> {
        let Some(extra) = self.extra.clone() else {
            return Ok(());
        };
        let seen = store::meta_get(&self.pool, META_CRASH_SEEN).await?;
        let mut last = None;
        for (name, record) in crate::telemetry::crash::read_records(&extra.crashes_dir) {
            if seen.as_deref().is_some_and(|s| name.as_str() <= s) {
                continue;
            }
            let at = chrono::DateTime::parse_from_rfc3339(&record.at)
                .map(|t| ts(t.with_timezone(&Utc)))
                .unwrap_or_else(|_| ts(now));
            found.push(Occurrence {
                source: Source::Crash,
                kind: super::KIND_PANIC.to_string(),
                code: record
                    .location
                    .as_deref()
                    .and_then(super::safe_location)
                    .unwrap_or_default(),
                fiscal_number: String::new(),
                count: 1,
                first_seen_at: at.clone(),
                last_seen_at: at,
                document_id: None,
            });
            last = Some(name);
        }
        if let Some(name) = last {
            store::meta_set(&self.pool, META_CRASH_SEEN, &name).await?;
        }
        let at = ts(now);
        for site in crate::telemetry::logs::snapshot() {
            let key = format!("{}|{}", site.target, site.location);
            let before = self.logs_seen.get(&key).copied().unwrap_or(0);
            if site.count > before {
                found.push(Occurrence {
                    source: Source::Log,
                    kind: if site.level == "ERROR" {
                        super::KIND_LOG_ERROR
                    } else {
                        super::KIND_LOG_WARN
                    }
                    .to_string(),
                    code: super::safe_location(&site.location).unwrap_or_default(),
                    fiscal_number: String::new(),
                    count: i64::try_from(site.count - before).unwrap_or(i64::MAX),
                    first_seen_at: at.clone(),
                    last_seen_at: at.clone(),
                    document_id: None,
                });
                self.logs_seen.insert(key, site.count);
            }
        }
        Ok(())
    }
}

/// A finding's kind as a code token: `StuckSending` → `STUCK_SENDING`.
fn token_any(kind: &str) -> Option<String> {
    let mut out = String::new();
    for (i, c) in kind.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
    }
    safe_code(&out).map(str::to_string)
}

/// The tax service's answer code of a send attempt: its status code, else its outcome kind.
async fn send_code(pool: &SqlitePool, document_id: &[u8], attempt_no: i64) -> sqlx::Result<String> {
    let row: Option<(Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT server_status_code, outcome_kind FROM transport_trace \
         WHERE document_id = ? AND attempt_no = ?",
    )
    .bind(document_id)
    .bind(attempt_no)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some((Some(code), _)) => code.to_string(),
        Some((None, Some(kind))) => kind,
        _ => String::new(),
    })
    .map(|c| safe_code(&c).unwrap_or("").to_string())
}

/// A document id from an audit row's `entity_id`: `DocumentId(<uuid>)`, a bare uuid or 32 hex
/// digits.
pub fn parse_document_id(entity_id: &str) -> Option<Vec<u8>> {
    let inner = entity_id
        .trim()
        .strip_prefix("DocumentId(")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(entity_id.trim());
    if let Ok(u) = uuid::Uuid::parse_str(inner) {
        return Some(u.as_bytes().to_vec());
    }
    None
}

/// Sightings of the same problem on the same register within one tick, as one.
fn merge(found: Vec<Occurrence>) -> Vec<Occurrence> {
    let mut by_key: BTreeMap<(Source, String, String, String), Occurrence> = BTreeMap::new();
    for occ in found {
        let key = (
            occ.source,
            occ.kind.clone(),
            occ.code.clone(),
            occ.fiscal_number.clone(),
        );
        match by_key.get_mut(&key) {
            Some(acc) => {
                acc.count = acc.count.saturating_add(occ.count);
                if occ.first_seen_at < acc.first_seen_at {
                    acc.first_seen_at = occ.first_seen_at;
                }
                if occ.last_seen_at >= acc.last_seen_at {
                    acc.last_seen_at = occ.last_seen_at;
                    if occ.document_id.is_some() {
                        acc.document_id = occ.document_id;
                    }
                }
            }
            None => {
                by_key.insert(key, occ);
            }
        }
    }
    by_key.into_values().collect()
}

/// Run the journal every `interval` until the shutdown watch flips. A failed tick is logged
/// and the next one runs: this loop never ends on its own (the supervisor would take that
/// for a dead loop and stop the service).
pub fn spawn_loop(
    mut journal: Journal,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return Ok(());
                    }
                }
                _ = ticker.tick() => {
                    if let Err(e) = journal.tick().await {
                        tracing::warn!(
                            target: "prro::problems",
                            error = %e,
                            "problem journal tick failed; the next tick runs as usual"
                        );
                    }
                }
            }
        }
    })
}
