//! K4 — this PC's clock against the tax service's (bd PRRO_GATE-uy5).
//!
//! A receipt carries this PC's time, and the offline limits (24 h a session, 168 h a month)
//! are counted on it: a wrong clock means wrong fiscal times. At start and every
//! `[clock_check] interval_seconds` the service asks the tax service's clock (`ServerState`,
//! an unsigned read-only command of the command API, `transports::dps_cmd`) and compares it
//! with its own at the MIDDLE of the round trip — the moment the tax service most likely read
//! its clock ([`Reading::skew`]); a round trip over [`MAX_ROUND_TRIP`] is not trusted.
//!
//! * |skew| over `max_skew_seconds` → a WARN in the log at every such check; ONE audit row
//!   when the clock goes wrong ([`EVENT_SKEWED`]) and one when it is right again
//!   ([`EVENT_BACK_ON_TIME`]) — never a row per check; and a banner on the admin overview
//!   until the clock is right again. The last audited state survives a restart
//!   ([`seed_from_audit`]), so a restart writes no second row for the same state.
//! * No answer, an unreadable one, a round trip too long → NO verdict: neither "on time" nor
//!   "wrong"; the last verdict stays. After [`FAILURES_BEFORE_NOTICE`] such checks in a row
//!   the overview says the clock could not be checked.
//!
//! **This never sets the clock and never blocks a sale** — nothing here writes anything but
//! its own audit rows, holds no lease and is read by nothing on the fiscal path. Fixing the
//! clock is the operator's job (Windows time settings).
//!
//! Which registers count: the tax service has ONE clock and the command API one address, so
//! one question per check serves the whole gateway — asked only while the gateway has at
//! least one PRODUCTION register by the demo rule (`dps_cmd::command_api_access`; the demo
//! server has no command API), and only when `[supervisor.dps] command_url` is set.
//!
//! Network I/O is never inside a transaction: the question is put first, the audit row (a
//! single INSERT) written after.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::config::SupervisorCfg;
use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, fiscal_number_config};
use crate::services::time_budget::Clock;
use crate::transports::dps_cmd::{CmdOutcome, CommandApiAccess, DpsCommandClient};

/// The longest round trip whose answer is judged. The midpoint is right to half the round
/// trip; past 10 s (±5 s) the reading says too little.
pub const MAX_ROUND_TRIP: Duration = Duration::from_secs(10);

/// How many checks in a row without a verdict before the overview says so.
pub const FAILURES_BEFORE_NOTICE: u32 = 3;

/// The audit rows' entity: the gateway's PC clock.
pub const AUDIT_ENTITY_TYPE: &str = "gateway";
pub const AUDIT_ENTITY_ID: &str = "pc_clock";
/// The clock went wrong (Warning).
pub const EVENT_SKEWED: &str = "PC_CLOCK_SKEWED";
/// The clock is right again (Info).
pub const EVENT_BACK_ON_TIME: &str = "PC_CLOCK_OK";

// ── one reading ──────────────────────────────────────────────────────────────────────────────

/// One reading of the tax service's clock: this PC's time when the question went and when
/// the answer came, and the tax service's time in the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub sent_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub server_time: DateTime<Utc>,
}

impl Reading {
    pub fn round_trip(&self) -> chrono::Duration {
        self.received_at - self.sent_at
    }

    /// This PC's time in the middle of the round trip.
    pub fn local_midpoint(&self) -> DateTime<Utc> {
        self.sent_at + self.round_trip() / 2
    }

    /// How far this PC's clock is AHEAD of the tax service's (negative: behind).
    pub fn skew(&self) -> chrono::Duration {
        self.local_midpoint() - self.server_time
    }
}

/// What a reading says about the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    OnTime,
    Skewed,
}

/// `skew` against the largest difference still on time: over it — [`Verdict::Skewed`].
pub fn judge(skew: chrono::Duration, max_skew: Duration) -> Verdict {
    if u128::from(skew.num_milliseconds().unsigned_abs()) > max_skew.as_millis() {
        Verdict::Skewed
    } else {
        Verdict::OnTime
    }
}

// ── the state the admin page reads ───────────────────────────────────────────────────────────

/// A verdict, the skew it was made on and when (this PC's time at the reading).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Judged {
    pub verdict: Verdict,
    pub skew_ms: i64,
    pub at: DateTime<Utc>,
}

/// What the overview shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClockStatus {
    /// The last verdict (a failed check leaves it as it was).
    pub last: Option<Judged>,
    /// Checks in a row without a verdict.
    pub consecutive_failures: u32,
}

impl ClockStatus {
    /// The last verdict, when it is "wrong" — the banner.
    pub fn skewed(&self) -> Option<&Judged> {
        self.last
            .as_ref()
            .filter(|judged| judged.verdict == Verdict::Skewed)
    }

    /// The last [`FAILURES_BEFORE_NOTICE`] checks gave no verdict.
    pub fn unverified(&self) -> bool {
        self.consecutive_failures >= FAILURES_BEFORE_NOTICE
    }
}

#[derive(Debug, Default)]
struct Inner {
    status: ClockStatus,
    /// The state the audit log holds (the last row written), for the one-row-per-change rule.
    audited: Option<Verdict>,
}

/// The check's state, shared by the loop (writes) and the admin page (reads).
#[derive(Debug, Clone, Default)]
pub struct ClockCheck(Arc<Mutex<Inner>>);

impl ClockCheck {
    pub fn status(&self) -> ClockStatus {
        self.lock().status.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding this lock leaves plain data behind: keep using it.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// ── one check ────────────────────────────────────────────────────────────────────────────────

/// What one check came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A verdict.
    Judged(Judged),
    /// No verdict — why (for the log).
    NoVerdict(String),
    /// The gateway has no production register: nothing was asked.
    NothingToCheck,
}

/// Whether any register of the gateway is a production one by the demo rule.
async fn has_production_register(
    pool: &SqlitePool,
    supervisor: &SupervisorCfg,
) -> Result<bool, sqlx::Error> {
    let registers: Vec<_> = fiscal_number_config::list_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.fiscal_number, r.fiscal_mode))
        .collect();
    Ok(registers.iter().any(|(fiscal_number, _)| {
        matches!(
            crate::admin::register_command_access(supervisor, &registers, fiscal_number),
            Ok(CommandApiAccess::Production)
        )
    }))
}

/// Ask the tax service's clock once (only while the gateway has a production register) and
/// record what came of it in `check`: the verdict, the audit row of a change, the WARN.
pub async fn check_once(
    pool: &SqlitePool,
    supervisor: &SupervisorCfg,
    client: &dyn DpsCommandClient,
    clock: &dyn Clock,
    max_skew: Duration,
    check: &ClockCheck,
) -> Outcome {
    match has_production_register(pool, supervisor).await {
        Ok(true) => {}
        Ok(false) => {
            // Nothing to compare with: nothing is shown either.
            check.lock().status = ClockStatus::default();
            return Outcome::NothingToCheck;
        }
        Err(e) => return failed(check, format!("the registers could not be read: {e}")),
    }

    let sent_at = clock.now_utc();
    let answer = client.server_state().await;
    let received_at = clock.now_utc();
    let state = match answer {
        CmdOutcome::Ok(state) => state,
        other => {
            return failed(
                check,
                other.describe().unwrap_or_else(|| "no answer".to_string()),
            )
        }
    };
    let Some(stamp) = state.timestamp else {
        return failed(check, "the answer carries no Timestamp".to_string());
    };
    let server_time = match DateTime::parse_from_rfc3339(stamp.trim()) {
        Ok(t) => t.with_timezone(&Utc),
        Err(e) => {
            return failed(
                check,
                format!("the Timestamp {stamp:?} cannot be read: {e}"),
            )
        }
    };
    let reading = Reading {
        sent_at,
        received_at,
        server_time,
    };
    let round_trip = reading.round_trip();
    if round_trip < chrono::Duration::zero()
        || chrono::Duration::from_std(MAX_ROUND_TRIP).is_ok_and(|max| round_trip > max)
    {
        return failed(
            check,
            format!(
                "the round trip took {} ms — too long (or the clock moved) to judge",
                round_trip.num_milliseconds()
            ),
        );
    }

    let skew = reading.skew();
    let judged = Judged {
        verdict: judge(skew, max_skew),
        skew_ms: skew.num_milliseconds(),
        at: reading.local_midpoint(),
    };
    if judged.verdict == Verdict::Skewed {
        // Never fixed here and never a reason to refuse a sale: the operator sets the clock.
        tracing::warn!(
            target: "prro::runtime::clock_check",
            skew_ms = judged.skew_ms,
            max_skew_seconds = max_skew.as_secs(),
            server_time = %server_time.to_rfc3339(),
            "this PC's clock differs from the tax service's by more than allowed — \
             set the time in Windows (receipts carry this PC's time)"
        );
    }

    let audited = check.lock().audited;
    let event = match (audited, judged.verdict) {
        (Some(Verdict::Skewed), Verdict::Skewed) => None,
        (_, Verdict::Skewed) => Some((EVENT_SKEWED, Severity::Warning)),
        (Some(Verdict::Skewed), Verdict::OnTime) => Some((EVENT_BACK_ON_TIME, Severity::Info)),
        (_, Verdict::OnTime) => None,
    };
    let mut audited_now = audited;
    if let Some((event_type, severity)) = event {
        let payload = serde_json::json!({
            "skew_ms": judged.skew_ms,
            "max_skew_seconds": max_skew.as_secs(),
            "round_trip_ms": round_trip.num_milliseconds(),
            "server_time": server_time.to_rfc3339(),
            "checked_at": judged.at.to_rfc3339(),
        })
        .to_string();
        match audit_log::append(
            pool,
            AUDIT_ENTITY_TYPE,
            AUDIT_ENTITY_ID,
            event_type,
            severity,
            None,
            Some(&payload),
        )
        .await
        {
            Ok(_) => audited_now = Some(judged.verdict),
            // Not recorded: the next check tries the same row again.
            Err(e) => tracing::error!(
                target: "prro::runtime::clock_check",
                error = %e,
                event_type,
                "the PC-clock audit row could not be written"
            ),
        }
    }

    let mut inner = check.lock();
    inner.audited = audited_now;
    inner.status = ClockStatus {
        last: Some(judged),
        consecutive_failures: 0,
    };
    Outcome::Judged(judged)
}

fn failed(check: &ClockCheck, why: String) -> Outcome {
    tracing::info!(
        target: "prro::runtime::clock_check",
        reason = %why,
        "the PC clock could not be checked against the tax service (no verdict)"
    );
    let mut inner = check.lock();
    inner.status.consecutive_failures = inner.status.consecutive_failures.saturating_add(1);
    Outcome::NoVerdict(why)
}

/// Take the last state the audit log holds — so a restart writes no second row for the same
/// state — and, when it is "wrong", show it until the first check says otherwise.
pub async fn seed_from_audit(pool: &SqlitePool, check: &ClockCheck) -> Result<(), sqlx::Error> {
    let rows = audit_log::list_for_entity(pool, AUDIT_ENTITY_TYPE, AUDIT_ENTITY_ID, 1).await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(());
    };
    let verdict = match row.event_type.as_str() {
        EVENT_SKEWED => Verdict::Skewed,
        EVENT_BACK_ON_TIME => Verdict::OnTime,
        _ => return Ok(()),
    };
    let payload: Option<serde_json::Value> = row
        .event_payload_json
        .as_deref()
        .and_then(|p| serde_json::from_str(p).ok());
    let judged = payload.and_then(|p| {
        let skew_ms = p.get("skew_ms")?.as_i64()?;
        let at = DateTime::parse_from_rfc3339(p.get("checked_at")?.as_str()?).ok()?;
        Some(Judged {
            verdict,
            skew_ms,
            at: at.with_timezone(&Utc),
        })
    });
    let mut inner = check.lock();
    inner.audited = Some(verdict);
    if verdict == Verdict::Skewed && inner.status.last.is_none() {
        inner.status.last = judged;
    }
    Ok(())
}

// ── the loop ─────────────────────────────────────────────────────────────────────────────────

/// How the loop runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub interval: Duration,
    pub max_skew: Duration,
}

/// The loop: [`seed_from_audit`], then [`check_once`] at once and every `settings.interval`
/// until the shutdown watch flips. A check in progress is dropped at shutdown (it only reads,
/// and its one audit row is a single INSERT). Returns `Ok(())` only — a failed check is
/// logged, never the end of the loop.
pub fn spawn_loop(
    pool: SqlitePool,
    supervisor: SupervisorCfg,
    client: Arc<dyn DpsCommandClient>,
    clock: Arc<dyn Clock>,
    settings: Settings,
    check: ClockCheck,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        if let Err(e) = seed_from_audit(&pool, &check).await {
            tracing::error!(
                target: "prro::runtime::clock_check",
                error = %e,
                "the last PC-clock audit row could not be read"
            );
        }
        let mut iv = tokio::time::interval(settings.interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => return Ok(()),
                        _ = check_once(
                            &pool,
                            &supervisor,
                            client.as_ref(),
                            clock.as_ref(),
                            settings.max_skew,
                            &check,
                        ) => {}
                    }
                }
            }
        }
    })
}

/// The loop as the service runs it, when `[clock_check] enabled` and `[supervisor.dps]
/// command_url` is set: the unsigned command client at that address (its whole exchange
/// capped at [`MAX_ROUND_TRIP`] — a slower answer is not judged anyway) and the system
/// clock. `None` — not run (said in the log).
pub fn spawn_if_configured(
    app: &crate::App,
    check: ClockCheck,
    shutdown_rx: watch::Receiver<bool>,
) -> Option<JoinHandle<anyhow::Result<()>>> {
    use crate::transports::dps_cmd::{CommandClientSettings, UnsignedCommandClient};

    let cfg = &app.config().clock_check;
    if !cfg.enabled {
        tracing::info!(
            target: "prro::runtime::clock_check",
            "PC-clock check disabled (clock_check.enabled = false)"
        );
        return None;
    }
    let Some(url) = app.config().supervisor.dps_command_url() else {
        tracing::info!(
            target: "prro::runtime::clock_check",
            "PC-clock check not run: no command API address ([supervisor.dps] command_url)"
        );
        return None;
    };
    let (interval, interval_clamped) = cfg.clamped_interval_seconds();
    let (max_skew, skew_clamped) = cfg.clamped_max_skew_seconds();
    if interval_clamped || skew_clamped {
        tracing::warn!(
            target: "prro::runtime::clock_check",
            raw_interval = cfg.interval_seconds,
            interval,
            raw_max_skew = cfg.max_skew_seconds,
            max_skew,
            "clock_check settings out of bounds; clamped"
        );
    }
    let client = UnsignedCommandClient::new(CommandClientSettings {
        connect_timeout: Duration::from_secs(5),
        timeout: MAX_ROUND_TRIP,
        ..CommandClientSettings::new(url)
    });
    Some(spawn_loop(
        app.db().clone(),
        app.config().supervisor.clone(),
        Arc::new(client),
        Arc::new(crate::services::time_budget::SystemClock),
        Settings {
            interval: Duration::from_secs(interval),
            max_skew: Duration::from_secs(max_skew),
        },
        check,
        shutdown_rx,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_765_000_000 + secs, 0).single().unwrap()
    }

    #[test]
    fn the_skew_is_taken_at_the_middle_of_the_round_trip() {
        let reading = Reading {
            sent_at: at(0),
            received_at: at(8),
            server_time: at(4),
        };
        assert_eq!(reading.local_midpoint(), at(4));
        assert_eq!(reading.skew(), chrono::Duration::zero());
        let ahead = Reading {
            server_time: at(-56),
            ..reading
        };
        assert_eq!(ahead.skew(), chrono::Duration::seconds(60));
    }

    #[test]
    fn over_the_threshold_is_skewed_at_it_is_on_time() {
        let max = Duration::from_secs(60);
        assert_eq!(judge(chrono::Duration::seconds(60), max), Verdict::OnTime);
        assert_eq!(judge(chrono::Duration::seconds(-60), max), Verdict::OnTime);
        assert_eq!(
            judge(chrono::Duration::milliseconds(60_001), max),
            Verdict::Skewed
        );
        assert_eq!(
            judge(chrono::Duration::milliseconds(-60_001), max),
            Verdict::Skewed
        );
        assert_eq!(judge(chrono::Duration::zero(), max), Verdict::OnTime);
    }
}
