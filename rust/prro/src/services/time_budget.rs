//! T3 (RULING 3) — document-derived offline/shift time budgets + the ONE
//! injected control-flow clock.
//!
//! Three budgets, ALL derived from durable rows (never from in-memory
//! wall-clock state) so they survive restart/crash by construction:
//!
//!   1. **24h shift duration** — `now − SHIFT_OPEN.business_ts` of the FN's open
//!      shift (`fiscal_documents WHERE shift_id = ? AND doc_type = 'SHIFT_OPEN'`).
//!      `shifts.opened_at` is a dead column (never stamped by the live write
//!      path), so the SHIFT_OPEN doc's `business_ts` is the durable open anchor
//!      (NOT NULL for both online and offline opens).
//!   2. **36h continuous offline session** — `now − offline_sessions.opened_at`
//!      of the FN's current OPEN session.
//!   3. **168h cumulative offline / calendar month** — RECOMPUTED-ON-READ by
//!      summing each offline session's `[opened_at, closed_at)` overlap with the
//!      current calendar month in Kyiv (Europe/Kyiv — a legal limit of a Ukrainian
//!      register; `calendar_month_bounds`), plus the still-open session's
//!      `[opened_at, now)`, PLUS every gap between two consecutive sessions in
//!      which no receipt was registered online (Order 317, section V, point 10 —
//!      owner's ruling 2026-12-16; [`gaps_between_sessions`],
//!      [`ONLINE_RECEIPT_DOC_TYPES`]). No mutable counter, no schema column, no
//!      migration.
//!
//! RULING 3.1/3.6: document business timestamps are the durable INPUTS; the ONE
//! injected [`Clock`] provides `now`. RULING 3.6 clock discipline: a backwards
//! clock input MUST NOT produce a negative budget or fail-open — every elapsed
//! computation clamps at zero.
//!
//! The pure calculation (elapsed/overlap/admission) takes durable timestamps as
//! inputs. The DB reader [`compute_budgets_for_fn`] reads the durable rows and
//! applies the injected [`Clock`]; the `run_staged` enforcement gate + the
//! supervisor auto-Z ticker + tests all read the SAME `Clock` seam
//! (RULING 3.4/3.6). Reads only (pure SQLite SELECTs — no crypto/network,
//! INV-1 safe).

use chrono::{DateTime, Datelike, TimeZone, Utc};
use chrono_tz::Europe::Kiev;
use sqlx::SqlitePool;

// ─── budget thresholds (INV-08 / INV-09 / INV-10, LEGAL_INVARIANTS.md) ───

/// 24h continuous shift duration (INV — LEGAL_INVARIANTS.md "24h shift limit").
pub const SHIFT_MAX_SECONDS: i64 = 24 * 3600;
/// The shift age from which the register's status warns that the 24 h limit is near
/// (`register_health::attention` → `SHIFT_DURATION_LIMIT_NEAR`); refuses nothing.
pub const SHIFT_DURATION_NEAR_SECONDS: i64 = 23 * 3600;
/// 36h continuous offline session (INV-09).
pub const OFFLINE_SESSION_MAX_SECONDS: i64 = 36 * 3600;
/// 168h cumulative offline per calendar month (INV-10).
pub const OFFLINE_MONTH_MAX_SECONDS: i64 = 168 * 3600;

// ─── the ONE injected control-flow clock (RULING 3.6 / W5-1) ───

/// The single injected control-flow clock. Prod reads system UTC; tests inject a
/// [`FixedClock`] so the three budgets + the auto-Z ticker + the cert-gate all
/// advance deterministically. RULING 3.6: "one injected control-flow clock
/// drives admission/accumulation/auto-Z/cert-gate".
///
/// Deliberately trivial (`now_utc`) — document business timestamps remain the
/// durable inputs; this only supplies "now".
pub trait Clock: Send + Sync {
    fn now_utc(&self) -> DateTime<Utc>;

    /// The monotonic clock beside it — what a running service counts a term by; setting the
    /// computer's clock does not move it.
    fn monotonic(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

/// Production clock — system UTC.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Test clock — a fixed, injectable instant. Available in all builds (not
/// test-gated) so integration tests + the fuzzer's future `Op::AdvanceClock`
/// (RAGE W5) read the SAME seam. Cheap + `Copy`.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    now: DateTime<Utc>,
}

impl FixedClock {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self { now }
    }
    /// Build from an RFC-3339 string (test ergonomics). Panics on a malformed
    /// literal — tests pass constants, so a bad literal is a test bug.
    pub fn from_rfc3339(s: &str) -> Self {
        Self::new(
            DateTime::parse_from_rfc3339(s)
                .unwrap_or_else(|e| panic!("FixedClock::from_rfc3339({s:?}): {e}"))
                .with_timezone(&Utc),
        )
    }
    pub fn advance(&self, seconds: i64) -> Self {
        Self::new(self.now + chrono::Duration::seconds(seconds))
    }
}

impl Clock for FixedClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.now
    }
}

// ─── pure elapsed / overlap computation (clamped; RULING 3.6) ───

/// Parse a durable business/session timestamp into UTC. Returns `None`
/// on a malformed value — the caller treats an unparseable anchor as
/// "no budget can be computed" (tracking is best-effort; enforcement is
/// fail-open ONLY for a genuinely-absent anchor, never for a backwards clock).
///
/// Two stored forms are read:
/// - RFC 3339 — what the gateway writes from Rust (`opened_at`, `business_ts`,
///   and `offline_sessions.closed_at` since it is stamped from Rust);
/// - SQLite's `CURRENT_TIMESTAMP` form `YYYY-MM-DD HH:MM:SS`, which is UTC — the
///   form `offline_sessions.closed_at` was stamped in by SQL before that. Rows
///   already written so on an installation must read as the instants they are:
///   unread, a CLOSED session's `closed_at` became `None` = "still open", and the
///   month recompute counted the session up to `now` for ever.
pub fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.with_timezone(&Utc));
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|n| n.and_utc())
}

/// Non-negative elapsed seconds from `start` to `now`, CLAMPED at zero.
///
/// RULING 3.6: a backwards clock (`now < start`) yields `0`, never a negative
/// budget and never fail-open (a `0` budget is under every limit → tracking is
/// benign, enforcement does not fire, the auto-Z boundary is not falsely
/// crossed). This is the load-bearing clamp for the backwards-clock pin.
pub fn elapsed_seconds_clamped(start: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    (now - start).num_seconds().max(0)
}

/// Overlap (seconds) of the half-open interval `[start, end)` with the calendar
/// month in Kyiv that contains `now`. Used to recompute the 168h monthly
/// accumulator from durable session rows without a stored counter.
///
/// - `end == None` means the session is still open → clamp the end to `now`.
/// - All arithmetic clamps at zero (a row entirely outside the month, or a
///   backwards clock, contributes 0).
pub fn month_overlap_seconds(
    start: DateTime<Utc>,
    end: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> i64 {
    let (m_start, m_next) = calendar_month_bounds(now);
    let seg_start = start.max(m_start);
    let seg_end = end.unwrap_or(now).min(m_next);
    (seg_end - seg_start).num_seconds().max(0)
}

/// `[first-of-month 00:00:00 Kyiv, first-of-next-month 00:00:00 Kyiv)`, as UTC instants, for
/// the Kyiv calendar month containing `now`.
///
/// The 168 h limit is a legal one for a Ukrainian register, so its month is the calendar month
/// in Kyiv (Europe/Kyiv, summer / winter time included) — the same zone the document time
/// (`stage_sign::format_kyiv_local`) and the scheduled Z (`scheduled_z::last_due_at`) use. A
/// month starts at 21:00 or 22:00 UTC of the previous day. Midnight is never inside Kyiv's
/// summer / winter change (03:00 / 04:00 on the last Sunday of March / October), so the
/// first-of-month instant is always a single one; `earliest` is only the defensive read.
fn calendar_month_bounds(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let local = now.with_timezone(&Kiev);
    let (y, m) = (local.year(), local.month());
    let midnight_of_first = |y: i32, m: u32| -> DateTime<Utc> {
        Kiev.with_ymd_and_hms(y, m, 1, 0, 0, 0)
            .earliest()
            .expect("the first of a month at 00:00 exists in Kyiv")
            .with_timezone(&Utc)
    };
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (midnight_of_first(y, m), midnight_of_first(ny, nm))
}

/// A single durable offline-session interval feeding the monthly recompute.
/// `opened_at` / `closed_at` are the strings from `offline_sessions`, read by
/// [`parse_ts`] (RFC 3339, or a legacy SQLite-form `closed_at`).
#[derive(Debug, Clone)]
pub struct SessionInterval {
    pub opened_at: String,
    /// The session's END as stored ([`session_end`]): `closed_at` of a CLOSED
    /// session, `aborted_at` of an ABORTED one. `None` (or an unreadable value)
    /// = still open, clamped to `now` by the recompute.
    pub closed_at: Option<String>,
}

/// The end of an offline session for the monthly recompute, from its row:
///
/// - `OPENING` / `OPEN` / `DRAINING` — still open: `None` (counted up to `now`);
/// - `CLOSED` — `closed_at`;
/// - `ABORTED` — `closed_at` (never stamped on ABORTED — operator pin), else
///   `aborted_at` (migration 047); a row aborted before 047 with no
///   `OFFLINE_SESSION_ABORTED` audit row to backfill from (none is known) ends at
///   `opened_at` + [`OFFLINE_SESSION_MAX_SECONDS`] — the conservative bound;
/// - any other state — `None` (counted as open).
///
/// A stored value that does not parse is passed through and counts as open
/// (never looser, invariant #5).
pub fn session_end(
    state: &str,
    opened_at: &str,
    closed_at: Option<String>,
    aborted_at: Option<String>,
) -> Option<String> {
    match state {
        "CLOSED" => closed_at,
        "ABORTED" => closed_at.or(aborted_at).or_else(|| {
            parse_ts(opened_at).map(|opened| {
                (opened + chrono::Duration::seconds(OFFLINE_SESSION_MAX_SECONDS)).to_rfc3339()
            })
        }),
        _ => None,
    }
}

/// Sum the calendar-month overlap of every session interval (RULING 3.1 monthly
/// accumulator, recomputed-on-read). Unparseable `opened_at` rows are skipped
/// (best-effort tracking). Result is CLAMPED ≥ 0 by construction.
pub fn month_offline_seconds(intervals: &[SessionInterval], now: DateTime<Utc>) -> i64 {
    intervals
        .iter()
        .filter_map(|iv| {
            let start = parse_ts(&iv.opened_at)?;
            let end = iv.closed_at.as_deref().and_then(parse_ts);
            Some(month_overlap_seconds(start, end, now))
        })
        .sum()
}

// ─── the gaps between offline sessions (Order 317, section V, point 10) ───

/// The documents whose ONLINE registration on the tax service interrupts the offline count
/// between two sessions: the receipts — a sale, a return and a cash advance (EPZ). Point 10
/// speaks of a "розрахунковий документ" registered "в режимі онлайн-обміну"; the gateway reads
/// that conservatively (owner's ruling 2026-12-16): a shift open, a Z report, service cash in /
/// out, a session's own start / end documents, the delivery of offline documents, a code request
/// and a probe do NOT interrupt it. "Registered online" = issued online (`fs_mode = 'ONLINE'`, no
/// offline number), with the tax service's number, and accepted (`SENT`…`ACK`); placed in the
/// gap by its `business_ts`.
pub const ONLINE_RECEIPT_DOC_TYPES: &str = "'SELL','RETURN','CASH_ADVANCE_EPZ'";

/// A gap between two consecutive offline sessions of a register: `[end of one, start of the
/// next)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// The gaps between consecutive offline sessions (ordered by start), each clamped to `now`.
/// Point 10 counts a gap from an "end of offline" to the next "start of offline": so there is
/// none after the LAST session (a gap still open is not yet a gap — it is counted once the next
/// session starts) and none after a session with no readable end (it is counted as open up to
/// `now` already). Overlapping sessions leave no gap.
pub fn gaps_between_sessions(intervals: &[SessionInterval], now: DateTime<Utc>) -> Vec<Gap> {
    let mut spans: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = intervals
        .iter()
        .filter_map(|iv| {
            Some((
                parse_ts(&iv.opened_at)?,
                iv.closed_at.as_deref().and_then(parse_ts),
            ))
        })
        .collect();
    spans.sort();
    spans
        .windows(2)
        .filter_map(|pair| {
            let start = pair[0].1?;
            let end = pair[1].0.min(now);
            (end > start).then_some(Gap { start, end })
        })
        .collect()
}

/// Was a receipt registered online for `fiscal_number` inside `gap`? (See
/// [`ONLINE_RECEIPT_DOC_TYPES`].) A `business_ts` SQLite cannot read counts as no receipt — the
/// gap is then counted (never looser).
async fn online_receipt_in(
    pool: &SqlitePool,
    fiscal_number: &str,
    gap: Gap,
) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type IN ({ONLINE_RECEIPT_DOC_TYPES}) \
           AND fs_mode = 'ONLINE' AND offline_fiscal_no IS NULL \
           AND server_fiscal_no IS NOT NULL AND state IN ('SENT','KVT1','KVT2','ACK') \
           AND julianday(business_ts) >= julianday(?) AND julianday(business_ts) < julianday(?))"
    );
    let found: i64 = sqlx::query_scalar(&sql)
        .bind(fiscal_number)
        .bind(gap.start.to_rfc3339())
        .bind(gap.end.to_rfc3339())
        .fetch_one(pool)
        .await?;
    Ok(found != 0)
}

// ─── per-budget enforcement toggle set (RULING 3.3, config-driven) ───

/// Which budgets ENFORCE (refuse new fiscal ops over-budget). Tracking is
/// ALWAYS on (RULING 3.2) regardless of these flags; only refusal is toggled.
/// Defaults ON (RULING 3.3). Auto-Z is UNCONDITIONAL (RULING 3.4) and does NOT
/// consult these flags.
#[derive(Debug, Clone, Copy)]
pub struct EnforcementToggles {
    pub shift_24h: bool,
    pub session_36h: bool,
    pub month_168h: bool,
}

impl Default for EnforcementToggles {
    fn default() -> Self {
        Self {
            shift_24h: true,
            session_36h: true,
            month_168h: true,
        }
    }
}

/// Which budget (if any) is over-limit AND enforced — the admission decision for
/// a NEW ordinary fiscal op. `None` ⇒ admit. Close-path ops are filtered by the
/// caller BEFORE reaching here (the legal close path is never blocked —
/// RULING 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetRefusal {
    Shift24h,
    Session36h,
    Month168h,
}

/// The over-budget admission verdict for an ordinary op, given the three
/// computed budgets + the enforcement toggles.
///
/// A budget of `None` (no anchor / not applicable — e.g. no open offline
/// session) never refuses. Shift is checked first (it is the widest wedge — a
/// 24h shift traps everything), then session, then month.
pub fn admission_refusal(
    shift_seconds: Option<i64>,
    session_seconds: Option<i64>,
    month_seconds: Option<i64>,
    toggles: EnforcementToggles,
) -> Option<BudgetRefusal> {
    if toggles.shift_24h && shift_seconds.is_some_and(|s| s >= SHIFT_MAX_SECONDS) {
        return Some(BudgetRefusal::Shift24h);
    }
    if toggles.session_36h && session_seconds.is_some_and(|s| s >= OFFLINE_SESSION_MAX_SECONDS) {
        return Some(BudgetRefusal::Session36h);
    }
    if toggles.month_168h && month_seconds.is_some_and(|s| s >= OFFLINE_MONTH_MAX_SECONDS) {
        return Some(BudgetRefusal::Month168h);
    }
    None
}

impl BudgetRefusal {
    /// Stable HTTP-facing refusal code (the `OfflineRefused` → 503 family in
    /// `write_path::inline_map::codes`).
    pub fn code(self) -> &'static str {
        match self {
            BudgetRefusal::Shift24h => "SHIFT_DURATION_LIMIT_EXCEEDED",
            BudgetRefusal::Session36h => "OFFLINE_SESSION_LIMIT_EXCEEDED",
            BudgetRefusal::Month168h => "OFFLINE_MONTH_LIMIT_EXCEEDED",
        }
    }
}

// ─── DB-backed budget reader (RULING 3.1/3.2, tracking ALWAYS on) ───

/// The three document-derived budgets for an FN at a given `now`, in seconds.
/// `None` = no anchor / not applicable (e.g. no open shift → `shift_seconds`
/// None; no open offline session → `session_seconds` None). Computed
/// unconditionally (tracking is ALWAYS on — RULING 3.2); enforcement + auto-Z
/// consume these separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// `now − SHIFT_OPEN.business_ts` of the FN's current open shift (24h limit).
    pub shift_seconds: Option<i64>,
    /// `now − opened_at` of the FN's current OPEN offline session (36h limit).
    pub session_seconds: Option<i64>,
    /// Cumulative offline seconds this calendar month, recomputed from
    /// `offline_sessions` and the gaps between them with no receipt registered online
    /// (168h limit). Always `Some` (0 when no sessions).
    pub month_seconds: Option<i64>,
}

/// Read the durable rows for `fiscal_number` and compute the three budgets at
/// `clock.now_utc()`. Pure SQLite reads (INV-1: no crypto/network); safe to call
/// from the write-path admission gate (on the caller's held FN lease) and from
/// the supervisor ticker. Read errors propagate `sqlx::Error` — the caller
/// decides fail-closed (admission) vs log-and-skip (ticker).
///
/// Shift anchor: the SHIFT_OPEN doc's `business_ts` for the FN's
/// `node_state.current_shift_id`. `shifts.opened_at` is a dead column (never
/// stamped by the live write path — verified), so the doc is authoritative.
pub async fn compute_budgets_for_fn(
    pool: &SqlitePool,
    clock: &dyn Clock,
    fiscal_number: &str,
) -> Result<Budgets, sqlx::Error> {
    let now = clock.now_utc();

    // (1) 24h shift — the SHIFT_OPEN business_ts of the FN's current shift.
    let shift_open_business_ts: Option<String> = sqlx::query_scalar(
        // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and this query is
        // scoped to a single shift of one `fiscal_number`, so `lnd` is unique here.
        "SELECT fd.business_ts \
         FROM fiscal_documents fd \
         JOIN node_state ns ON ns.current_shift_id = fd.shift_id \
         WHERE ns.fiscal_number = ? AND fd.doc_type = 'SHIFT_OPEN' \
         ORDER BY fd.lnd ASC LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?
    .flatten();
    let shift_seconds = shift_open_business_ts
        .as_deref()
        .and_then(parse_ts)
        .map(|start| elapsed_seconds_clamped(start, now));

    // (2) 36h continuous offline session — the FN's current OPEN session.
    let session_opened_at: Option<String> = sqlx::query_scalar(
        "SELECT opened_at FROM offline_sessions \
         WHERE fiscal_number = ? AND state = 'OPEN' LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    let session_seconds = session_opened_at
        .as_deref()
        .and_then(parse_ts)
        .map(|start| elapsed_seconds_clamped(start, now));

    // (3) 168h/calendar-month — recompute from every offline session row.
    // The end per `session_end`: CLOSED → closed_at, ABORTED → aborted_at;
    // OPENING/OPEN/DRAINING are still open → clamped to `now` by
    // month_overlap_seconds.
    let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT state, opened_at, closed_at, aborted_at FROM offline_sessions \
         WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    let intervals: Vec<SessionInterval> = rows
        .into_iter()
        .map(
            |(state, opened_at, closed_at, aborted_at)| SessionInterval {
                closed_at: session_end(&state, &opened_at, closed_at, aborted_at),
                opened_at,
            },
        )
        .collect();
    // (3b) Plus the gaps between consecutive sessions with no receipt registered online in
    // them (Order 317, V.10), each by its overlap with this month. A gap wholly before the
    // month counts nothing here, so it is not asked about.
    let (month_start, _) = calendar_month_bounds(now);
    let mut gap_seconds = 0;
    for gap in gaps_between_sessions(&intervals, now) {
        if gap.end <= month_start || online_receipt_in(pool, fiscal_number, gap).await? {
            continue;
        }
        gap_seconds += month_overlap_seconds(gap.start, Some(gap.end), now);
    }
    let month_seconds = Some(month_offline_seconds(&intervals, now) + gap_seconds);

    Ok(Budgets {
        shift_seconds,
        session_seconds,
        month_seconds,
    })
}

/// Does the monthly limit bar `fiscal_number` from working OFFLINE now — the limit enforced
/// (`toggles.month_168h`) and the month's offline time at 168 h or more? THE predicate of entering
/// offline: the automatic entry (`auto_entry::enter`) and the operator's go-offline
/// (`admin::refuse_go_offline_past_month_limit`) both ask it. The limit is on offline work: an
/// ONLINE register keeps selling online whatever the month says (`inline::enforce_time_budgets`).
pub async fn offline_month_used_up(
    pool: &SqlitePool,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> Result<bool, sqlx::Error> {
    if !toggles.month_168h {
        return Ok(false);
    }
    Ok(compute_budgets_for_fn(pool, clock, fiscal_number)
        .await?
        .month_seconds
        .is_some_and(|used| used >= OFFLINE_MONTH_MAX_SECONDS))
}

impl Budgets {
    /// The over-budget admission verdict for a NEW ordinary op given the
    /// per-budget enforcement toggles (RULING 3.3). `None` ⇒ admit.
    pub fn admission_refusal(&self, toggles: EnforcementToggles) -> Option<BudgetRefusal> {
        admission_refusal(
            self.shift_seconds,
            self.session_seconds,
            self.month_seconds,
            toggles,
        )
    }

    /// Whether the 24h shift budget has reached its boundary — the UNCONDITIONAL
    /// auto-Z trigger (RULING 3.4). Independent of every enforcement toggle.
    pub fn shift_over_24h(&self) -> bool {
        self.shift_seconds.is_some_and(|s| s >= SHIFT_MAX_SECONDS)
    }
}

/// The T3 policy inputs threaded into the write-path admission point: the ONE
/// injected clock (RULING 3.6) + the per-budget enforcement toggles
/// (RULING 3.3). Bundled so the many-arg `run` / `run_staged` gain a single
/// param. Built from `App` config (`SystemClock` + config toggles) in prod; a
/// `FixedClock` + explicit toggles in tests.
#[derive(Clone, Copy)]
pub struct TimeBudgetGate<'a> {
    pub clock: &'a dyn Clock,
    pub toggles: EnforcementToggles,
    /// The automatic entry into OFFLINE on an outage
    /// (`services::offline_sync::auto_entry`). `None` — off: nothing probes, nothing
    /// changes. Only the production binding turns it on, from config.
    pub auto_entry: Option<crate::services::offline_sync::auto_entry::AutoEntry<'a>>,
    /// The register's loaded operator keys, so an offline session BEGIN that opens a session
    /// inside an open shift is signed with the SHIFT OPENER's key, whoever's document opens
    /// the session (E11 / E11b — `inline::begin_signer`). `None`: the BEGIN is signed with
    /// the request's own key, as before. Only the production binding sets it.
    pub register_keys: Option<&'a crate::runtime::bindings::OperatorBindings>,
    /// The App's marks of the registers whose lost code-request answer is worth asking the tax
    /// service about before the next ONLINE document
    /// (`offline_code_replenish::settle_before_document`). `None`: the step is off. The two
    /// production callers of `inline::run` (the ingress binding, the automatic Z) set it.
    pub unsettled_codes: Option<&'a crate::runtime::fn_gate::UnsettledCodesMarks>,
    /// The offline time limits config lifts (the emergency regime), for the once-per-crossing
    /// audit row (`offline_regime::record_crossings`). None lifted by default — a gate without
    /// a policy (`system_gate`) records nothing even though it enforces nothing. Only the
    /// production binding sets it, from config.
    pub lifted: crate::services::offline_regime::LiftedLimits,
    /// TEMPORARY (design "a new shift during a long outage", slice 2; slice 6 removes it) — the
    /// switch of the test-only seam `write_path::shift_beside_closing`: closed by default, and
    /// in a build without `test-support` it holds nothing and the seam answers `false`.
    pub beside_closing: crate::services::write_path::shift_beside_closing::BesideClosingSwitch,
    /// What a refusal "try again later" (503) that minted no document does with the request's
    /// inbox row (`write_path::refused_key`). `Recorded` by default; only the ingress binding
    /// frees the key, and the write path's own sub-runs put `Recorded` back.
    pub try_again_key: crate::services::write_path::refused_key::TryAgainKey,
}

impl<'a> TimeBudgetGate<'a> {
    pub fn new(clock: &'a dyn Clock, toggles: EnforcementToggles) -> Self {
        Self {
            clock,
            toggles,
            auto_entry: None,
            register_keys: None,
            unsettled_codes: None,
            lifted: Default::default(),
            beside_closing: Default::default(),
            try_again_key: Default::default(),
        }
    }

    /// The same gate for a request of the ingress: a refusal "try again later" that minted no
    /// document frees the request's key (see `try_again_key`).
    pub fn with_try_again_key_freed(mut self) -> Self {
        self.try_again_key = crate::services::write_path::refused_key::TryAgainKey::Freed;
        self
    }

    /// The same gate for a request the write path makes itself inside another one (a session
    /// BEGIN, the offline re-issue): every refusal keeps its row (see `try_again_key`).
    pub fn for_the_gateways_own_request(mut self) -> Self {
        self.try_again_key = crate::services::write_path::refused_key::TryAgainKey::Recorded;
        self
    }

    /// The same gate with the slice-2 seam OPEN: an offline shift open beside a shift closing in
    /// the offline drain is admitted (`write_path::shift_beside_closing`). `test-support` builds
    /// only.
    #[cfg(feature = "test-support")]
    pub fn with_shift_open_beside_closing(mut self) -> Self {
        self.beside_closing =
            crate::services::write_path::shift_beside_closing::BesideClosingSwitch::opened();
        self
    }

    /// The same gate recording the crossings of the limits config lifts (see `lifted`).
    pub fn with_lifted_limits(
        mut self,
        lifted: crate::services::offline_regime::LiftedLimits,
    ) -> Self {
        self.lifted = lifted;
        self
    }

    /// The same gate with the register's loaded keys at hand (see `register_keys`).
    pub fn with_register_keys(
        mut self,
        keys: &'a crate::runtime::bindings::OperatorBindings,
    ) -> Self {
        self.register_keys = Some(keys);
        self
    }

    /// The same gate settling a lost code-request answer before an online document (see
    /// `unsettled_codes`).
    pub fn with_unsettled_codes(
        mut self,
        marks: &'a crate::runtime::fn_gate::UnsettledCodesMarks,
    ) -> Self {
        self.unsettled_codes = Some(marks);
        self
    }

    /// The same gate with the automatic offline entry turned on.
    pub fn with_auto_entry(
        mut self,
        auto_entry: crate::services::offline_sync::auto_entry::AutoEntry<'a>,
    ) -> Self {
        self.auto_entry = Some(auto_entry);
        self
    }
}

/// A `'static` [`TimeBudgetGate`] with time-budget enforcement DISABLED — the
/// NO-POLICY gate for call sites that drive `inline::run` / stages directly
/// without threading a config (existing write-path unit/integration tests and
/// the fuzzer interpreter, which seed backdated fixture `business_ts` values and
/// predate T3; and the offline drain sub-drive whose doc-type bypasses the gate
/// anyway). Enforcement OFF makes it BYTE-BEHAVIOUR-NEUTRAL: it never refuses, so
/// a legacy fixture with a stale (far-past) SHIFT_OPEN `business_ts` is not
/// tripped by the 24h gate. The PRODUCTION path builds its gate in
/// [`crate::runtime::ingress::inline_binding`] from real config (default all-ON)
/// over the [`SystemClock`]; the T3 pins build explicit gates over a
/// `FixedClock` with the toggle set under test.
pub fn system_gate() -> TimeBudgetGate<'static> {
    static SYSTEM: SystemClock = SystemClock;
    TimeBudgetGate::new(
        &SYSTEM,
        EnforcementToggles {
            shift_24h: false,
            session_36h: false,
            month_168h: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // ── RULING 3.6 clock discipline: backwards clock clamps, never negative,
    //    never fail-open (pin 6 unit half) ──
    #[test]
    fn backwards_clock_clamps_to_zero_not_negative() {
        let start = t("2026-07-10T12:00:00Z");
        let now = t("2026-07-10T11:00:00Z"); // 1h BEFORE start
        assert_eq!(
            elapsed_seconds_clamped(start, now),
            0,
            "a backwards clock yields 0 elapsed, never a negative budget"
        );
        // And a 0 budget is under every limit → no refusal (fail-CLOSED means
        // we do NOT admit an over-budget op; a 0 budget is legitimately under).
        assert_eq!(
            admission_refusal(Some(0), Some(0), Some(0), EnforcementToggles::default()),
            None,
            "a clamped-0 budget never refuses (and never fail-opens a real breach)"
        );
    }

    // ── month accumulator recompute + rollover (pin 3 unit half) ──
    #[test]
    fn month_overlap_only_counts_current_calendar_month() {
        // A session spanning the June→July boundary; recompute for a July `now`
        // must count ONLY the July portion (the month accumulator RESETS at the
        // calendar boundary — RULING 3.3 "month rollover resets 168").
        // Re-based 2026-12-20: the month is the Kyiv calendar month, so the
        // boundary is 2026-06-30T21:00Z (00:00 Kyiv summer time), and the session
        // keeps its 2h + 2h split around THAT boundary (it was 22:00Z–02:00Z, split
        // around 00:00Z).
        let opened = t("2026-06-30T19:00:00Z"); // 2h in June (22:00–24:00 Kyiv)
        let closed = Some(t("2026-06-30T23:00:00Z")); // 2h in July (00:00–02:00 Kyiv)
        let now_july = t("2026-07-10T00:00:00Z");
        assert_eq!(
            month_overlap_seconds(opened, closed, now_july),
            2 * 3600,
            "only the July slice counts toward July's 168h"
        );
        // The SAME (already-closed) session, recomputed for a June `now`, counts
        // only its June slice — [22:00, month_end 24:00) = 2h — proving the
        // accumulator is per-calendar-month (the July slice is excluded).  For a
        // CLOSED session the overlap is bounded by the month end, not by `now`
        // (the July recompute above independently excludes the June slice).
        let now_june = t("2026-06-30T20:00:00Z"); // 23:00 Kyiv, still June
        assert_eq!(
            month_overlap_seconds(opened, closed, now_june),
            2 * 3600,
            "for a June now, only the June slice [22:00,24:00) Kyiv counts (July excluded)"
        );
    }

    // ── the month is the Kyiv calendar month (Europe/Kyiv), not the UTC one ──

    /// A session across the Kyiv month boundary but inside one UTC month counts by the Kyiv
    /// boundary; and the reverse — inside one Kyiv month, across the UTC boundary — counts
    /// wholly in its Kyiv month.
    #[test]
    fn the_month_is_the_kyiv_calendar_month_not_the_utc_one() {
        // August starts in Kyiv at 2026-07-31T21:00Z (00:00 summer time).
        // 20:00Z–23:00Z on 31 July: all July in UTC; in Kyiv 1 h July, 2 h August.
        let (o, c) = (t("2026-07-31T20:00:00Z"), Some(t("2026-07-31T23:00:00Z")));
        assert_eq!(
            month_overlap_seconds(o, c, t("2026-08-10T00:00:00Z")),
            2 * 3600
        );
        assert_eq!(month_overlap_seconds(o, c, t("2026-07-20T00:00:00Z")), 3600);
        // 22:00Z on 31 July – 02:00Z on 1 August: across the UTC boundary, all August in Kyiv
        // (01:00–05:00).
        let (o, c) = (t("2026-07-31T22:00:00Z"), Some(t("2026-08-01T02:00:00Z")));
        assert_eq!(
            month_overlap_seconds(o, c, t("2026-08-10T00:00:00Z")),
            4 * 3600
        );
        assert_eq!(month_overlap_seconds(o, c, t("2026-07-20T00:00:00Z")), 0);
        // `now` itself is placed by Kyiv time: 22:30Z on 31 July is already August there.
        assert_eq!(
            calendar_month_bounds(t("2026-07-31T22:30:00Z")).0,
            t("2026-07-31T21:00:00Z")
        );
        assert_eq!(
            calendar_month_bounds(t("2026-07-31T20:59:59Z")).1,
            t("2026-07-31T21:00:00Z")
        );
    }

    /// The boundaries follow Kyiv's summer / winter time: a month in which the clock changes
    /// starts at one offset and ends at the other.
    #[test]
    fn the_kyiv_month_follows_summer_and_winter_time() {
        // October 2026: starts in summer time (UTC+3), ends in winter time (UTC+2) — the clock
        // goes back on 25 October; 31 days and one hour.
        let (start, next) = calendar_month_bounds(t("2026-10-15T12:00:00Z"));
        assert_eq!(start, t("2026-09-30T21:00:00Z"));
        assert_eq!(next, t("2026-10-31T22:00:00Z"));
        assert_eq!((next - start).num_hours(), 31 * 24 + 1);
        // March 2027: starts in winter time, ends in summer time (28 March); 31 days less one
        // hour.
        let (start, next) = calendar_month_bounds(t("2027-03-15T12:00:00Z"));
        assert_eq!(start, t("2027-02-28T22:00:00Z"));
        assert_eq!(next, t("2027-03-31T21:00:00Z"));
        assert_eq!((next - start).num_hours(), 31 * 24 - 1);
        // A session across the winter-time boundary into November: 21:30Z–22:30Z on 31 October
        // is 23:30–00:30 Kyiv — half an hour in each month.
        let (o, c) = (t("2026-10-31T21:30:00Z"), Some(t("2026-10-31T22:30:00Z")));
        assert_eq!(month_overlap_seconds(o, c, t("2026-11-05T00:00:00Z")), 1800);
        assert_eq!(month_overlap_seconds(o, c, t("2026-10-20T00:00:00Z")), 1800);
        // December → January across the year.
        let (start, next) = calendar_month_bounds(t("2026-12-31T22:30:00Z"));
        assert_eq!(
            start,
            t("2026-12-31T22:00:00Z"),
            "00:30 on 1 January in Kyiv"
        );
        assert_eq!(next, t("2027-01-31T22:00:00Z"));
    }

    #[test]
    fn month_open_session_clamps_end_to_now() {
        let opened = t("2026-07-05T00:00:00Z");
        let now = t("2026-07-06T00:00:00Z"); // 24h later, session still OPEN
        assert_eq!(
            month_overlap_seconds(opened, None, now),
            24 * 3600,
            "an open session contributes [opened_at, now) to the month"
        );
    }

    #[test]
    fn month_recompute_sums_intervals_clamped() {
        let now = t("2026-07-20T00:00:00Z");
        let ivs = vec![
            SessionInterval {
                opened_at: "2026-07-01T00:00:00Z".into(),
                closed_at: Some("2026-07-01T10:00:00Z".into()), // 10h
            },
            SessionInterval {
                opened_at: "2026-06-15T00:00:00Z".into(),
                closed_at: Some("2026-06-15T05:00:00Z".into()), // 0h in July
            },
            SessionInterval {
                opened_at: "bad-timestamp".into(), // skipped
                closed_at: None,
            },
        ];
        assert_eq!(
            month_offline_seconds(&ivs, now),
            10 * 3600,
            "recompute sums only July overlap; June + unparseable contribute 0"
        );
    }

    // ── admission verdict: each budget refuses at its own boundary, and the
    //    toggle gates the refusal (pin-support) ──
    #[test]
    fn admission_refuses_shift_at_24h_and_toggle_off_admits() {
        let on = EnforcementToggles::default();
        assert_eq!(
            admission_refusal(Some(SHIFT_MAX_SECONDS), None, None, on),
            Some(BudgetRefusal::Shift24h),
            "shift ≥ 24h with enforcement ON refuses"
        );
        assert_eq!(
            admission_refusal(Some(SHIFT_MAX_SECONDS - 1), None, None, on),
            None,
            "just under 24h admits"
        );
        let shift_off = EnforcementToggles {
            shift_24h: false,
            ..on
        };
        assert_eq!(
            admission_refusal(Some(SHIFT_MAX_SECONDS + 3600), None, None, shift_off),
            None,
            "toggle OFF admits even over-budget (RULING 3.3)"
        );
    }

    #[test]
    fn admission_refuses_session_and_month_at_boundaries() {
        let on = EnforcementToggles::default();
        assert_eq!(
            admission_refusal(None, Some(OFFLINE_SESSION_MAX_SECONDS), None, on),
            Some(BudgetRefusal::Session36h)
        );
        assert_eq!(
            admission_refusal(None, None, Some(OFFLINE_MONTH_MAX_SECONDS), on),
            Some(BudgetRefusal::Month168h)
        );
        // None budgets (no anchor / not applicable) never refuse.
        assert_eq!(admission_refusal(None, None, None, on), None);
    }

    // ── a CLOSED session whose closed_at is in SQLite's CURRENT_TIMESTAMP form (rows
    //    stamped before closed_at was written from Rust) is closed, not "still open" ──
    #[test]
    fn parse_ts_reads_rfc3339_and_the_sqlite_utc_form() {
        assert_eq!(
            parse_ts("2026-12-01 10:10:00"),
            Some(t("2026-12-01T10:10:00Z")),
            "SQLite CURRENT_TIMESTAMP form is UTC"
        );
        assert_eq!(
            parse_ts("2026-12-01T12:10:00+02:00"),
            Some(t("2026-12-01T10:10:00Z"))
        );
        assert_eq!(parse_ts("2026-12-01"), None);
        assert_eq!(parse_ts("garbage"), None);

        let ivs = vec![SessionInterval {
            opened_at: "2026-12-01T10:00:00+00:00".into(),
            closed_at: Some("2026-12-01 10:10:00".into()),
        }];
        assert_eq!(
            month_offline_seconds(&ivs, t("2026-12-20T00:00:00Z")),
            600,
            "a ten-minute session counts ten minutes, however late in the month"
        );
    }

    // ── the end of a session per state (D1b, migration 047): only OPENING / OPEN /
    //    DRAINING are still open; an ABORTED session ends at aborted_at ──
    #[test]
    fn session_end_per_state() {
        let opened = "2026-11-03T10:00:00+00:00";
        let closed = Some("2026-11-03T11:00:00+00:00".to_string());
        let aborted = Some("2026-11-03T12:00:00+00:00".to_string());
        for open_state in ["OPENING", "OPEN", "DRAINING"] {
            assert_eq!(
                session_end(open_state, opened, closed.clone(), aborted.clone()),
                None,
                "{open_state} is still open"
            );
        }
        assert_eq!(session_end("CLOSED", opened, closed.clone(), None), closed);
        assert_eq!(
            session_end("ABORTED", opened, None, aborted.clone()),
            aborted
        );
        assert_eq!(
            session_end("ABORTED", opened, None, None),
            Some("2026-11-04T22:00:00+00:00".to_string()),
            "a legacy ABORTED row with no end mark ends at opened_at + 36h"
        );
        assert_eq!(
            session_end("ABORTED", opened, None, Some("garbage".into())),
            Some("garbage".to_string()),
            "an unreadable end is passed through — the recompute counts it as open"
        );
        assert_eq!(session_end("SOMETHING_NEW", opened, closed, aborted), None);

        // A session aborted in November counts nothing in December.
        let ivs = vec![SessionInterval {
            opened_at: opened.into(),
            closed_at: session_end(
                "ABORTED",
                opened,
                None,
                Some("2026-11-03T12:00:00+00:00".into()),
            ),
        }];
        assert_eq!(month_offline_seconds(&ivs, t("2026-12-20T00:00:00Z")), 0);
        assert_eq!(
            month_offline_seconds(&ivs, t("2026-11-20T00:00:00Z")),
            2 * 3600
        );
    }

    /// The gaps between sessions (Order 317, V.10): from one session's end to the next one's
    /// start, by start order, clamped to `now`; none after the last session, none after a
    /// session with no readable end, none between overlapping sessions.
    #[test]
    fn gaps_lie_between_consecutive_sessions_only() {
        let iv = |o: &str, c: Option<&str>| SessionInterval {
            opened_at: o.into(),
            closed_at: c.map(str::to_string),
        };
        let now = t("2026-07-20T00:00:00Z");
        let gaps = gaps_between_sessions(
            &[
                // Out of order on purpose: the order is by start.
                iv("2026-07-10T12:00:00Z", Some("2026-07-10T22:00:00Z")),
                iv("2026-07-10T00:00:00Z", Some("2026-07-10T10:00:00Z")),
                // The last one ends; nothing after it is a gap yet.
                iv("2026-07-12T00:00:00Z", Some("2026-07-12T01:00:00Z")),
            ],
            now,
        );
        assert_eq!(
            gaps,
            vec![
                Gap {
                    start: t("2026-07-10T10:00:00Z"),
                    end: t("2026-07-10T12:00:00Z")
                },
                Gap {
                    start: t("2026-07-10T22:00:00Z"),
                    end: t("2026-07-12T00:00:00Z")
                },
            ]
        );
        // Still open (no end) → no gap after it; overlapping → none; a next start after `now`
        // is clamped to `now`.
        assert!(gaps_between_sessions(
            &[
                iv("2026-07-10T00:00:00Z", None),
                iv("2026-07-11T00:00:00Z", Some("2026-07-11T01:00:00Z")),
            ],
            now
        )
        .is_empty());
        assert!(gaps_between_sessions(
            &[
                iv("2026-07-10T00:00:00Z", Some("2026-07-10T10:00:00Z")),
                iv("2026-07-10T09:00:00Z", Some("2026-07-10T11:00:00Z")),
            ],
            now
        )
        .is_empty());
        assert_eq!(
            gaps_between_sessions(
                &[
                    iv("2026-07-19T00:00:00Z", Some("2026-07-19T10:00:00Z")),
                    iv("2026-07-25T00:00:00Z", None),
                ],
                now
            ),
            vec![Gap {
                start: t("2026-07-19T10:00:00Z"),
                end: now
            }]
        );
    }

    /// A session that starts where the previous one ended leaves no gap — not a gap of zero
    /// length; nor does a previous session that ended exactly at `now` before a next one that
    /// starts later (its gap is clamped to nothing).
    #[test]
    fn touching_sessions_leave_no_gap() {
        let iv = |o: &str, c: &str| SessionInterval {
            opened_at: o.into(),
            closed_at: Some(c.into()),
        };
        let now = t("2026-07-20T00:00:00Z");
        assert_eq!(
            gaps_between_sessions(
                &[
                    iv("2026-07-10T00:00:00Z", "2026-07-10T10:00:00Z"),
                    iv("2026-07-10T10:00:00Z", "2026-07-10T12:00:00Z"),
                ],
                now
            ),
            Vec::<Gap>::new()
        );
        assert_eq!(
            gaps_between_sessions(
                &[
                    iv("2026-07-19T00:00:00Z", "2026-07-20T00:00:00Z"),
                    iv("2026-07-21T00:00:00Z", "2026-07-21T01:00:00Z"),
                ],
                now
            ),
            Vec::<Gap>::new()
        );
    }

    #[test]
    fn fixed_clock_advances_deterministically() {
        let c = FixedClock::from_rfc3339("2026-07-10T00:00:00Z");
        assert_eq!(c.now_utc(), t("2026-07-10T00:00:00Z"));
        assert_eq!(
            c.advance(SHIFT_MAX_SECONDS + 1).now_utc(),
            t("2026-07-11T00:00:01Z"),
            "advance moves the injected now by exactly N seconds"
        );
    }
}
