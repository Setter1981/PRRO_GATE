//! Retention: raw reports, cases, receipts and event rows age out; aggregates (installations,
//! registers, counters, problems, occurrences, crash groups) stay. Freed pages go back to the
//! disk (incremental vacuum) and the WAL is checkpointed.

use chrono::Duration;

use crate::state::AppState;
use crate::util::{day, ts};

pub async fn run(st: &AppState) -> anyhow::Result<u64> {
    let r = &st.cfg.retention;
    let _w = st.write_lock.lock().await;
    let now = st.now();
    let before = |days: i64| ts(now - Duration::days(days));
    let mut removed = 0;
    for (sql, cutoff) in [
        (
            "DELETE FROM reports_raw WHERE received_at < ?",
            before(r.raw_reports_days),
        ),
        (
            "DELETE FROM cases WHERE received_at < ?",
            before(r.cases_days),
        ),
        (
            "DELETE FROM report_receipts WHERE received_at < ?",
            before(r.receipts_days),
        ),
        (
            "DELETE FROM pulse_events WHERE received_at < ?",
            before(r.events_days),
        ),
        (
            "DELETE FROM crash_events WHERE received_at < ?",
            before(r.events_days),
        ),
        (
            "DELETE FROM user_reports WHERE received_at < ?",
            before(r.events_days),
        ),
        (
            "DELETE FROM alerts_log WHERE created_at < ?",
            before(r.events_days),
        ),
        (
            "DELETE FROM admission_cards WHERE state = 'waiting' AND last_seen_at < ?",
            before(r.waiting_days),
        ),
        ("DELETE FROM telegram_sends WHERE sent_at < ?", before(2)),
        (
            "DELETE FROM pulse_hours WHERE day < ?",
            day(now - Duration::days(r.events_days)),
        ),
        (
            "DELETE FROM install_daily_bytes WHERE day < ?",
            day(now - Duration::days(3)),
        ),
        (
            "DELETE FROM companion_counter_days WHERE day < ?",
            day(now - Duration::days(r.events_days)),
        ),
        (
            "DELETE FROM midnight_shifts WHERE night < ?",
            day(now - Duration::days(r.events_days)),
        ),
        (
            "DELETE FROM midnight_snapshots WHERE night < ?",
            day(now - Duration::days(r.events_days)),
        ),
        (
            "DELETE FROM offline_sessions WHERE updated_at < ?",
            before(r.events_days),
        ),
    ] {
        removed += sqlx::query(sql)
            .bind(cutoff)
            .execute(&st.pool)
            .await?
            .rows_affected();
    }
    sqlx::query("PRAGMA incremental_vacuum")
        .fetch_all(&st.pool)
        .await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_all(&st.pool)
        .await?;
    if removed > 0 {
        tracing::info!(removed, "retention");
    }
    Ok(removed)
}
