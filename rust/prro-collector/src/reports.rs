//! The two daily reports to the Telegram chat, besides the alerts, and the midnight snapshot of
//! open shifts they use.
//!
//! * MORNING («ранкове зведення», `[alerts] digest_hour`, default 09:00 in `time_zone`) — is
//!   everything ready for the day: each PC's program (build, target), Windows, last contact,
//!   health, a clock off by more than [`CLOCK_YELLOW_MS`], its registers (stopped, holding
//!   documents, a document unfinished past [`DOC_YELLOW_SECS`]) and companions; the registers
//!   that need attention, grouped chain → business → shop (the rest counted); who had a shift
//!   open at 00:00; what happened since the previous report (new problems, crashes) and who is
//!   silent; a last line saying whether anything needs attention.
//! * EVENING («вечірнє зведення», `evening_report_hour`, default 21:00) — the day's figures per
//!   PC and in total (the UTC day, like every counter here): documents by type and state (those
//!   not in a final state named), the tax service's answer times, offline time this month,
//!   service starts and unclean stops, the companions' counters for the day; the shifts open
//!   at report time.
//!
//! Each is recorded once per local day in `alerts_log` under a per-day key — `digest:<date>`
//! (the key of the daily digest the morning report replaces: an upgrade does not send that
//! day's morning twice) and `evening:<date>`; a report longer than one Telegram message is
//! split between PCs / businesses into parts keyed `…:2`, `…:3` — and each part is sent as a
//! message of its own by [`crate::alerts::flush`]. Quiet hours do not apply to them.
//!
//! The midnight snapshot ([`midnight`]): at the first monitor tick in the first hour after
//! 00:00 in `time_zone`, once per night, every register whose last REPORTED shift state is not
//! closed — at most one report interval old — is recorded; a PC silent at that moment has its
//! registers recorded as unknown, never as closed. No snapshot is made later in the day.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Timelike, Utc};
use prro_telemetry_contract::Companion;
use sqlx::{Row, SqliteConnection};

use crate::alerts::enqueue_report;
use crate::health::{clock_words, CLOCK_YELLOW_MS, DOC_YELLOW_SECS};
use crate::names::{grouped, registers_word, Item, Place};
use crate::state::AppState;
use crate::store::tz_of;
use crate::util::{parse_day, parse_ts, truncate, ts};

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
/// The companions' counters the evening report shows (and their `diverged.<CODE>` /
/// `not_mirrored.<CODE>` relatives).
const SHOWN_COUNTERS: [&str; 7] = [
    "match",
    "diverged",
    "not_mirrored",
    "shifts_equal",
    "shifts_differ",
    "shifts_not_compared",
    "calls_forwarded",
];

pub fn shown_counter(name: &str) -> bool {
    SHOWN_COUNTERS.contains(&name)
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

// ------------------------------------------------------------------ companions' day figures

/// Keep a companion's shown counters for `day`, per run (`pid@started_at`): the first figures
/// of the day stay, the last are replaced.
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
    let run = format!(
        "{}@{}",
        c.pid.map(|p| p.to_string()).unwrap_or_default(),
        c.started_at.as_deref().unwrap_or("")
    );
    let json = serde_json::to_string(&counters).unwrap_or_default();
    sqlx::query(
        "INSERT INTO companion_counter_days (install_id, component, run, day, started_at, \
         first_json, last_json) VALUES (?,?,?,?,?,?,?) \
         ON CONFLICT(install_id, component, run, day) DO UPDATE SET last_json = excluded.last_json",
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

/// One companion's growth on a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionDay {
    pub component: String,
    pub counts: BTreeMap<String, u64>,
    /// A run that had started before the day was first seen this day: what it counted before
    /// that first report is not in.
    pub partial: bool,
}

/// Each companion's growth on `day`: for every run seen that day, its last figures less its
/// last figures of an earlier day; with none, zero when the run started that day, else its
/// first figures of the day (`partial`). A restart is a new run counted from zero — what the
/// old run counted after its last report is lost with it.
pub async fn companion_day(
    conn: &mut SqliteConnection,
    install_id: &str,
    day: &str,
) -> sqlx::Result<Vec<CompanionDay>> {
    type Row5 = (String, String, Option<String>, String, String);
    let rows: Vec<Row5> = sqlx::query_as(
        "SELECT component, run, started_at, first_json, last_json FROM companion_counter_days \
         WHERE install_id = ? AND day = ? ORDER BY component, run",
    )
    .bind(install_id)
    .bind(day)
    .fetch_all(&mut *conn)
    .await?;
    let parse = |j: &str| serde_json::from_str::<BTreeMap<String, u64>>(j).unwrap_or_default();
    let mut out: BTreeMap<String, CompanionDay> = BTreeMap::new();
    for (component, run, started_at, first, last) in rows {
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
        let started_that_day = started_at
            .as_deref()
            .and_then(parse_ts)
            .is_some_and(|t| crate::util::day(t).as_str() >= day);
        let (base, partial) = match before {
            Some(b) => (parse(&b), false),
            None if started_that_day => (BTreeMap::new(), false),
            None => (parse(&first), true),
        };
        let entry = out
            .entry(component.clone())
            .or_insert_with(|| CompanionDay {
                component,
                counts: BTreeMap::new(),
                partial: false,
            });
        entry.partial |= partial;
        for (k, v) in parse(&last) {
            let grown = v.saturating_sub(*base.get(&k).unwrap_or(&0));
            *entry.counts.entry(k).or_default() += grown;
        }
    }
    Ok(out.into_values().collect())
}

// ------------------------------------------------------------------ what is read

struct Pc {
    id: String,
    name: String,
    version: Option<String>,
    build: Option<String>,
    target: Option<String>,
    host: serde_json::Value,
    last_seen: Option<String>,
    health: String,
    reasons: String,
    clock_skew_ms: Option<i64>,
    pulse_clock_skew_ms: Option<i64>,
    pulse_at: Option<DateTime<Utc>>,
    pulse_event: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    NoPulses,
    StoppedNormally,
    OnAir,
    Silent,
}

impl Pc {
    fn link(&self, now: DateTime<Utc>, silent_after: Duration) -> Link {
        match (self.pulse_at, self.pulse_event.as_deref()) {
            (None, _) => Link::NoPulses,
            (Some(_), Some("stopping")) => Link::StoppedNormally,
            (Some(t), _) if now - t < silent_after => Link::OnAir,
            _ => Link::Silent,
        }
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

async fn pcs(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Pc>> {
    let rows = sqlx::query(
        "SELECT i.install_id, i.label, i.current_version, i.current_build, i.build_target, \
         i.host_json, i.last_seen_at, i.health, i.health_reasons, i.clock_skew_ms, \
         i.pulse_clock_skew_ms, p.received_at, p.event \
         FROM installations i LEFT JOIN pulse_last p ON p.install_id = i.install_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out: Vec<Pc> = rows
        .iter()
        .map(|r| {
            let id: String = r.get(0);
            let label: Option<String> = r.get(1);
            let host: serde_json::Value = r
                .get::<Option<String>, _>(5)
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(serde_json::Value::Null);
            let hostname = host
                .get("hostname")
                .and_then(|h| h.as_str())
                .map(str::to_string);
            let name = label
                .and_then(|l| crate::names::one_line(&l, crate::names::NAME_CHARS))
                .or_else(|| {
                    hostname.and_then(|h| crate::names::one_line(&h, crate::names::NAME_CHARS))
                })
                .unwrap_or_else(|| truncate(&id, 8).to_string());
            Pc {
                name,
                version: r.get(2),
                build: r.get(3),
                target: r.get(4),
                host,
                last_seen: r.get(6),
                health: r.get(7),
                reasons: r.get::<Option<String>, _>(8).unwrap_or_default(),
                clock_skew_ms: r.get(9),
                pulse_clock_skew_ms: r.get(10),
                pulse_at: r.get::<Option<String>, _>(11).as_deref().and_then(parse_ts),
                pulse_event: r.get(12),
                id,
            }
        })
        .collect();
    out.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    Ok(out)
}

struct Reg {
    install_id: String,
    ordinal: i64,
    fiscal_number: String,
    node_mode: String,
    shift_state: String,
    held: i64,
    oldest: Option<i64>,
    offline_s: i64,
    health: String,
    reasons: String,
    tax_number: Option<String>,
    org_name: Option<String>,
    point_name: Option<String>,
    address: Option<String>,
    shift_opened_at: Option<String>,
    shift_open_s: Option<i64>,
    chain: Option<String>,
    updated_at: String,
}

async fn regs(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Reg>> {
    let rows = sqlx::query(
        "SELECT r.install_id, r.ordinal, r.fiscal_number, r.node_mode, r.shift_state, \
         r.held_documents, r.oldest_non_terminal_age_s, r.offline_seconds_this_month, r.health, \
         r.health_reasons, r.tax_number, r.org_name, r.point_name, r.address, \
         r.shift_opened_at, r.shift_open_s, c.name, r.updated_at \
         FROM registers r LEFT JOIN chains c ON c.tax_number = r.tax_number \
         ORDER BY r.install_id, r.ordinal",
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
            .unwrap_or_else(|| truncate(install_id, 8).to_string()),
    }
}

impl Reg {
    fn place(&self, names: &BTreeMap<String, String>) -> Place {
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

fn companion_state_words(component: &str, state: &str) -> &'static str {
    match state {
        "alive" => "працює",
        "stale" if component.contains("tee") => "1С не запущено",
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
    let pcs = pcs(conn).await?;
    let regs = regs(conn).await?;
    for pc in &pcs {
        // On air, or stopped normally (nothing changes while the gateway is down): its last
        // report stands. Silent (or never pulsed): unknown.
        let known = matches!(
            pc.link(now, silent_after),
            Link::OnAir | Link::StoppedNormally
        );
        for r in regs.iter().filter(|r| r.install_id == pc.id) {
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
        let place = place_of(
            names,
            &install_id,
            ordinal,
            &r.get::<String, _>(2),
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
            let now_state = match regs
                .iter()
                .find(|g| g.install_id == install_id && g.ordinal == ordinal)
            {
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
            "О 00:00 на ПК, що були на зв'язку, усі зміни були закриті.".to_string()
        });
    } else {
        blocks.push(format!(
            "О 00:00 була відкрита зміна (стан за останнім звітом перед знімком о {}):",
            local_when(st, &taken)
        ));
        blocks.extend(grouped(&open));
    }
    if !unknown.is_empty() {
        blocks.push("О 00:00 невідомо — ПК мовчав опівночі:".into());
        blocks.extend(grouped(&unknown));
    }
    Ok((blocks, !open.is_empty()))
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
    let new_problems: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM problems WHERE first_seen_at > ?")
            .bind(&since)
            .fetch_one(&mut *conn)
            .await?;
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
    let mut attention: Vec<String> = Vec::new();
    for pc in &pcs {
        let comps: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT component, version, state FROM companions WHERE install_id = ? \
             ORDER BY component",
        )
        .bind(&pc.id)
        .fetch_all(&mut *conn)
        .await?;
        let mine: Vec<&Reg> = regs.iter().filter(|r| r.install_id == pc.id).collect();
        let link = pc.link(now, silent_after);
        let mut needs = matches!(pc.health.as_str(), "yellow" | "red") || link == Link::Silent;
        let mut lines = vec![format!(
            "▪ ПК {} — {} · {}",
            pc.name,
            program_words(pc),
            os_words(&pc.host)
        )];
        lines.push(format!(
            "  {}, востаннє {}; стан: {}{}",
            link_words(link),
            pc.last_seen
                .as_deref()
                .map(|t| local_when(st, t))
                .unwrap_or_else(|| "—".into()),
            health_words(&pc.health),
            if pc.reasons.is_empty() {
                String::new()
            } else {
                format!(" — {}", pc.reasons)
            }
        ));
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
             фіналу понад {} хв {old})",
            mine.len(),
            DOC_YELLOW_SECS / 60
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
        if needs {
            attention.push(format!("ПК {}", pc.name));
        }
        sections.push(lines.join("\n"));
    }
    if pcs.is_empty() {
        sections.push("Установок ще немає.".into());
    }
    if !regs.is_empty() {
        let items: Vec<Item> = regs
            .iter()
            .map(|r| {
                let said = matches!(r.health.as_str(), "yellow" | "red").then(|| {
                    if r.reasons.is_empty() {
                        health_words(&r.health).to_string()
                    } else {
                        r.reasons.clone()
                    }
                });
                (r.place(&names), said)
            })
            .collect();
        sections.push("Каси:".into());
        sections.extend(grouped(&items));
    }
    let (night, left_open) = midnight_blocks(conn, st, now, &regs, &names).await?;
    sections.extend(night);
    if left_open {
        attention.push("зміни, відкриті опівночі".into());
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

/// Service starts on `day` and how many of them followed an unclean stop (a start whose
/// previous pulse event was a start, not a `stopping`), from the pulse events.
async fn starts(
    conn: &mut SqliteConnection,
    install_id: &str,
    day: &str,
) -> sqlx::Result<(u64, u64)> {
    let Some(d) = parse_day(day) else {
        return Ok((0, 0));
    };
    let from = (d - Duration::days(30)).format("%Y-%m-%d").to_string();
    let to = (d + Duration::days(1)).format("%Y-%m-%d").to_string();
    let events: Vec<(String, String)> = sqlx::query_as(
        "SELECT received_at, event FROM pulse_events WHERE install_id = ? AND received_at >= ? \
         AND received_at < ? ORDER BY received_at, id",
    )
    .bind(install_id)
    .bind(&from)
    .bind(&to)
    .fetch_all(&mut *conn)
    .await?;
    let (mut started, mut unclean) = (0, 0);
    let mut prev: Option<&str> = None;
    for (at, ev) in &events {
        if ev == "start" && at.as_str() >= day {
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

fn top_reasons(c: &CompanionDay, prefix: &str) -> String {
    let mut r: Vec<(&str, u64)> = c
        .counts
        .iter()
        .filter_map(|(k, v)| k.strip_prefix(prefix).map(|code| (code, *v)))
        .filter(|(_, v)| *v > 0)
        .collect();
    if r.is_empty() {
        return String::new();
    }
    r.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let more = r.len() > 3;
    let shown: Vec<String> = r.iter().take(3).map(|(c, n)| format!("{c} {n}")).collect();
    format!(" [{}{}]", shown.join(", "), if more { ", …" } else { "" })
}

fn companion_line(c: &CompanionDay) -> Option<String> {
    let g = |k: &str| *c.counts.get(k).unwrap_or(&0);
    let has = |k: &str| c.counts.contains_key(k);
    let mut parts = Vec::new();
    if has("match") || has("diverged") || has("not_mirrored") {
        parts.push(format!(
            "віддзеркалено {}: збіглося {}, розбіжностей {}{}; не віддзеркалено {}{}",
            g("match") + g("diverged"),
            g("match"),
            g("diverged"),
            top_reasons(c, "diverged."),
            g("not_mirrored"),
            top_reasons(c, "not_mirrored.")
        ));
    }
    if has("shifts_equal") || has("shifts_differ") || has("shifts_not_compared") {
        parts.push(format!(
            "зміни: однакові {}, різні {}, не порівняно {}",
            g("shifts_equal"),
            g("shifts_differ"),
            g("shifts_not_compared")
        ));
    }
    if has("calls_forwarded") {
        parts.push(format!("передано викликів {}", g("calls_forwarded")));
    }
    (!parts.is_empty()).then(|| {
        format!(
            "  {}: {}{}",
            c.component,
            parts.join("; "),
            if c.partial {
                " (неповно: процес працював і до першого звіту дня)"
            } else {
                ""
            }
        )
    })
}

/// The evening report's parts.
pub async fn evening(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<String>> {
    let day = crate::util::day(now);
    let header = format!(
        "PRRO: вечірнє зведення за {} (доба UTC)",
        now.format("%d.%m.%Y")
    );
    let pcs = pcs(conn).await?;
    let regs = regs(conn).await?;
    let names: BTreeMap<String, String> =
        pcs.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
    let (mut docs_total, mut not_final_total) = (0i64, 0i64);
    let (mut lat_total, mut lat_fast) = (0u64, 0u64);
    let (mut starts_total, mut unclean_total) = (0u64, 0u64);
    let mut pc_sections = Vec::new();
    for pc in &pcs {
        let mine: Vec<&Reg> = regs.iter().filter(|r| r.install_id == pc.id).collect();
        let mut lines: Vec<String> = Vec::new();
        let docs: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT doc_type, state, count FROM daily_docs WHERE install_id = ? AND day = ? \
             ORDER BY doc_type, state",
        )
        .bind(&pc.id)
        .bind(&day)
        .fetch_all(&mut *conn)
        .await?;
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
            docs_total += total;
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
                not_final_total += not_final.values().sum::<i64>();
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
        let lat: Vec<(String, String)> = sqlx::query_as(
            "SELECT bounds_json, counts_json FROM daily_latency WHERE install_id = ? AND day = ?",
        )
        .bind(&pc.id)
        .bind(&day)
        .fetch_all(&mut *conn)
        .await?;
        let (total, fast, slow, very_slow) = latency_shares(&lat);
        if total > 0 {
            lat_total += total;
            lat_fast += fast;
            lines.push(format!(
                "  податкова: онлайн-продажів {total}, до 1 с {}, понад 1 с {} (понад 5 с {})",
                percent(fast, total),
                percent(slow, total),
                percent(very_slow, total)
            ));
        }
        let offline = mine.iter().map(|r| r.offline_s).max().unwrap_or(0);
        if offline > 0 {
            lines.push(format!(
                "  офлайн з початку місяця: до {:.1} год на касу",
                offline as f64 / 3600.0
            ));
        }
        let (started, unclean) = starts(conn, &pc.id, &day).await?;
        starts_total += started;
        unclean_total += unclean;
        if started > 0 {
            lines.push(format!(
                "  запусків служби {started}, з них після нештатної зупинки {unclean}"
            ));
        }
        for c in companion_day(conn, &pc.id, &day).await? {
            if let Some(l) = companion_line(&c) {
                lines.push(l);
            }
        }
        pc_sections.push(if lines.is_empty() {
            format!("▪ ПК {}: за день даних немає", pc.name)
        } else {
            format!("▪ ПК {}\n{}", pc.name, lines.join("\n"))
        });
    }
    let open: Vec<Item> = regs
        .iter()
        .filter(|r| shift_not_closed(&r.shift_state))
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
        "Разом: ПК {}, документів {docs_total}{}; онлайн-продажів {lat_total}{}; запусків \
         служби {starts_total}, після нештатної зупинки {unclean_total}; відкритих змін зараз {}",
        pcs.len(),
        if not_final_total > 0 {
            format!(" (не у фінальному стані на час звітів {not_final_total})")
        } else {
            String::new()
        },
        if lat_total > 0 {
            format!(", до 1 с {}", percent(lat_fast, lat_total))
        } else {
            String::new()
        },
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
}
