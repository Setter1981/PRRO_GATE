//! The two daily reports to the Telegram chat, besides the alerts, the midnight snapshot of
//! open shifts they use, and the day figures they share with the pages.
//!
//! Every day here is the SHOPS' day (`[alerts] time_zone`, default Kyiv): counters reported
//! after this rule are stored under it; rows stored before keep the UTC day they were stored
//! under.
//!
//! * MORNING («ранкове зведення», `[alerts] digest_hour`, default 09:00 in `time_zone`) — is
//!   everything ready for the day: each PC's program (build, target), Windows, last contact,
//!   health (as of its report, when that is old), a clock off by more than
//!   [`CLOCK_YELLOW_MS`], its registers (stopped, holding documents, a document unfinished past
//!   [`DOC_YELLOW_SECS`]) and companions, and the CLOSED previous day's figures; the registers
//!   that need attention, grouped chain → business → shop (the rest counted); who had a shift
//!   open at 00:00; what happened since the previous report (new problems, new log warnings,
//!   crashes) and who is silent; a last line saying whether anything needs attention.
//! * EVENING («вечірнє зведення», `evening_report_hour`, default 21:00) — today's figures so far
//!   per PC and in total: documents by type and state (those not in a final state named),
//!   refusals and the tax service's error codes, its answer times, offline time this month,
//!   service starts and unclean stops, the comparison with the reference program; the shifts
//!   open at report time.
//!
//! Each is recorded once per local day in `alerts_log` under a per-day key — `digest:<date>`
//! (the key of the daily digest the morning report replaces: an upgrade does not send that
//! day's morning twice) and `evening:<date>`; a report longer than one Telegram message is
//! split between PCs / businesses into parts keyed `…:2`, `…:3` — and each part is sent as a
//! message of its own by [`crate::alerts::flush`]. Quiet hours do not apply to them.
//!
//! The midnight snapshot ([`midnight`]): at the first monitor tick in the first hour after
//! 00:00 in `time_zone`, once per night, every register of the newest report whose REPORTED
//! shift state is not closed is recorded — known when that report still tells the state
//! ([`crate::silence::report_tells_state`]: on air and the report at most
//! `reports_stalled_after_minutes` old, or stopped normally and the report that fresh when it
//! stopped); else (silent, or its reports stale) as unknown, never as closed. No snapshot is
//! made later in the day.
//!
//! The comparison with the reference program ([`companion_day`], one implementation for the
//! pages and both reports): per installation and day, every companion run's growth that day —
//! its last figures of the day less its last figures of an earlier day, or less zero when the
//! run was not seen on an earlier day (a companion's counters start at zero when it starts) —
//! where a companion whose counters count since its installation (`counters_since: install`)
//! is ONE run across its restarts, and a figure lower than before is a reset.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Timelike, Utc};
use prro_telemetry_contract::Companion;
use sqlx::{Row, SqliteConnection};

use crate::alerts::enqueue_report;
use crate::health::{clock_words, CLOCK_YELLOW_MS, DOC_YELLOW_SECS, UNUSED};
use crate::names::{grouped, registers_word, Item, Place};
use crate::silence::{link_of, report_tells_state, Link};
use crate::state::AppState;
use crate::store::tz_of;
use crate::util::{day_before, day_bounds, parse_ts, truncate, ts};

/// The morning report's `alerts_log` kind and key prefix (those of the former daily digest).
pub const MORNING_KIND: &str = "digest";
pub const MORNING_KEY: &str = "digest";
/// The evening report's.
pub const EVENING_KIND: &str = "evening_report";
pub const EVENING_KEY: &str = "evening";
/// A part's length, characters (Telegram's limit is 4096).
pub const PART_CHARS: usize = 3800;
/// The midnight snapshot is taken only this many minutes after 00:00.
pub const MIDNIGHT_WINDOW_MINUTES: u32 = 60;
/// The document states that end a document for good; every other one is "not final".
pub const FINAL_STATES: [&str; 4] = ["ACK", "REJECTED", "CANCELLED", "ABORTED"];

/// The companions' cumulative counters kept per day (each counts since its process started;
/// the day's figure is its growth), as the companions name them (`windows/webcheck-mirror`,
/// `windows/maria304-mirror`, `windows/webcheck-tee`, `windows/maria304-tap`) — with the
/// `diverged.<CODE>` / `not_mirrored.<CODE>` relatives.
const DAY_COUNTERS: [&str; 19] = [
    // The comparison (the mirrors).
    "match",
    "diverged",
    "not_mirrored",
    "unverified",
    "shifts_equal",
    "shifts_differ",
    "shifts_not_compared",
    // The recorders.
    "calls_forwarded",
    // Trouble: the mirrors.
    "reconcile_failed",
    "gateway_5xx",
    "retries",
    "unreadable_lines",
    "state_writes_failed",
    "journal_writes_failed",
    // Trouble: the recorders (the WebCheck tee, the Maria-304 tap).
    "spool_write_failures",
    "webcheck_threw",
    "webcheck_not_found",
    "records_dropped",
    "device_unreachable",
];

/// Current values (gauges), not counts: the day's figure is the newest run's last one.
pub const GAUGES: [&str; 1] = ["spool_lines_pending"];

/// The companions' trouble counters, shown when not zero.
pub const TROUBLE: [&str; 12] = [
    "spool_lines_pending",
    "reconcile_failed",
    "gateway_5xx",
    "retries",
    "unreadable_lines",
    "state_writes_failed",
    "journal_writes_failed",
    "spool_write_failures",
    "webcheck_threw",
    "webcheck_not_found",
    "records_dropped",
    "device_unreachable",
];

/// The counters that mean "the gateway's result differs from the reference program's", with
/// their words: a call the reference program accepted that the gateway refused or summed
/// otherwise (`diverged` — both mirrors; Maria-304's shift before a Z is its
/// `diverged.SHIFT_DIFFERS`), a closed shift whose Z differs (`shifts_differ`, the WebCheck
/// mirror). One above zero for a day makes the PC red and raises one alert.
pub const MISMATCH: [(&str, &str); 2] = [
    ("diverged", "розбіжностей"),
    ("shifts_differ", "змін із різними підсумками (Z)"),
];

pub fn shown_counter(name: &str) -> bool {
    DAY_COUNTERS.contains(&name)
        || GAUGES.contains(&name)
        || name.starts_with("diverged.")
        || name.starts_with("not_mirrored.")
}

/// A shift in this state is not closed (never opened, closed and "no node state" are).
pub fn shift_not_closed(state: &str) -> bool {
    !matches!(
        state.trim().to_ascii_uppercase().as_str(),
        "" | "CLOSED" | "CREATED" | "UNKNOWN" | "OTHER"
    )
}

/// `2026-12-14` → `14.12.2026`.
pub fn day_words(day: &str) -> String {
    crate::util::parse_day(day)
        .map(|d| d.format("%d.%m.%Y").to_string())
        .unwrap_or_else(|| day.to_string())
}

// ------------------------------------------------------------------ companions' day figures

/// The run key of a companion whose counters count since its installation (its heartbeat's
/// `counters_since` is `install`): one row per day across its runs.
pub const SINCE_INSTALL_RUN: &str = "install";

/// The run a companion's counters belong to: since its installation — one run across its
/// restarts ([`SINCE_INSTALL_RUN`]) — or since this start (`pid@started_at`).
pub fn counters_run(c: &Companion) -> String {
    if c.counters_since.as_deref() == Some(SINCE_INSTALL_RUN) {
        return SINCE_INSTALL_RUN.to_string();
    }
    format!(
        "{}@{}",
        c.pid.map(|p| p.to_string()).unwrap_or_default(),
        c.started_at.as_deref().unwrap_or("")
    )
}

/// Keep a companion's day counters for `day` (the shops' day), per run ([`counters_run`]):
/// the first figures of the day stay, the last are replaced.
pub async fn companion_counters_seen(
    conn: &mut SqliteConnection,
    install_id: &str,
    c: &Companion,
    day: &str,
) -> sqlx::Result<()> {
    let counters: BTreeMap<&str, u64> = c
        .counters
        .iter()
        .filter(|(k, _)| shown_counter(k))
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    if counters.is_empty() {
        return Ok(());
    }
    let run = counters_run(c);
    let json = serde_json::to_string(&counters).unwrap_or_default();
    // `started_at`: the run's (the newest run's, for one since the installation).
    sqlx::query(
        "INSERT INTO companion_counter_days (install_id, component, run, day, started_at, \
         first_json, last_json) VALUES (?,?,?,?,?,?,?) \
         ON CONFLICT(install_id, component, run, day) DO UPDATE SET last_json = excluded.last_json, \
         started_at = excluded.started_at",
    )
    .bind(install_id)
    .bind(truncate(&c.component, 64))
    .bind(truncate(&run, 128))
    .bind(day)
    .bind(c.started_at.as_deref().map(|s| truncate(s, 64)))
    .bind(&json)
    .bind(&json)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One companion's work on a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionDay {
    pub component: String,
    pub counts: BTreeMap<String, u64>,
    /// Its counters since the installation were found lower than before: reset (its kept
    /// counters were lost) — counted from zero.
    pub counters_reset: bool,
}

/// Each companion's work on `day`, summed over its runs ([`counters_run`]): for every run seen
/// that day, its last figures of the day less its last figures of the latest earlier day it was
/// seen on — or less ZERO when it was not seen on an earlier day. ONE rule, two kinds of run:
/// * since this start (`pid@started_at`, the companions of before): its counters start at zero
///   when it starts, so a run seen only once, after it finished, still counts all it did; a
///   restart is a new run counted from zero — what the old run counted after its last report
///   is lost with it;
/// * since the installation ([`SINCE_INSTALL_RUN`]: its counters survive restarts): one run
///   across its restarts, so what a run did after its last report is counted with the next
///   run's first report; a figure LOWER than the one before means the counters were reset — it
///   is counted from zero, and the day says «лічильники скинуто» ([`CompanionDay::counters_reset`]).
///
/// A gauge ([`GAUGES`]) is the newest run's last value.
pub async fn companion_day(
    conn: &mut SqliteConnection,
    install_id: &str,
    day: &str,
) -> sqlx::Result<Vec<CompanionDay>> {
    type Row4 = (String, String, Option<String>, String);
    let rows: Vec<Row4> = sqlx::query_as(
        "SELECT component, run, started_at, last_json FROM companion_counter_days \
         WHERE install_id = ? AND day = ? ORDER BY component, run",
    )
    .bind(install_id)
    .bind(day)
    .fetch_all(&mut *conn)
    .await?;
    let parse = |j: &str| serde_json::from_str::<BTreeMap<String, u64>>(j).unwrap_or_default();
    let mut out: BTreeMap<String, CompanionDay> = BTreeMap::new();
    // (component, gauge) → (the run's start, its value): the newest run's.
    let mut gauges: BTreeMap<(String, String), (String, u64)> = BTreeMap::new();
    for (component, run, started_at, last) in rows {
        let before: Option<String> = sqlx::query_scalar(
            "SELECT last_json FROM companion_counter_days WHERE install_id = ? AND component = ? \
             AND run = ? AND day < ? ORDER BY day DESC LIMIT 1",
        )
        .bind(install_id)
        .bind(&component)
        .bind(&run)
        .bind(day)
        .fetch_optional(&mut *conn)
        .await?;
        let base = before.as_deref().map(parse).unwrap_or_default();
        let since_install = run == SINCE_INSTALL_RUN;
        let entry = out
            .entry(component.clone())
            .or_insert_with(|| CompanionDay {
                component: component.clone(),
                counts: BTreeMap::new(),
                counters_reset: false,
            });
        for (k, v) in parse(&last) {
            if GAUGES.contains(&k.as_str()) {
                let started = started_at.clone().unwrap_or_default();
                let g = gauges
                    .entry((component.clone(), k))
                    .or_insert((started.clone(), v));
                if started > g.0 {
                    *g = (started, v);
                }
                continue;
            }
            let was = *base.get(&k).unwrap_or(&0);
            let grown = if since_install && v < was {
                // Counted since the installation, and lower than before: reset — from zero.
                entry.counters_reset = true;
                v
            } else {
                v.saturating_sub(was)
            };
            *entry.counts.entry(k).or_default() += grown;
        }
    }
    for ((component, k), (_, v)) in gauges {
        if let Some(e) = out.get_mut(&component) {
            e.counts.insert(k, v);
        }
    }
    Ok(out.into_values().collect())
}

/// The comparison with the reference program on one day: the mirrors' figures summed over the
/// companions, the trouble counters by companion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    /// A mirror reported (`match`, `diverged` or `not_mirrored` seen).
    pub mirrored: bool,
    pub matched: u64,
    pub diverged: u64,
    /// `diverged.<CODE>`, most first.
    pub diverged_by: Vec<(String, u64)>,
    pub unverified: u64,
    pub not_mirrored: u64,
    /// `not_mirrored.<CODE>`, most first.
    pub not_mirrored_by: Vec<(String, u64)>,
    /// The mirror compares closed shifts (`shifts_*` seen).
    pub shifts: bool,
    pub shifts_equal: u64,
    pub shifts_differ: u64,
    pub shifts_not_compared: u64,
    /// A recorder's calls passed through to the reference program.
    pub calls_forwarded: Option<u64>,
    /// (companion, counter, figure) of every trouble counter above zero.
    pub trouble: Vec<(String, String, u64)>,
    /// The companions whose counters since the installation were reset that day.
    pub counters_reset: Vec<String>,
}

fn by_code(days: &[CompanionDay], prefix: &str) -> Vec<(String, u64)> {
    let mut m: BTreeMap<String, u64> = BTreeMap::new();
    for c in days {
        for (k, v) in &c.counts {
            if let Some(code) = k.strip_prefix(prefix) {
                if *v > 0 {
                    *m.entry(code.to_string()).or_default() += v;
                }
            }
        }
    }
    let mut r: Vec<(String, u64)> = m.into_iter().collect();
    r.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    r
}

/// The day's comparison from the companions' day figures ([`companion_day`]).
pub fn comparison(days: &[CompanionDay]) -> Comparison {
    let sum = |k: &str| {
        days.iter()
            .map(|c| *c.counts.get(k).unwrap_or(&0))
            .sum::<u64>()
    };
    let has = |k: &str| days.iter().any(|c| c.counts.contains_key(k));
    let mut trouble = Vec::new();
    for c in days {
        for t in TROUBLE {
            if let Some(v) = c.counts.get(t).filter(|v| **v > 0) {
                trouble.push((c.component.clone(), t.to_string(), *v));
            }
        }
    }
    Comparison {
        mirrored: has("match") || has("diverged") || has("not_mirrored"),
        matched: sum("match"),
        diverged: sum("diverged"),
        diverged_by: by_code(days, "diverged."),
        unverified: sum("unverified"),
        not_mirrored: sum("not_mirrored"),
        not_mirrored_by: by_code(days, "not_mirrored."),
        shifts: has("shifts_equal") || has("shifts_differ") || has("shifts_not_compared"),
        shifts_equal: sum("shifts_equal"),
        shifts_differ: sum("shifts_differ"),
        shifts_not_compared: sum("shifts_not_compared"),
        calls_forwarded: has("calls_forwarded").then(|| sum("calls_forwarded")),
        trouble,
        counters_reset: days
            .iter()
            .filter(|c| c.counters_reset)
            .map(|c| c.component.clone())
            .collect(),
    }
}

/// One mismatch counter above zero on a day ([`MISMATCH`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub counter: &'static str,
    pub words: &'static str,
    pub count: u64,
    /// The companions that counted it.
    pub components: Vec<String>,
}

/// The mismatch counters above zero in the day's figures.
pub fn mismatches(days: &[CompanionDay]) -> Vec<Mismatch> {
    MISMATCH
        .iter()
        .filter_map(|&(counter, words)| {
            let with: Vec<&CompanionDay> = days
                .iter()
                .filter(|c| c.counts.get(counter).is_some_and(|v| *v > 0))
                .collect();
            (!with.is_empty()).then(|| Mismatch {
                counter,
                words,
                count: with
                    .iter()
                    .map(|c| c.counts.get(counter).copied().unwrap_or(0))
                    .sum(),
                components: with.iter().map(|c| c.component.clone()).collect(),
            })
        })
        .collect()
}

/// ` [A 2, B 1, …]` — the three most frequent codes (nothing when none).
pub fn top_reasons(by: &[(String, u64)]) -> String {
    if by.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = by.iter().take(3).map(|(c, n)| format!("{c} {n}")).collect();
    format!(
        " [{}{}]",
        shown.join(", "),
        if by.len() > 3 { ", …" } else { "" }
    )
}

// ------------------------------------------------------------------ documents and codes

/// The documents counted on `day` for the whole PC: (type, state, count), by type and state —
/// its registers' rows and the PC's own (an older gateway's) summed.
pub async fn day_docs(
    conn: &mut SqliteConnection,
    install_id: &str,
    day: &str,
) -> sqlx::Result<Vec<(String, String, i64)>> {
    sqlx::query_as(
        "SELECT doc_type, state, SUM(count) FROM daily_docs WHERE install_id = ? AND day = ? \
         GROUP BY doc_type, state ORDER BY doc_type, state",
    )
    .bind(install_id)
    .bind(day)
    .fetch_all(&mut *conn)
    .await
}

/// The documents one register ended on `day` (a gateway that names the register):
/// (type, state, count).
pub async fn register_day_docs(
    conn: &mut SqliteConnection,
    install_id: &str,
    register_key: &str,
    day: &str,
) -> sqlx::Result<Vec<(String, String, i64)>> {
    sqlx::query_as(
        "SELECT doc_type, state, count FROM daily_docs \
         WHERE install_id = ? AND register_key = ? AND day = ? ORDER BY doc_type, state",
    )
    .bind(install_id)
    .bind(register_key)
    .bind(day)
    .fetch_all(&mut *conn)
    .await
}

/// One register's offline codes on `day` (a gateway that sends them): (received, given again
/// and already held, spent); `None` when nothing was reported for the day.
pub async fn register_day_offline_codes(
    conn: &mut SqliteConnection,
    install_id: &str,
    register_key: &str,
    day: &str,
) -> sqlx::Result<Option<(i64, i64, i64)>> {
    sqlx::query_as(
        "SELECT received, deduped, spent FROM daily_offline_codes \
         WHERE install_id = ? AND register_key = ? AND day = ?",
    )
    .bind(install_id)
    .bind(register_key)
    .bind(day)
    .fetch_optional(&mut *conn)
    .await
}

/// `отримано 2000 (ще 10 повторно, вже були), витрачено 3` — `—` for none.
pub fn offline_codes_words(codes: Option<(i64, i64, i64)>) -> String {
    match codes {
        None => "—".to_string(),
        Some((received, deduped, spent)) => {
            let again = if deduped > 0 {
                format!(" (ще {deduped} повторно, вже були)")
            } else {
                String::new()
            };
            format!("отримано {received}{again}, витрачено {spent}")
        }
    }
}

/// `SELL 140 (з них REJECTED 1), RETURN 3` — documents by type, the states other than `ACK`
/// named; `—` for none.
pub fn docs_words(docs: &[(String, String, i64)]) -> String {
    let mut by: BTreeMap<&str, (i64, Vec<String>)> = BTreeMap::new();
    for (t, s, n) in docs {
        let e = by.entry(t.as_str()).or_default();
        e.0 += n;
        if s != "ACK" {
            e.1.push(format!("{s} {n}"));
        }
    }
    if by.is_empty() {
        return "—".to_string();
    }
    by.iter()
        .map(|(t, (n, other))| {
            if other.is_empty() {
                format!("{t} {n}")
            } else {
                format!("{t} {n} (з них {})", other.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The refusals (`refusal`) or the tax service's error codes (`tax_service`) on `day`:
/// (code, count, the register ordinals — `-1` none), most first.
pub async fn day_codes(
    conn: &mut SqliteConnection,
    install_id: &str,
    day: &str,
    kind: &str,
) -> sqlx::Result<Vec<(String, i64, Vec<i64>)>> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT code, register_ordinal, count FROM daily_codes \
         WHERE install_id = ? AND day = ? AND kind = ? ORDER BY code, register_ordinal",
    )
    .bind(install_id)
    .bind(day)
    .bind(kind)
    .fetch_all(&mut *conn)
    .await?;
    let mut m: BTreeMap<String, (i64, Vec<i64>)> = BTreeMap::new();
    for (code, ord, n) in rows {
        let e = m.entry(code).or_default();
        e.0 += n;
        if !e.1.contains(&ord) {
            e.1.push(ord);
        }
    }
    let mut out: Vec<(String, i64, Vec<i64>)> =
        m.into_iter().map(|(c, (n, o))| (c, n, o)).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(out)
}

/// `VALIDATION 2 (каса №1), -5 1` — codes as one line.
pub fn codes_words(codes: &[(String, i64, Vec<i64>)]) -> String {
    codes
        .iter()
        .map(|(c, n, ords)| {
            let regs: Vec<String> = ords
                .iter()
                .filter(|o| **o >= 0)
                .map(|o| format!("№{o}"))
                .collect();
            if regs.is_empty() {
                format!("{c} {n}")
            } else {
                format!("{c} {n} (каса {})", regs.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ------------------------------------------------------------------ what is read

pub(crate) struct Pc {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub build: Option<String>,
    pub target: Option<String>,
    pub host: serde_json::Value,
    pub last_seen: Option<String>,
    pub health: String,
    pub reasons: String,
    pub clock_skew_ms: Option<i64>,
    pub pulse_clock_skew_ms: Option<i64>,
    pub pulse_at: Option<DateTime<Utc>>,
    pub pulse_event: Option<String>,
    pub first_seen: Option<DateTime<Utc>>,
    /// The newest report received (any seq).
    pub last_report: Option<DateTime<Utc>>,
    /// The newest report by seq (schema 6): rows older were not in it.
    pub latest_report_at: Option<String>,
    /// Reports its gateway set aside since installed (refused for themselves three times), as
    /// its newest report says; 0 from a gateway that does not count them.
    pub reports_set_aside: u64,
    /// What its newest report says of the gateway's own updates; `None` — an older gateway.
    pub updates: Option<prro_telemetry_contract::Updates>,
}

impl Pc {
    pub fn link(&self, now: DateTime<Utc>, silent_after: Duration) -> Link {
        link_of(
            self.pulse_at,
            self.pulse_event.as_deref(),
            now,
            silent_after,
        )
    }

    /// Its health is from a report older than the limit: shown "as of" that report.
    pub fn health_is_old(&self, now: DateTime<Utc>, limit: Duration) -> bool {
        self.last_report.is_none_or(|t| now - t > limit)
    }
}

fn link_words(l: Link) -> &'static str {
    match l {
        Link::NoPulses => "пульсів не було",
        Link::StoppedNormally => "зупинено штатно",
        Link::OnAir => "на зв'язку",
        Link::Silent => "мовчить",
    }
}

pub(crate) async fn pcs(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Pc>> {
    let rows = sqlx::query(
        "SELECT i.install_id, i.label, i.current_version, i.current_build, i.build_target, \
         i.host_json, i.last_seen_at, i.health, i.health_reasons, i.clock_skew_ms, \
         i.pulse_clock_skew_ms, p.received_at, p.event, i.first_seen_at, i.last_report_at, \
         i.latest_report_at, i.process_json, i.updates_json \
         FROM installations i LEFT JOIN pulse_last p ON p.install_id = i.install_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out: Vec<Pc> = rows
        .iter()
        .map(|r| {
            let id: String = r.get(0);
            let label: Option<String> = r.get(1);
            let host_text: Option<String> = r.get(5);
            let host: serde_json::Value = host_text
                .as_deref()
                .and_then(|t| serde_json::from_str(t).ok())
                .unwrap_or(serde_json::Value::Null);
            let at = |i: usize| r.get::<Option<String>, _>(i).as_deref().and_then(parse_ts);
            Pc {
                name: crate::names::pc_name(label.as_deref(), host_text.as_deref(), &id),
                version: r.get(2),
                build: r.get(3),
                target: r.get(4),
                host,
                last_seen: r.get(6),
                health: r.get(7),
                reasons: r.get::<Option<String>, _>(8).unwrap_or_default(),
                clock_skew_ms: r.get(9),
                pulse_clock_skew_ms: r.get(10),
                pulse_at: at(11),
                pulse_event: r.get(12),
                first_seen: at(13),
                last_report: at(14),
                latest_report_at: r.get(15),
                reports_set_aside: r
                    .get::<Option<String>, _>(16)
                    .as_deref()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                    .and_then(|p| p.get("telemetry_set_aside").and_then(|v| v.as_u64()))
                    .unwrap_or(0),
                updates: r
                    .get::<Option<String>, _>(17)
                    .and_then(|t| serde_json::from_str(&t).ok()),
                id,
            }
        })
        .collect();
    out.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    Ok(out)
}

pub(crate) struct Reg {
    pub install_id: String,
    pub ordinal: i64,
    pub fiscal_number: String,
    pub mode: String,
    pub node_mode: String,
    pub shift_state: String,
    pub held: i64,
    pub oldest: Option<i64>,
    pub offline_s: i64,
    pub free_codes: i64,
    pub key_days: Option<i64>,
    pub health: String,
    pub reasons: String,
    pub tax_number: Option<String>,
    pub org_name: Option<String>,
    pub point_name: Option<String>,
    pub address: Option<String>,
    pub shift_opened_at: Option<String>,
    pub shift_open_s: Option<i64>,
    pub chain: Option<String>,
    pub updated_at: String,
    /// In its installation's newest report (schema 6; every row before the first such report).
    pub current: bool,
}

impl Reg {
    pub fn used(&self) -> bool {
        self.health != UNUSED
    }
}

pub(crate) async fn regs(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Reg>> {
    let rows = sqlx::query(
        "SELECT r.install_id, r.ordinal, r.fiscal_number, r.node_mode, r.shift_state, \
         r.held_documents, r.oldest_non_terminal_age_s, r.offline_seconds_this_month, r.health, \
         r.health_reasons, r.tax_number, r.org_name, r.point_name, r.address, \
         r.shift_opened_at, r.shift_open_s, c.name, r.updated_at, \
         (i.latest_report_at IS NULL OR r.updated_at >= i.latest_report_at), \
         r.free_offline_codes, r.key_expires_in_days, r.mode \
         FROM registers r JOIN installations i ON i.install_id = r.install_id \
         LEFT JOIN chains c ON c.tax_number = r.tax_number \
         ORDER BY r.install_id, r.ordinal, r.fiscal_number",
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Reg {
            install_id: r.get(0),
            ordinal: r.get(1),
            fiscal_number: r.get(2),
            node_mode: r.get(3),
            shift_state: r.get(4),
            held: r.get(5),
            oldest: r.get(6),
            offline_s: r.get(7),
            health: r.get(8),
            reasons: r.get::<Option<String>, _>(9).unwrap_or_default(),
            tax_number: r.get(10),
            org_name: r.get(11),
            point_name: r.get(12),
            address: r.get(13),
            shift_opened_at: r.get(14),
            shift_open_s: r.get(15),
            chain: r.get(16),
            updated_at: r.get(17),
            current: r.get::<i64, _>(18) != 0,
            free_codes: r.get(19),
            key_days: r.get(20),
            mode: r.get(21),
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn place_of(
    names: &BTreeMap<String, String>,
    install_id: &str,
    ordinal: i64,
    fiscal_number: &str,
    tax_number: &Option<String>,
    org_name: &Option<String>,
    point_name: &Option<String>,
    address: &Option<String>,
    chain: &Option<String>,
) -> Place {
    Place {
        chain: chain.clone(),
        tax_number: tax_number.clone(),
        org_name: org_name.clone(),
        point_name: point_name.clone(),
        address: address.clone(),
        fiscal_number: Some(fiscal_number.to_string()).filter(|f| !f.trim().is_empty()),
        ordinal,
        installation: names
            .get(install_id)
            .cloned()
            .unwrap_or_else(|| crate::names::short_id(install_id)),
    }
}

impl Reg {
    pub fn place(&self, names: &BTreeMap<String, String>) -> Place {
        place_of(
            names,
            &self.install_id,
            self.ordinal,
            &self.fiscal_number,
            &self.tax_number,
            &self.org_name,
            &self.point_name,
            &self.address,
            &self.chain,
        )
    }
}

// ------------------------------------------------------------------ words

fn local_when(st: &AppState, s: &str) -> String {
    match parse_ts(s) {
        Some(t) => t
            .with_timezone(&tz_of(&st.cfg.alerts.time_zone))
            .format("%d.%m %H:%M")
            .to_string(),
        None => s.to_string(),
    }
}

/// `56_640` → `15 год 44 хв`; `600` → `10 хв`; under a minute → `<1 хв`.
pub fn duration_words(secs: i64) -> String {
    let m = secs.max(0) / 60;
    match (m / 60, m % 60) {
        (0, 0) => "<1 хв".into(),
        (0, m) => format!("{m} хв"),
        (h, 0) => format!("{h} год"),
        (h, m) => format!("{h} год {m} хв"),
    }
}

/// How long a stage of an outage took: `42 с`, `3 хв 12 с`; from an hour on as
/// [`duration_words`].
pub fn stage_words(secs: i64) -> String {
    let secs = secs.max(0);
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} с"),
        (m, _) if m >= 60 => duration_words(secs),
        (m, 0) => format!("{m} хв"),
        (m, s) => format!("{m} хв {s} с"),
    }
}

/// An offline session's state in words: how it ended, or what it is doing now.
pub fn offline_session_words(state: &str) -> &str {
    match state {
        "CLOSED" => "усі документи передано",
        "ABORTED" => "скасовано",
        "OPENING" | "OPEN" => "ще офлайн",
        "DRAINING" => "передаються документи",
        "" => "—",
        other => other,
    }
}

/// `part` of `total` as a whole percentage (`<1%` for a small non-zero share).
pub fn percent(part: u64, total: u64) -> String {
    if total == 0 {
        return "—".into();
    }
    let p = (part * 1000 / total + 5) / 10;
    if p == 0 && part > 0 {
        "<1%".into()
    } else {
        format!("{p}%")
    }
}

fn health_words(h: &str) -> &'static str {
    match h {
        "green" => "добре",
        "yellow" => "увага",
        "red" => "погано",
        _ => "невідомо",
    }
}

fn host_str(host: &serde_json::Value, key: &str) -> Option<String> {
    host.get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| crate::names::one_line(s, 60))
}

fn os_words(host: &serde_json::Value) -> String {
    let version = host_str(host, "os_version").or_else(|| host_str(host, "os_family"));
    let build = host_str(host, "os_build");
    let arch = host_str(host, "arch");
    match (version, build, arch) {
        (None, None, None) => "ОС невідома".into(),
        (v, b, a) => {
            let mut s = v.unwrap_or_else(|| "ОС".into());
            if let Some(b) = b {
                s.push_str(&format!(" ({b})"));
            }
            if let Some(a) = a {
                s.push_str(&format!(", {a}"));
            }
            s
        }
    }
}

fn program_words(pc: &Pc) -> String {
    let build = pc
        .build
        .clone()
        .or_else(|| pc.version.clone())
        .unwrap_or_else(|| "версія невідома".into());
    match &pc.target {
        Some(t) => format!("{build}, {t}"),
        None => build,
    }
}

/// A companion's state in words. The recorder inside the cashier's program (the WebCheck tee)
/// is "stale" whenever that program is closed: no fault.
pub fn companion_state_words(component: &str, state: &str) -> &'static str {
    match state {
        "alive" => "працює",
        "stale" if component.contains("tee") => "програму каси закрито",
        "stale" => "не відповідає",
        "stopped" => "зупинився сам",
        _ => "стан невідомий",
    }
}

/// The clock line when the PC's clock is off by more than [`CLOCK_YELLOW_MS`]: the gateway's
/// own reading against the tax service when there is one, else the pulses'.
fn clock_line(pc: &Pc) -> Option<String> {
    let (ms, source) = match (pc.clock_skew_ms, pc.pulse_clock_skew_ms) {
        (Some(ms), _) => (ms, "за податковою"),
        (None, Some(ms)) => (ms, "за пульсом"),
        (None, None) => return None,
    };
    (ms.unsigned_abs() > CLOCK_YELLOW_MS)
        .then(|| format!("годинник ПК {} ({source})", clock_words(ms)))
}

// ------------------------------------------------------------------ parts

/// The sections joined into messages of at most `limit` characters, broken only between
/// sections (a section longer than a message between its lines; a line longer than one is
/// cut). Each part starts with `header`'s first line and, when there are several, `(k/n)`.
pub fn split(header: &str, sections: &[String], limit: usize) -> Vec<String> {
    let title = header.lines().next().unwrap_or("");
    let room = limit.saturating_sub(header.chars().count() + 12).max(200);
    let len = |s: &str| s.chars().count();
    let mut pieces: Vec<String> = Vec::new();
    for s in sections {
        if len(s) <= room {
            pieces.push(s.clone());
            continue;
        }
        let mut cur = String::new();
        for line in s.lines() {
            let line: String = if len(line) > room {
                format!("{}…", line.chars().take(room - 1).collect::<String>())
            } else {
                line.to_string()
            };
            if !cur.is_empty() && len(&cur) + 1 + len(&line) > room {
                pieces.push(std::mem::take(&mut cur));
            }
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(&line);
        }
        if !cur.is_empty() {
            pieces.push(cur);
        }
    }
    let mut bodies: Vec<String> = Vec::new();
    let mut cur = String::new();
    for p in pieces {
        if !cur.is_empty() && len(&cur) + 2 + len(&p) > room {
            bodies.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push_str("\n\n");
        }
        cur.push_str(&p);
    }
    if !cur.is_empty() || bodies.is_empty() {
        bodies.push(cur);
    }
    let n = bodies.len();
    bodies
        .into_iter()
        .enumerate()
        .map(|(k, body)| {
            let head = match (k, n) {
                (_, 1) => header.to_string(),
                (0, _) => format!("{header} (1/{n})"),
                (k, _) => format!("{title} ({}/{n})", k + 1),
            };
            if body.is_empty() {
                head
            } else {
                format!("{head}\n\n{body}")
            }
        })
        .collect()
}

async fn recorded(conn: &mut SqliteConnection, key: &str) -> sqlx::Result<bool> {
    Ok(sqlx::query("SELECT 1 FROM alerts_log WHERE dedup_key = ?")
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?
        .is_some())
}

async fn record(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
    kind: &str,
    key: &str,
    parts: &[String],
) -> sqlx::Result<()> {
    for (i, p) in parts.iter().enumerate() {
        let k = if i == 0 {
            key.to_string()
        } else {
            format!("{key}:{}", i + 1)
        };
        enqueue_report(conn, now, kind, &k, p).await?;
    }
    Ok(())
}

/// What the monitor tick does for the reports: the midnight snapshot when it is due, and each
/// report once per local day from its hour on.
pub async fn due(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    midnight(conn, st, now).await?;
    let a = &st.cfg.alerts;
    let local = now.with_timezone(&tz_of(&a.time_zone));
    let date = local.date_naive();
    if a.morning_report && local.hour() >= a.digest_hour {
        let key = format!("{MORNING_KEY}:{date}");
        if !recorded(conn, &key).await? {
            let parts = morning(conn, st, now).await?;
            record(conn, now, MORNING_KIND, &key, &parts).await?;
        }
    }
    if a.evening_report && local.hour() >= a.evening_report_hour {
        let key = format!("{EVENING_KEY}:{date}");
        if !recorded(conn, &key).await? {
            let parts = evening(conn, st, now).await?;
            record(conn, now, EVENING_KIND, &key, &parts).await?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ midnight

/// Take the night's snapshot of open shifts — only in the first [`MIDNIGHT_WINDOW_MINUTES`]
/// after 00:00 in `time_zone`, once per night. `true` — taken now.
pub async fn midnight(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let local = now.with_timezone(&tz_of(&st.cfg.alerts.time_zone));
    if local.hour() * 60 + local.minute() >= MIDNIGHT_WINDOW_MINUTES {
        return Ok(false);
    }
    let night = local.date_naive().to_string();
    let taken =
        sqlx::query("INSERT OR IGNORE INTO midnight_snapshots (night, taken_at) VALUES (?, ?)")
            .bind(&night)
            .bind(ts(now))
            .execute(&mut *conn)
            .await?
            .rows_affected();
    if taken == 0 {
        return Ok(false);
    }
    let silent_after = Duration::minutes(st.cfg.silence.silent_after_minutes);
    let limit = st.stalled_limit();
    let pcs = pcs(conn).await?;
    let regs = regs(conn).await?;
    for pc in &pcs {
        // The last report stands while it still tells the state: on air and fresh, or
        // stopped normally (nothing changes while the gateway is down) and fresh when it
        // stopped. Silent, never pulsed, or its reports stale: unknown.
        let known = report_tells_state(
            pc.link(now, silent_after),
            pc.pulse_at,
            pc.last_report,
            now,
            limit,
        );
        // Only the registers of the newest report: one the gateway no longer has is not open.
        for r in regs.iter().filter(|r| r.install_id == pc.id && r.current) {
            if known && !shift_not_closed(&r.shift_state) {
                continue;
            }
            sqlx::query(
                "INSERT OR IGNORE INTO midnight_shifts (night, install_id, ordinal, fiscal_number, \
                 tax_number, org_name, point_name, address, state, known, opened_at, open_s, \
                 reported_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(&night)
            .bind(&r.install_id)
            .bind(r.ordinal)
            .bind(&r.fiscal_number)
            .bind(&r.tax_number)
            .bind(&r.org_name)
            .bind(&r.point_name)
            .bind(&r.address)
            .bind(&r.shift_state)
            .bind(known)
            .bind(&r.shift_opened_at)
            .bind(r.shift_open_s)
            .bind(&r.updated_at)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(true)
}

/// The morning report's part about the night: the blocks, and whether a shift was left open.
async fn midnight_blocks(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
    regs: &[Reg],
    names: &BTreeMap<String, String>,
) -> sqlx::Result<(Vec<String>, bool)> {
    let night = now
        .with_timezone(&tz_of(&st.cfg.alerts.time_zone))
        .date_naive()
        .to_string();
    let taken: Option<String> =
        sqlx::query_scalar("SELECT taken_at FROM midnight_snapshots WHERE night = ?")
            .bind(&night)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(taken) = taken else {
        return Ok((
            vec![
                "О 00:00: знімка змін немає — колектор не працював у першу годину після опівночі."
                    .into(),
            ],
            false,
        ));
    };
    let rows = sqlx::query(
        "SELECT m.install_id, m.ordinal, m.fiscal_number, m.tax_number, m.org_name, \
         m.point_name, m.address, m.state, m.known, m.opened_at, m.open_s, m.reported_at, c.name \
         FROM midnight_shifts m LEFT JOIN chains c ON c.tax_number = m.tax_number \
         WHERE m.night = ? ORDER BY m.install_id, m.ordinal",
    )
    .bind(&night)
    .fetch_all(&mut *conn)
    .await?;
    let mut open: Vec<Item> = Vec::new();
    let mut unknown: Vec<Item> = Vec::new();
    for r in &rows {
        let install_id: String = r.get(0);
        let ordinal: i64 = r.get(1);
        let fiscal: String = r.get(2);
        let place = place_of(
            names,
            &install_id,
            ordinal,
            &fiscal,
            &r.get(3),
            &r.get(4),
            &r.get(5),
            &r.get(6),
            &r.get(12),
        );
        let state: String = r.get(7);
        let known: bool = r.get(8);
        let opened: Option<String> = r.get(9);
        let open_s: Option<i64> = r.get(10);
        let reported: String = r.get(11);
        if known {
            let since = match (opened.as_deref(), open_s) {
                (Some(o), Some(s)) => format!(
                    ", відкрита {} (на час звіту {})",
                    local_when(st, o),
                    duration_words(s)
                ),
                (Some(o), None) => format!(", відкрита {}", local_when(st, o)),
                _ => ", відкрита з невідомого часу".into(),
            };
            // The register now: by its fiscal number in its installation's newest report.
            let same = |g: &&Reg| {
                g.install_id == install_id
                    && g.current
                    && if fiscal.trim().is_empty() {
                        g.ordinal == ordinal
                    } else {
                        g.fiscal_number == fiscal
                    }
            };
            let now_state = match regs.iter().find(same) {
                Some(g) if shift_not_closed(&g.shift_state) => "відкрита",
                Some(_) => "закрита",
                None => "невідомо",
            };
            open.push((place, Some(format!("{state}{since}; зараз {now_state}"))));
        } else {
            unknown.push((
                place,
                Some(format!(
                    "останній звіт {}: {state}",
                    local_when(st, &reported)
                )),
            ));
        }
    }
    let mut blocks = Vec::new();
    if open.is_empty() {
        blocks.push(if unknown.is_empty() {
            "О 00:00 усі зміни були закриті.".to_string()
        } else {
            "О 00:00 на ПК, що були на зв'язку зі свіжими звітами, усі зміни були закриті."
                .to_string()
        });
    } else {
        blocks.push(format!(
            "О 00:00 була відкрита зміна (стан за останнім звітом перед знімком о {}):",
            local_when(st, &taken)
        ));
        blocks.extend(grouped(&open));
    }
    if !unknown.is_empty() {
        blocks.push("О 00:00 невідомо — ПК мовчав або його звіти застаріли:".into());
        blocks.extend(grouped(&unknown));
    }
    Ok((blocks, !open.is_empty()))
}

// ------------------------------------------------------------------ the day of one PC

/// Service starts between `from` and `to` (UTC) and how many of them followed an unclean stop
/// (a start whose previous pulse event was a start, not a `stopping`), from the pulse events.
async fn starts(
    conn: &mut SqliteConnection,
    install_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<(u64, u64)> {
    let (from, back, to) = (ts(from), ts(from - Duration::days(30)), ts(to));
    let events: Vec<(String, String)> = sqlx::query_as(
        "SELECT received_at, event FROM pulse_events WHERE install_id = ? AND received_at >= ? \
         AND received_at < ? ORDER BY received_at, id",
    )
    .bind(install_id)
    .bind(&back)
    .bind(&to)
    .fetch_all(&mut *conn)
    .await?;
    let (mut started, mut unclean) = (0, 0);
    let mut prev: Option<&str> = None;
    for (at, ev) in &events {
        if ev == "start" && at.as_str() >= from.as_str() {
            started += 1;
            if prev == Some("start") {
                unclean += 1;
            }
        }
        prev = Some(ev.as_str());
    }
    Ok((started, unclean))
}

/// The online sales' answer times: (total, within 1 s, over 1 s, over 5 s).
fn latency_shares(rows: &[(String, String)]) -> (u64, u64, u64, u64) {
    let (mut total, mut fast, mut very_slow) = (0, 0, 0);
    for (bounds, counts) in rows {
        let bounds: Vec<u64> = serde_json::from_str(bounds).unwrap_or_default();
        let counts: Vec<u64> = serde_json::from_str(counts).unwrap_or_default();
        for (i, c) in counts.iter().enumerate() {
            total += c;
            if bounds.get(i).is_some_and(|b| *b <= 1000) {
                fast += c;
            }
            if i > 0 && bounds.get(i - 1).is_some_and(|b| *b >= 5000) {
                very_slow += c;
            }
        }
    }
    (total, fast, total - fast, very_slow)
}

/// One companion's day in words (its comparison, its recorder's calls, its trouble).
fn companion_line(c: &CompanionDay) -> Option<String> {
    let k = comparison(std::slice::from_ref(c));
    let mut parts = Vec::new();
    if k.mirrored {
        parts.push(format!(
            "віддзеркалено {}: збіглося {}, розбіжностей {}{}; не віддзеркалено {}{}{}",
            k.matched + k.diverged + k.unverified,
            k.matched,
            k.diverged,
            top_reasons(&k.diverged_by),
            k.not_mirrored,
            top_reasons(&k.not_mirrored_by),
            if k.unverified > 0 {
                format!("; не перевірено {}", k.unverified)
            } else {
                String::new()
            }
        ));
    }
    if k.shifts {
        parts.push(format!(
            "зміни: однакові {}, різні {}, не порівняно {}",
            k.shifts_equal, k.shifts_differ, k.shifts_not_compared
        ));
    }
    if let Some(n) = k.calls_forwarded {
        parts.push(format!("передано викликів {n}"));
    }
    if !k.trouble.is_empty() {
        parts.push(format!(
            "негаразди: {}",
            k.trouble
                .iter()
                .map(|(_, t, n)| format!("{t} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if c.counters_reset {
        parts.push("лічильники скинуто (рахуються від нуля)".to_string());
    }
    (!parts.is_empty()).then(|| format!("  {}: {}", c.component, parts.join("; ")))
}

/// The day's totals over the PCs (the evening report's first line).
#[derive(Default)]
struct DayTotals {
    docs: i64,
    not_final: i64,
    lat_total: u64,
    lat_fast: u64,
    starts: u64,
    unclean: u64,
}

/// One PC's figures of `day` (the shops' day) as lines — the same for today so far (evening)
/// and the closed previous day (morning): documents by type and state, those not in a final
/// state, refusals and tax-service error codes, answer times, service starts, the comparison
/// with the reference program by companion. Empty: nothing that day.
async fn pc_day_lines(
    conn: &mut SqliteConnection,
    st: &AppState,
    pc_id: &str,
    day: &str,
    mine: &[&Reg],
    totals: &mut DayTotals,
) -> sqlx::Result<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();
    let docs = day_docs(conn, pc_id, day).await?;
    if !docs.is_empty() {
        let mut by_type: BTreeMap<&str, Vec<(&str, i64)>> = BTreeMap::new();
        let mut not_final: BTreeMap<&str, i64> = BTreeMap::new();
        let mut total = 0;
        for (t, s, n) in &docs {
            by_type.entry(t).or_default().push((s, *n));
            total += n;
            if !FINAL_STATES.contains(&s.as_str()) {
                *not_final.entry(s).or_default() += n;
            }
        }
        totals.docs += total;
        lines.push(format!(
            "  документи: {total} — {}",
            by_type
                .iter()
                .map(|(t, states)| format!(
                    "{t} {} ({})",
                    states.iter().map(|(_, n)| n).sum::<i64>(),
                    states
                        .iter()
                        .map(|(s, n)| format!("{s} {n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .collect::<Vec<_>>()
                .join("; ")
        ));
        if !not_final.is_empty() {
            totals.not_final += not_final.values().sum::<i64>();
            lines.push(format!(
                "  ⚠ не у фінальному стані на час звітів дня: {} (зараз незавершений \
                 документ на {} з {})",
                not_final
                    .iter()
                    .map(|(s, n)| format!("{s} {n}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                mine.iter().filter(|r| r.oldest.is_some()).count(),
                registers_word(mine.len())
            ));
        }
    }
    let refusals = day_codes(conn, pc_id, day, "refusal").await?;
    let tax = day_codes(conn, pc_id, day, "tax_service").await?;
    if !refusals.is_empty() || !tax.is_empty() {
        let mut parts = Vec::new();
        if !refusals.is_empty() {
            parts.push(format!("відмови: {}", codes_words(&refusals)));
        }
        if !tax.is_empty() {
            parts.push(format!("помилки податкової: {}", codes_words(&tax)));
        }
        lines.push(format!("  {}", parts.join("; ")));
    }
    let lat: Vec<(String, String)> = sqlx::query_as(
        "SELECT bounds_json, counts_json FROM daily_latency WHERE install_id = ? AND day = ?",
    )
    .bind(pc_id)
    .bind(day)
    .fetch_all(&mut *conn)
    .await?;
    let (total, fast, slow, very_slow) = latency_shares(&lat);
    if total > 0 {
        totals.lat_total += total;
        totals.lat_fast += fast;
        lines.push(format!(
            "  податкова: онлайн-продажів {total}, до 1 с {}, понад 1 с {} (понад 5 с {})",
            percent(fast, total),
            percent(slow, total),
            percent(very_slow, total)
        ));
    }
    if let Some((from, to)) = day_bounds(day, st.tz()) {
        let (started, unclean) = starts(conn, pc_id, from, to).await?;
        totals.starts += started;
        totals.unclean += unclean;
        if started > 0 {
            lines.push(format!(
                "  запусків служби {started}, з них після нештатної зупинки {unclean}"
            ));
        }
    }
    for c in companion_day(conn, pc_id, day).await? {
        if let Some(l) = companion_line(&c) {
            lines.push(l);
        }
    }
    Ok(lines)
}

/// The day's mismatches of a PC (for the morning's attention line).
async fn pc_mismatches(
    conn: &mut SqliteConnection,
    pc_id: &str,
    day: &str,
) -> sqlx::Result<Vec<Mismatch>> {
    Ok(mismatches(&companion_day(conn, pc_id, day).await?))
}

// ------------------------------------------------------------------ morning

/// The morning report's parts.
pub async fn morning(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<String>> {
    let local = now.with_timezone(&tz_of(&st.cfg.alerts.time_zone));
    let header = format!("PRRO: ранкове зведення {}", local.format("%d.%m.%Y %H:%M"));
    let silent_after = Duration::minutes(st.cfg.silence.silent_after_minutes);
    let limit = st.stalled_limit();
    let today = local.format("%Y-%m-%d").to_string();
    let yesterday = day_before(&today).unwrap_or_else(|| today.clone());
    let since: Option<String> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM alerts_log WHERE kind IN (?, ?) AND created_at < ?",
    )
    .bind(MORNING_KIND)
    .bind(EVENING_KIND)
    .bind(ts(now))
    .fetch_one(&mut *conn)
    .await?;
    let (since_words, since) = match since {
        Some(s) => ("Від попереднього зведення", s),
        None => ("За добу", ts(now - Duration::hours(24))),
    };
    // New problems: log warnings apart (they raise no alert of their own; listed here).
    let new_rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT fingerprint, source, kind, code FROM problems WHERE first_seen_at > ? \
         ORDER BY first_seen_at",
    )
    .bind(&since)
    .fetch_all(&mut *conn)
    .await?;
    let (new_warnings, new_others): (Vec<_>, Vec<_>) = new_rows
        .into_iter()
        .partition(|(_, s, k, _)| crate::store::is_log_warning(s, k));
    let new_problems = new_others.len();
    let crashes: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM crash_events WHERE received_at > ?")
            .bind(&since)
            .fetch_one(&mut *conn)
            .await?;
    let pcs = pcs(conn).await?;
    let regs = regs(conn).await?;
    let names: BTreeMap<String, String> =
        pcs.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
    let silent: Vec<&str> = pcs
        .iter()
        .filter(|p| p.link(now, silent_after) == Link::Silent)
        .map(|p| p.name.as_str())
        .collect();
    let mut sections = vec![format!(
        "{since_words} (з {}): нових проблем {new_problems}, падінь {crashes}; \
         ПК мовчать: {} з {}{}",
        local_when(st, &since),
        silent.len(),
        pcs.len(),
        if silent.is_empty() {
            String::new()
        } else {
            format!(" ({})", silent.join(", "))
        }
    )];
    if !new_warnings.is_empty() {
        let mut lines = vec![format!(
            "Нові попередження журналу (без окремих сповіщень): {}",
            new_warnings.len()
        )];
        for (fp, _, _, code) in new_warnings.iter().take(10) {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT install_id FROM problem_occurrences WHERE fingerprint = ? \
                 ORDER BY install_id",
            )
            .bind(fp)
            .fetch_all(&mut *conn)
            .await?;
            let who: Vec<String> = ids
                .iter()
                .map(|i| {
                    names
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| crate::names::short_id(i))
                })
                .collect();
            lines.push(format!(
                "  · {} ({fp}) — ПК {}",
                truncate(code, 120),
                who.join(", ")
            ));
        }
        if new_warnings.len() > 10 {
            lines.push(format!("  ще {}", new_warnings.len() - 10));
        }
        sections.push(lines.join("\n"));
    }
    let mut attention: Vec<String> = Vec::new();
    let mut mismatch_pcs: Vec<String> = Vec::new();
    let mut totals = DayTotals::default();
    for pc in &pcs {
        let comps: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT component, version, state FROM companions WHERE install_id = ? \
             AND received_at >= COALESCE(?, received_at) ORDER BY component",
        )
        .bind(&pc.id)
        .bind(&pc.latest_report_at)
        .fetch_all(&mut *conn)
        .await?;
        let mine: Vec<&Reg> = regs
            .iter()
            .filter(|r| r.install_id == pc.id && r.current && r.used())
            .collect();
        let unused = regs
            .iter()
            .filter(|r| r.install_id == pc.id && r.current && !r.used())
            .count();
        let link = pc.link(now, silent_after);
        let mut needs = matches!(pc.health.as_str(), "yellow" | "red") || link == Link::Silent;
        let mut lines = vec![format!(
            "▪ ПК {} — {} · {}",
            pc.name,
            program_words(pc),
            os_words(&pc.host)
        )];
        let stalled =
            crate::silence::reports_stalled(link, pc.last_report, pc.first_seen, now, limit);
        lines.push(format!(
            "  {}, востаннє {}{}; стан{}: {}{}",
            link_words(link),
            pc.last_seen
                .as_deref()
                .map(|t| local_when(st, t))
                .unwrap_or_else(|| "—".into()),
            if stalled {
                format!(
                    "; звіти не надходять з {}",
                    pc.last_report
                        .map(|t| local_when(st, &ts(t)))
                        .unwrap_or_else(|| "початку".into())
                )
            } else {
                String::new()
            },
            match pc.last_report {
                Some(t) if pc.health_is_old(now, limit) =>
                    format!(" (станом на {})", local_when(st, &ts(t))),
                _ => String::new(),
            },
            health_words(&pc.health),
            if pc.reasons.is_empty() {
                String::new()
            } else {
                format!(" — {}", pc.reasons)
            }
        ));
        needs |= stalled;
        if let Some(c) = clock_line(pc) {
            lines.push(format!("  {c}"));
            needs = true;
        }
        let stopped = mine
            .iter()
            .filter(|r| {
                matches!(
                    r.node_mode.to_ascii_uppercase().as_str(),
                    "STOP_MODE" | "BLOCKED"
                )
            })
            .count();
        let held = mine.iter().filter(|r| r.held > 0).count();
        let old = mine
            .iter()
            .filter(|r| r.oldest.is_some_and(|a| a > DOC_YELLOW_SECS as i64))
            .count();
        lines.push(format!(
            "  кас: {} (зупинено {stopped}, з утриманими документами {held}, з документом без \
             фіналу понад {} хв {old}){}",
            mine.len(),
            DOC_YELLOW_SECS / 60,
            if unused > 0 {
                format!("; ще у списку, жодного разу не працювали: {unused}")
            } else {
                String::new()
            }
        ));
        needs |= stopped + held + old > 0;
        if !comps.is_empty() {
            lines.push(format!(
                "  супутні: {}",
                comps
                    .iter()
                    .map(|(c, v, s)| format!(
                        "{c} — {}, {}",
                        companion_state_words(c, s),
                        v.as_deref().unwrap_or("—")
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
            needs |= comps
                .iter()
                .any(|(c, _, s)| (s == "stale" || s == "stopped") && !c.contains("tee"));
        }
        // The CLOSED previous day.
        let day_lines = pc_day_lines(conn, st, &pc.id, &yesterday, &mine, &mut totals).await?;
        if day_lines.is_empty() {
            lines.push(format!("  за {}: даних немає", day_words(&yesterday)));
        } else {
            lines.push(format!("  за {}:", day_words(&yesterday)));
            lines.extend(day_lines.into_iter().map(|l| format!("  {l}")));
        }
        let m = pc_mismatches(conn, &pc.id, &yesterday).await?;
        if !m.is_empty() {
            needs = true;
            mismatch_pcs.push(format!(
                "{} ({})",
                pc.name,
                m.iter()
                    .map(|m| format!("{} {}", m.words, m.count))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if needs {
            attention.push(format!("ПК {}", pc.name));
        }
        sections.push(lines.join("\n"));
    }
    if pcs.is_empty() {
        sections.push("Установок ще немає.".into());
    }
    if !mismatch_pcs.is_empty() {
        sections.push(format!(
            "⚠ Розбіжності з еталонною програмою за {}: {}",
            day_words(&yesterday),
            mismatch_pcs.join("; ")
        ));
    }
    let shown: Vec<&Reg> = regs.iter().filter(|r| r.used() || !r.current).collect();
    if !shown.is_empty() {
        let items: Vec<Item> = shown
            .iter()
            .map(|r| {
                let said = if !r.current {
                    Some(format!(
                        "не в останньому звіті (востаннє {})",
                        local_when(st, &r.updated_at)
                    ))
                } else {
                    matches!(r.health.as_str(), "yellow" | "red").then(|| {
                        if r.reasons.is_empty() {
                            health_words(&r.health).to_string()
                        } else {
                            r.reasons.clone()
                        }
                    })
                };
                (r.place(&names), said)
            })
            .collect();
        sections.push("Каси:".into());
        sections.extend(grouped(&items));
    }
    let unused_total = regs.iter().filter(|r| r.current && !r.used()).count();
    if unused_total > 0 {
        sections.push(format!(
            "Ще у списках, жодного разу не працювали: {} (не враховуються).",
            registers_word(unused_total)
        ));
    }
    let (night, left_open) = midnight_blocks(conn, st, now, &regs, &names).await?;
    sections.extend(night);
    if left_open {
        attention.push("зміни, відкриті опівночі".into());
    }
    if !mismatch_pcs.is_empty() {
        attention.push("розбіжності з еталоном".into());
    }
    if new_problems > 0 || crashes > 0 {
        attention.push("нові проблеми чи падіння".into());
    }
    sections.push(if attention.is_empty() {
        "Усе гаразд: уваги нічого не потребує.".into()
    } else {
        format!("Потребує уваги: {}.", attention.join(", "))
    });
    Ok(split(&header, &sections, PART_CHARS))
}

// ------------------------------------------------------------------ evening

/// The evening report's parts: today (the shops' day) so far.
pub async fn evening(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<String>> {
    let local = now.with_timezone(&st.tz());
    let day = local.format("%Y-%m-%d").to_string();
    let header = format!(
        "PRRO: вечірнє зведення за {}, сьогодні до {}",
        local.format("%d.%m.%Y"),
        local.format("%H:%M")
    );
    let pcs = pcs(conn).await?;
    let regs = regs(conn).await?;
    let names: BTreeMap<String, String> =
        pcs.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
    let mut totals = DayTotals::default();
    let mut pc_sections = Vec::new();
    for pc in &pcs {
        let mine: Vec<&Reg> = regs
            .iter()
            .filter(|r| r.install_id == pc.id && r.current && r.used())
            .collect();
        let mut lines = pc_day_lines(conn, st, &pc.id, &day, &mine, &mut totals).await?;
        let offline = mine.iter().map(|r| r.offline_s).max().unwrap_or(0);
        if offline > 0 {
            lines.push(format!(
                "  офлайн з початку місяця: до {:.1} год на касу",
                offline as f64 / 3600.0
            ));
        }
        pc_sections.push(if lines.is_empty() {
            format!("▪ ПК {}: за день даних немає", pc.name)
        } else {
            format!("▪ ПК {}\n{}", pc.name, lines.join("\n"))
        });
    }
    let open: Vec<Item> = regs
        .iter()
        .filter(|r| r.current && shift_not_closed(&r.shift_state))
        .map(|r| {
            let since = match (r.shift_opened_at.as_deref(), r.shift_open_s) {
                (Some(o), Some(s)) => format!(
                    "з {} ({} на час звіту {})",
                    local_when(st, o),
                    duration_words(s),
                    local_when(st, &r.updated_at)
                ),
                (Some(o), None) => format!("з {}", local_when(st, o)),
                _ => "з невідомого часу".into(),
            };
            (r.place(&names), Some(format!("{}, {since}", r.shift_state)))
        })
        .collect();
    let mut sections = vec![format!(
        "Разом: ПК {}, документів {}{}; онлайн-продажів {}{}; запусків \
         служби {}, після нештатної зупинки {}; відкритих змін зараз {}",
        pcs.len(),
        totals.docs,
        if totals.not_final > 0 {
            format!(
                " (не у фінальному стані на час звітів {})",
                totals.not_final
            )
        } else {
            String::new()
        },
        totals.lat_total,
        if totals.lat_total > 0 {
            format!(", до 1 с {}", percent(totals.lat_fast, totals.lat_total))
        } else {
            String::new()
        },
        totals.starts,
        totals.unclean,
        open.len()
    )];
    sections.extend(pc_sections);
    if open.is_empty() {
        sections.push("Відкритих змін зараз немає.".into());
    } else {
        sections.push(
            "Відкриті зміни зараз (за останнім звітом; поки точка працює — це нормально):".into(),
        );
        sections.extend(grouped(&open));
    }
    Ok(split(&header, &sections, PART_CHARS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_report_is_split_between_sections_under_the_limit_with_numbered_heads() {
        let sections: Vec<String> = (0..40)
            .map(|i| format!("▪ ПК {i}\n{}", "довгий рядок ".repeat(20)))
            .collect();
        let parts = split(
            "PRRO: ранкове зведення 15.12.2026 09:00",
            &sections,
            PART_CHARS,
        );
        assert!(parts.len() > 1, "{}", parts.len());
        let n = parts.len();
        for (k, p) in parts.iter().enumerate() {
            assert!(
                p.chars().count() <= PART_CHARS,
                "part {k}: {}",
                p.chars().count()
            );
            assert!(p.starts_with(&format!(
                "PRRO: ранкове зведення 15.12.2026 09:00 ({}/{n})",
                k + 1
            )));
        }
        // Every section whole, in order, in exactly one part.
        let all = parts.join("\n");
        let mut at = 0;
        for s in &sections {
            let i = all[at..].find(s.as_str()).expect("a section whole");
            at += i + s.len();
        }
        // One section longer than a part: broken between its lines; one line: cut.
        let huge = vec![format!("{}\n{}", "а".repeat(5000), "б".repeat(10))];
        let parts = split("H", &huge, PART_CHARS);
        assert!(parts.iter().all(|p| p.chars().count() <= PART_CHARS));
        assert!(parts[0].contains('…') && parts.concat().contains("бббб"));
        assert_eq!(split("H", &[], PART_CHARS), ["H"]);
        assert_eq!(split("H", &["x".into()], PART_CHARS), ["H\n\nx"]);
    }

    #[test]
    fn words_for_durations_shares_and_states() {
        assert_eq!(duration_words(56_640), "15 год 44 хв");
        assert_eq!(duration_words(600), "10 хв");
        assert_eq!(duration_words(7200), "2 год");
        assert_eq!(duration_words(30), "<1 хв");
        assert_eq!(percent(1, 3), "33%");
        assert_eq!(percent(1, 1000), "<1%");
        assert_eq!(percent(0, 0), "—");
        assert!(shift_not_closed("OPENED") && shift_not_closed("CLOSING_LOCAL_PENDING_DRAIN"));
        assert!(shift_not_closed("REQUIRES_MANUAL_RECONCILIATION"));
        assert!(
            !shift_not_closed("CLOSED")
                && !shift_not_closed("CREATED")
                && !shift_not_closed("UNKNOWN")
        );
        let shares = latency_shares(&[(
            "[250,500,1000,2000,5000,10000]".into(),
            "[10,20,30,4,3,2,1]".into(),
        )]);
        assert_eq!(shares, (70, 60, 10, 3));
    }

    fn day(component: &str, counts: &[(&str, u64)]) -> CompanionDay {
        CompanionDay {
            component: component.into(),
            counts: counts.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            counters_reset: false,
        }
    }

    /// The comparison sums the mirrors, orders the codes, names the trouble by companion; the
    /// mismatch counters are `diverged` and `shifts_differ` — a not-mirrored call or an
    /// unverified one is none.
    #[test]
    fn the_comparison_sums_the_mirrors_and_only_a_differing_result_is_a_mismatch() {
        let days = vec![
            day(
                "maria304-mirror",
                &[
                    ("match", 3),
                    ("diverged", 1),
                    ("diverged.SHIFT_DIFFERS", 1),
                    ("unverified", 2),
                    ("gateway_5xx", 0),
                ],
            ),
            day(
                "webcheck-mirror",
                &[
                    ("match", 10),
                    ("diverged", 0),
                    ("not_mirrored", 3),
                    ("not_mirrored.NO_GOODS", 2),
                    ("not_mirrored.X", 1),
                    ("shifts_equal", 1),
                    ("shifts_differ", 1),
                    ("shifts_not_compared", 0),
                    ("reconcile_failed", 2),
                    ("spool_lines_pending", 4),
                ],
            ),
            day(
                "webcheck-tee",
                &[("calls_forwarded", 40), ("webcheck_threw", 1)],
            ),
        ];
        let k = comparison(&days);
        assert_eq!(
            (k.matched, k.diverged, k.unverified, k.not_mirrored),
            (13, 1, 2, 3)
        );
        assert_eq!(k.diverged_by, [("SHIFT_DIFFERS".to_string(), 1)]);
        assert_eq!(
            k.not_mirrored_by,
            [("NO_GOODS".to_string(), 2), ("X".to_string(), 1)]
        );
        assert_eq!((k.shifts_equal, k.shifts_differ), (1, 1));
        assert_eq!(k.calls_forwarded, Some(40));
        assert_eq!(
            k.trouble,
            [
                (
                    "webcheck-mirror".to_string(),
                    "spool_lines_pending".to_string(),
                    4
                ),
                (
                    "webcheck-mirror".to_string(),
                    "reconcile_failed".to_string(),
                    2
                ),
                ("webcheck-tee".to_string(), "webcheck_threw".to_string(), 1),
            ]
        );
        let m = mismatches(&days);
        assert_eq!(
            m.iter()
                .map(|m| (m.counter, m.count, m.components.clone()))
                .collect::<Vec<_>>(),
            [
                ("diverged", 1, vec!["maria304-mirror".to_string()]),
                ("shifts_differ", 1, vec!["webcheck-mirror".to_string()]),
            ]
        );
        assert!(mismatches(&[day(
            "webcheck-mirror",
            &[("match", 5), ("not_mirrored", 9), ("diverged", 0)]
        )])
        .is_empty());
    }
}
