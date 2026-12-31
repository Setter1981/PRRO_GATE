//! The fuzzer's time axis (PRRO_GATE-91b) — the model's own half of the offline / shift time
//! limits.
//!
//! The write path judges every ordinary document (`inline::refused_past_a_time_limit`) against
//! three limits, each computed from durable timestamps and ONE injected clock
//! (`services::time_budget`): the 24 h shift (`now − SHIFT_OPEN.business_ts` of the current
//! shift), the 36 h session (`now − opened_at` of the OPEN offline session) and the 168 h month
//! (the sessions of the register in the Kyiv calendar month of `now`, plus the gaps between two
//! consecutive sessions with no receipt registered online in them). An ONLINE register is judged
//! by the 24 h limit only; the emergency regime lifts the 36 h / 168 h limits (never the 24 h one)
//! and the write path then writes one audit row per crossing.
//!
//! This module re-derives all of it from the model's own facts: the clock (moved only by
//! `Op::AdvanceClock`), the time each document and session was stamped at (the clock's now at the
//! step that minted / opened / ended it — production stamps them from the same clock), and its
//! own written-out tables and arithmetic (the Kyiv month, the gaps, the receipt predicate, the
//! limit comparisons). Nothing here calls into `services::time_budget`; the harness compares the
//! two derivations after every step (`check_budgets`), and the refusal the model predicts with the
//! one production answers.
//!
//! What the model ADOPTS rather than derives (a structural fact, read after every step): which
//! document a new ledger lnd is (`doc_type`). Which SHIFT_OPEN the current shift is timed from is the
//! model's own since bd `PRRO_GATE-s3yt`: the latest one, and none once the shift is CLOSED. It used
//! to be read off the register's `current_shift_id`, which production leaves on a closed shift — so
//! the model aged a shift nobody could sell on, and agreed with a refusal that hid "no open shift".
//!
//! A limit speaks only where the register itself — its codes, its node, its shift — would take the
//! request, and before what is asked behind it (`RefModel::refusal_code`).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, TimeZone, Utc};
use chrono_tz::Europe::Kiev;
use prro::db::models::enums::{DocState, DocType, OfflineSessionState};

/// The clock's start: the fixtures' business time (`interp.rs` keeps its own copy — the harness
/// asserts the two agree).
pub const CLOCK_START: &str = "2026-06-09T12:00:00Z";
/// `opened_at` of the OPEN offline session the offline fixtures seed: 12 h before the clock's
/// start (`interp.rs` `seed_open_offline_session`, its own literal).
pub const FIXTURE_SESSION_OPENED_AT: &str = "2026-06-09T00:00:00Z";

/// 24 h — the shift limit (Cabinet resolution 199, point 7).
pub const SHIFT_LIMIT_SECONDS: i64 = 24 * 3600;
/// 36 h — one offline session.
pub const SESSION_LIMIT_SECONDS: i64 = 36 * 3600;
/// 168 h — offline in a calendar month (Kyiv).
pub const MONTH_LIMIT_SECONDS: i64 = 168 * 3600;

/// The refusal codes of the three limits (the write path's answer names one of them).
pub const SHIFT_CODE: &str = "SHIFT_DURATION_LIMIT_EXCEEDED";
pub const SESSION_CODE: &str = "OFFLINE_SESSION_LIMIT_EXCEEDED";
pub const MONTH_CODE: &str = "OFFLINE_MONTH_LIMIT_EXCEEDED";
pub const ALL_CODES: [&str; 3] = [SHIFT_CODE, SESSION_CODE, MONTH_CODE];

/// The audit rows of a crossing while a limit is lifted (one per session / per register-month).
pub const SESSION_CROSSING_EVENT: &str = "OFFLINE_SESSION_36H_PASSED_LIMIT_LIFTED";
pub const MONTH_CROSSING_EVENT: &str = "OFFLINE_MONTH_168H_PASSED_LIMIT_LIFTED";

/// Which documents a passed limit refuses — the model's own table (production's
/// `refused_past_a_time_limit`, written out): every document but the ones that close the shift
/// (Z / SHIFT_CLOSE) or carry the offline session (BEGIN / END). A shift open is judged by the two
/// offline limits, not by the 24 h one ([`judged_by_the_shift_clock`]).
pub fn refused_past_a_limit(doc: DocType) -> bool {
    match doc {
        DocType::ShiftOpen
        | DocType::Sell
        | DocType::Return
        | DocType::ServiceIn
        | DocType::ServiceOut
        | DocType::CashAdvanceEpz
        | DocType::CashWithdrawal
        | DocType::XReport => true,
        DocType::ZReport
        | DocType::ShiftClose
        | DocType::OfflineSessionBegin
        | DocType::OfflineSessionEnd => false,
    }
}

/// The 24 h clock is the current shift's — at a shift open the previous one's.
pub fn judged_by_the_shift_clock(doc: DocType) -> bool {
    !matches!(doc, DocType::ShiftOpen)
}

/// The receipts whose ONLINE registration interrupts the offline count between two sessions
/// (Order 317, V.10, read conservatively — owner's ruling 2026-12-16): a sale, a return, a cash
/// advance.
fn is_receipt(doc: DocType) -> bool {
    matches!(
        doc,
        DocType::Sell | DocType::Return | DocType::CashAdvanceEpz
    )
}

/// A receipt "registered online": the tax service's number on it and accepted — the online
/// states from the send boundary on.
fn registered_online(state: DocState) -> bool {
    matches!(
        state,
        DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
    )
}

/// Parse an RFC 3339 constant.
pub fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .unwrap_or_else(|e| panic!("time model: bad instant {s:?}: {e}"))
        .with_timezone(&Utc)
}

/// `[00:00 on the 1st, 00:00 on the next 1st)` of the calendar month in Kyiv that holds `now`, as
/// UTC instants (summer / winter time included: midnight is never in Kyiv's clock change).
pub fn kyiv_month(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let local = now.with_timezone(&Kiev);
    let start_of = |year: i32, month: u32| {
        Kiev.with_ymd_and_hms(year, month, 1, 0, 0, 0)
            .single()
            .expect("midnight of the 1st is one instant in Kyiv")
            .with_timezone(&Utc)
    };
    let (year, month) = (local.year(), local.month());
    let next = if month == 12 {
        start_of(year + 1, 1)
    } else {
        start_of(year, month + 1)
    };
    (start_of(year, month), next)
}

/// The Kyiv month of `now` as `YYYY-MM` (the month crossing's key).
pub fn kyiv_month_key(now: DateTime<Utc>) -> String {
    let local = now.with_timezone(&Kiev);
    format!("{:04}-{:02}", local.year(), local.month())
}

/// Seconds of `[from, to)` inside `[lo, hi)`, never negative.
fn overlap(from: DateTime<Utc>, to: DateTime<Utc>, lo: DateTime<Utc>, hi: DateTime<Utc>) -> i64 {
    (to.min(hi) - from.max(lo)).num_seconds().max(0)
}

/// The emergency regime of a case: which of the two offline limits config lifts (production's
/// `[offline] emergency_regime` / `enforce_offline_session_36h = false` /
/// `enforce_offline_month_168h = false`). The 24 h shift limit is never lifted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Lifted {
    pub session_36h: bool,
    pub month_168h: bool,
}

/// An offline session of the register as the model stamped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub opened_at: DateTime<Utc>,
    /// `closed_at` / `aborted_at` — the clock's now at the step that ended it; `None` while it
    /// is active (OPENING / OPEN / DRAINING).
    pub ended_at: Option<DateTime<Utc>>,
}

/// A crossing of a lifted limit, recorded once.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Crossing {
    /// The session (its index in [`TimeModel::sessions`]) passed 36 h.
    Session(usize),
    /// The register's Kyiv month (`YYYY-MM`) passed 168 h.
    Month(String),
}

/// The three budgets as the model derives them (seconds): `(shift, session, month)` — the shape
/// of production's `time_budget::Budgets`.
pub type Derived = (Option<i64>, Option<i64>, Option<i64>);

/// The model's time state of one register.
#[derive(Debug, Clone)]
pub struct TimeModel {
    /// The clock (shared by every register of a case: the drivers advance every model's).
    pub now: DateTime<Utc>,
    pub lifted: Lifted,
    /// Every offline session of the register, in the order they were opened.
    pub sessions: Vec<Session>,
    /// lnd → (the time the document was stamped at, its type).
    pub docs: BTreeMap<i64, (DateTime<Utc>, DocType)>,
    /// The SHIFT_OPEN the shift in force is timed from (`None`: CLOSED, or a shift without one).
    pub shift_anchor: Option<i64>,
    /// The crossings the write path has recorded (expected audit rows).
    pub crossings: BTreeSet<Crossing>,
    /// The limit the last judged request was refused for, if any.
    pub refusal: Option<&'static str>,
    /// The document a `DuplicateIdemKey` replays (its row's type, handed over by the harness: the
    /// replayed row is the interpreter's last issued one).
    pub replay_doc: Option<DocType>,
}

impl TimeModel {
    /// A register with no offline session yet (the online fixtures).
    pub fn online() -> Self {
        Self {
            now: at(CLOCK_START),
            lifted: Lifted::default(),
            sessions: Vec::new(),
            docs: BTreeMap::new(),
            shift_anchor: None,
            crossings: BTreeSet::new(),
            refusal: None,
            replay_doc: None,
        }
    }

    /// A register whose fixture seeded an OPEN offline session at
    /// [`FIXTURE_SESSION_OPENED_AT`] (the offline fixtures).
    pub fn offline_fixture() -> Self {
        let mut t = Self::online();
        t.sessions.push(Session {
            opened_at: at(FIXTURE_SESSION_OPENED_AT),
            ended_at: None,
        });
        t
    }

    /// The clock moves on.
    pub fn advance(&mut self, seconds: i64) {
        self.now += chrono::Duration::seconds(seconds);
    }

    /// The 24 h budget: `now − the anchor's time`, clamped at zero; `None` with no anchor (a shift
    /// with no SHIFT_OPEN document — the fixtures' seeded one — has no age to judge).
    pub fn shift_seconds(&self) -> Option<i64> {
        let anchor = self.shift_anchor?;
        let (opened, _) = self.docs.get(&anchor)?;
        Some((self.now - *opened).num_seconds().max(0))
    }

    /// The 36 h budget: the age of the OPEN session (a DRAINING one has none), clamped.
    pub fn session_seconds(&self, state: Option<OfflineSessionState>) -> Option<i64> {
        if state != Some(OfflineSessionState::Open) {
            return None;
        }
        let open = self.sessions.last()?;
        Some((self.now - open.opened_at).num_seconds().max(0))
    }

    /// The 168 h budget: offline seconds in the Kyiv month of `now` — every session's
    /// `[opened, ended or now)` and every gap between consecutive sessions with no receipt
    /// registered online in it.
    pub fn month_seconds(
        &self,
        states: &BTreeMap<i64, DocState>,
        offline_origin: &BTreeSet<i64>,
    ) -> i64 {
        let (lo, hi) = kyiv_month(self.now);
        let mut total: i64 = self
            .sessions
            .iter()
            .map(|s| overlap(s.opened_at, s.ended_at.unwrap_or(self.now), lo, hi))
            .sum();
        let mut spans: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = self
            .sessions
            .iter()
            .map(|s| (s.opened_at, s.ended_at))
            .collect();
        spans.sort();
        for pair in spans.windows(2) {
            // No gap after a session still open; the next one's start, clamped to now.
            let Some(start) = pair[0].1 else { continue };
            let end = pair[1].0.min(self.now);
            if end <= start || end <= lo {
                continue;
            }
            let receipt = self.docs.iter().any(|(lnd, (stamped, doc))| {
                is_receipt(*doc)
                    && !offline_origin.contains(lnd)
                    && states.get(lnd).copied().is_some_and(registered_online)
                    && *stamped >= start
                    && *stamped < end
            });
            if !receipt {
                total += overlap(start, end, lo, hi);
            }
        }
        total
    }

    /// The three budgets as production computes them for the register (no ONLINE exemption —
    /// that is the gate's, not the budgets').
    pub fn derived(
        &self,
        session_state: Option<OfflineSessionState>,
        states: &BTreeMap<i64, DocState>,
        offline_origin: &BTreeSet<i64>,
    ) -> Derived {
        (
            self.shift_seconds(),
            self.session_seconds(session_state),
            Some(self.month_seconds(states, offline_origin)),
        )
    }
}

/// The limit a judged request is refused for: the shift first (the widest wedge), then the
/// session, then the month — each only when enforced (the 24 h one always is).
pub fn verdict(
    shift: Option<i64>,
    session: Option<i64>,
    month: Option<i64>,
    lifted: Lifted,
) -> Option<&'static str> {
    if shift.is_some_and(|s| s >= SHIFT_LIMIT_SECONDS) {
        return Some(SHIFT_CODE);
    }
    if !lifted.session_36h && session.is_some_and(|s| s >= SESSION_LIMIT_SECONDS) {
        return Some(SESSION_CODE);
    }
    if !lifted.month_168h && month.is_some_and(|s| s >= MONTH_LIMIT_SECONDS) {
        return Some(MONTH_CODE);
    }
    None
}
