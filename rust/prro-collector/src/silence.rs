//! The monitor (one tick a minute): silence, "did not come up", registers stopped too long, the
//! collector's own quota, the midnight snapshot of open shifts and the morning and evening
//! reports (`crate::reports`), and — hourly — retention.
//!
//! Register PCs are switched off at night, so silence alone is not news:
//! * **silent** — pulses stopped with no `stopping` pulse before them, for
//!   `silent_after_minutes`, outside the installation's quiet hours;
//! * **did not come up** — no pulse today by the hour the installation usually starts (learned
//!   from the last 7 days' hourly bitmap: the median first hour of the days it worked) + grace,
//!   on a weekday it worked last week, with enough history.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Timelike, Utc};
use sqlx::{Row, SqliteConnection};

use crate::alerts::enqueue;
use crate::state::AppState;
use crate::store::{install_name, tz_of};
use crate::util::{parse_ts, ts};

/// How a PC is linked, by its newest pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    NoPulses,
    StoppedNormally,
    OnAir,
    Silent,
}

/// The link from the newest pulse's arrival and event: no pulse yet; its last one was
/// `stopping`; a pulse within `silent_after`; else silent.
pub fn link_of(
    pulse_at: Option<DateTime<Utc>>,
    event: Option<&str>,
    now: DateTime<Utc>,
    silent_after: Duration,
) -> Link {
    match (pulse_at, event) {
        (None, _) => Link::NoPulses,
        (Some(_), Some("stopping")) => Link::StoppedNormally,
        (Some(t), _) if now - t < silent_after => Link::OnAir,
        _ => Link::Silent,
    }
}

/// Reports stalled: the PC is on air (its pulses arrive) and its newest report — or, before
/// any report, its enrollment — is older than `limit`.
pub fn reports_stalled(
    link: Link,
    last_report: Option<DateTime<Utc>>,
    first_seen: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    limit: Duration,
) -> bool {
    link == Link::OnAir && last_report.or(first_seen).is_some_and(|t| now - t > limit)
}

/// Whether the newest report still tells the PC's state: on air — it is at most `limit` old;
/// stopped normally — it was at most `limit` old when the gateway stopped (nothing changes
/// while the gateway is down); silent or never pulsed — no.
pub fn report_tells_state(
    link: Link,
    pulse_at: Option<DateTime<Utc>>,
    last_report: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    limit: Duration,
) -> bool {
    let Some(report) = last_report else {
        return false;
    };
    match (link, pulse_at) {
        (Link::OnAir, _) => now - report <= limit,
        (Link::StoppedNormally, Some(stopped)) => stopped - report <= limit,
        _ => false,
    }
}

/// `HH:MM` → minutes after midnight.
pub fn parse_hm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Whether `minute` (after local midnight) is inside `[from, to)`, which may wrap midnight.
pub fn in_quiet(minute: u32, from: u32, to: u32) -> bool {
    match from.cmp(&to) {
        std::cmp::Ordering::Equal => false,
        std::cmp::Ordering::Less => minute >= from && minute < to,
        std::cmp::Ordering::Greater => minute >= from || minute < to,
    }
}

/// The usual start hour from the last 7 days' bitmaps (`day` → bitmap), if the installation is
/// expected to start on `today`: it worked on the same weekday last week and on at least
/// `min_days` of the last 7.
pub fn expected_start(
    today: NaiveDate,
    bitmaps: &HashMap<NaiveDate, i64>,
    min_days: u32,
) -> Option<u32> {
    let mut firsts: Vec<u32> = (1..=7)
        .filter_map(|d| bitmaps.get(&(today - Duration::days(d))))
        .filter(|b| **b & 0xFF_FFFF != 0)
        .map(|b| (b & 0xFF_FFFF).trailing_zeros())
        .collect();
    let last_week = bitmaps
        .get(&(today - Duration::days(7)))
        .copied()
        .unwrap_or(0);
    if last_week & 0xFF_FFFF == 0 || (firsts.len() as u32) < min_days.max(1) {
        return None;
    }
    firsts.sort_unstable();
    Some(firsts[(firsts.len() - 1) / 2])
}

pub async fn tick(st: &AppState) -> anyhow::Result<()> {
    let used = crate::limits::db_used_bytes(&st.pool).await?;
    let free = st.disk.free_bytes();
    {
        let _w = st.write_lock.lock().await;
        let now = st.now();
        let mut tx = st.pool.begin().await?;
        silence(&mut tx, st, now).await?;
        stalled_reports(&mut tx, st, now).await?;
        stopped_registers(&mut tx, st, now).await?;
        quota(&mut tx, st, now, used, free).await?;
        crate::reports::due(&mut tx, st, now).await?;
        tx.commit().await?;
    }
    let due = {
        let mut last = st.last_retention.lock().unwrap();
        let now = st.now();
        let due = last.is_none_or(|t| now - t >= Duration::hours(1));
        if due {
            *last = Some(now);
        }
        due
    };
    if due {
        crate::retention::run(st).await?;
    }
    Ok(())
}

async fn silence(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let rows = sqlx::query(
        "SELECT i.install_id, i.time_zone, i.quiet_from, i.quiet_to, i.silent_alerted_at, \
         p.received_at, p.event FROM installations i JOIN pulse_last p ON p.install_id = i.install_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let cfg = &st.cfg.silence;
    for row in rows {
        let id: String = row.get(0);
        let tz = tz_of(&row.get::<String, _>(1));
        let quiet_from = parse_hm(&row.get::<String, _>(2)).unwrap_or(22 * 60);
        let quiet_to = parse_hm(&row.get::<String, _>(3)).unwrap_or(7 * 60);
        let alerted: Option<String> = row.get(4);
        let last_s: String = row.get(5);
        let event: Option<String> = row.get(6);
        let Some(last) = parse_ts(&last_s) else {
            continue;
        };
        let local = now.with_timezone(&tz);
        let minute = local.hour() * 60 + local.minute();
        let quiet = in_quiet(minute, quiet_from, quiet_to);
        let stopped_normally = event.as_deref() == Some("stopping");
        let silent = !stopped_normally && now - last >= Duration::minutes(cfg.silent_after_minutes);
        if alerted.is_some() {
            continue; // this silence is already alerted; a pulse clears it
        }
        if silent && !quiet {
            let name = install_name(conn, &id).await;
            let since = last.with_timezone(&tz).format("%d.%m %H:%M");
            let text = format!("[мовчить] {name}: немає пульсу з {since} без штатної зупинки");
            enqueue(conn, now, "silent", &format!("silent:{id}:{last_s}"), &text).await?;
            sqlx::query("UPDATE installations SET silent_alerted_at = ? WHERE install_id = ?")
                .bind(ts(now))
                .bind(&id)
                .execute(&mut *conn)
                .await?;
            continue;
        }
        if now - last < Duration::minutes(cfg.silent_after_minutes) {
            continue; // up
        }
        // Did not come up today?
        let today = local.date_naive();
        let from = (today - Duration::days(7)).format("%Y-%m-%d").to_string();
        let bitmaps: HashMap<NaiveDate, i64> =
            sqlx::query("SELECT day, bitmap FROM pulse_hours WHERE install_id = ? AND day >= ?")
                .bind(&id)
                .bind(&from)
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .filter_map(|r| {
                    let d: String = r.get(0);
                    Some((crate::util::parse_day(&d)?, r.get::<i64, _>(1)))
                })
                .collect();
        if bitmaps.get(&today).copied().unwrap_or(0) != 0 {
            continue;
        }
        let Some(start) = expected_start(today, &bitmaps, cfg.min_worked_days) else {
            continue;
        };
        if i64::from(minute) >= i64::from(start * 60) + cfg.did_not_come_up_grace_minutes {
            let name = install_name(conn, &id).await;
            let text = format!(
                "[не запустилася] {name}: зазвичай стартує о {start:02}:00 ({}), сьогодні пульсу ще немає",
                weekday_uk(today.weekday())
            );
            enqueue(
                conn,
                now,
                "did_not_come_up",
                &format!("dncu:{id}:{today}"),
                &text,
            )
            .await?;
        }
    }
    Ok(())
}

/// Reports stalled while the pulses keep coming ([`reports_stalled`]): one alert when the
/// episode begins (keyed by the time of the newest report then), one line when a report is
/// fresh again. A PC that goes silent meanwhile stays in the episode (its silence is alerted
/// on its own).
async fn stalled_reports(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let rows = sqlx::query(
        "SELECT i.install_id, i.last_report_at, i.first_seen_at, i.reports_stalled_since, \
         p.received_at, p.event FROM installations i \
         JOIN pulse_last p ON p.install_id = i.install_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let silent_after = Duration::minutes(st.cfg.silence.silent_after_minutes);
    let limit = st.stalled_limit();
    let tz = st.tz();
    let local = |t: DateTime<Utc>| t.with_timezone(&tz).format("%d.%m %H:%M").to_string();
    for row in rows {
        let id: String = row.get(0);
        let last_report: Option<String> = row.get(1);
        let first_seen: String = row.get(2);
        let since: Option<String> = row.get(3);
        let pulse_at = parse_ts(&row.get::<String, _>(4));
        let event: Option<String> = row.get(5);
        let link = link_of(pulse_at, event.as_deref(), now, silent_after);
        let last = last_report.as_deref().and_then(parse_ts);
        let stalled = reports_stalled(link, last, parse_ts(&first_seen), now, limit);
        let fresh = last.is_some_and(|t| now - t <= limit);
        match since {
            None if stalled => {
                let mark = last_report.clone().unwrap_or_else(|| first_seen.clone());
                sqlx::query(
                    "UPDATE installations SET reports_stalled_since = ? WHERE install_id = ?",
                )
                .bind(&mark)
                .bind(&id)
                .execute(&mut *conn)
                .await?;
                let name = install_name(conn, &id).await;
                let text = match last {
                    Some(t) => format!(
                        "[звіти не надходять] {name}: пульс є, а останній звіт {} ({} тому)",
                        local(t),
                        crate::reports::duration_words((now - t).num_seconds())
                    ),
                    None => format!(
                        "[звіти не надходять] {name}: пульс є, а звіту не було жодного (на \
                         зв'язку з {})",
                        parse_ts(&first_seen).map(local).unwrap_or(first_seen)
                    ),
                };
                enqueue(
                    conn,
                    now,
                    "reports_stalled",
                    &format!("stalled:{id}:{mark}"),
                    &text,
                )
                .await?;
            }
            Some(mark) if fresh => {
                sqlx::query(
                    "UPDATE installations SET reports_stalled_since = NULL WHERE install_id = ?",
                )
                .bind(&id)
                .execute(&mut *conn)
                .await?;
                let name = install_name(conn, &id).await;
                let text = format!(
                    "[звіти відновились] {name}: звіти знову надходять (не надходили після {})",
                    parse_ts(&mark).map(local).unwrap_or_else(|| mark.clone())
                );
                enqueue(
                    conn,
                    now,
                    "reports_resumed",
                    &format!("resumed:{id}:{mark}"),
                    &text,
                )
                .await?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn weekday_uk(d: chrono::Weekday) -> &'static str {
    use chrono::Weekday::*;
    match d {
        Mon => "пн",
        Tue => "вт",
        Wed => "ср",
        Thu => "чт",
        Fri => "пт",
        Sat => "сб",
        Sun => "нд",
    }
}

async fn stopped_registers(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let n = st.cfg.alerts.stopped_register_minutes;
    // Only registers of the newest report: one the gateway no longer has is no news.
    let rows = sqlx::query(
        "SELECT r.install_id, r.ordinal, r.fiscal_number, r.node_mode, r.stopped_since, \
         r.point_name, r.address FROM registers r \
         JOIN installations i ON i.install_id = r.install_id \
         WHERE r.stopped_since IS NOT NULL AND r.stopped_since <= ? \
         AND (i.latest_report_at IS NULL OR r.updated_at >= i.latest_report_at)",
    )
    .bind(ts(now - Duration::minutes(n)))
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let (id, ord, fiscal, mode, since): (String, i64, String, String, String) =
            (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
        let (point, address): (Option<String>, Option<String>) = (row.get(5), row.get(6));
        let name = install_name(conn, &id).await;
        let title =
            crate::names::register_title(point.as_deref(), address.as_deref(), Some(&fiscal), ord);
        let text = format!("[каса зупинена] {name}: {title} у {mode} понад {n} хв (з {since})");
        enqueue(
            conn,
            now,
            "register_stopped",
            &format!("stopped:{id}:{ord}:{since}"),
            &text,
        )
        .await?;
    }
    Ok(())
}

async fn quota(
    conn: &mut SqliteConnection,
    st: &AppState,
    now: DateTime<Utc>,
    used: u64,
    free: Option<u64>,
) -> sqlx::Result<()> {
    let l = &st.cfg.limits;
    let warn = st.cfg.alerts.quota_warn_percent.min(100);
    let day = crate::util::day(now);
    if used.saturating_mul(100) >= l.db_max_bytes.saturating_mul(warn) {
        let text = format!(
            "[колектор] база {} МіБ із {} МіБ — старі сирі звіти витісняються",
            used >> 20,
            l.db_max_bytes >> 20
        );
        enqueue(conn, now, "quota", &format!("quota_db:{day}"), &text).await?;
    }
    let margin = l.min_free_disk_bytes / 100 * (100 - warn);
    match free {
        Some(f) if f >= l.min_free_disk_bytes.saturating_add(margin) => {}
        _ => {
            let text = format!(
                "[колектор] вільно на диску {} МіБ (поріг {} МіБ){}",
                free.unwrap_or(0) >> 20,
                l.min_free_disk_bytes >> 20,
                if free.is_some_and(|f| f >= l.min_free_disk_bytes) {
                    ""
                } else {
                    " — прийом зупинено (503)"
                }
            );
            enqueue(conn, now, "quota", &format!("quota_disk:{day}"), &text).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_hours_wrap_midnight() {
        let (f, t) = (parse_hm("22:00").unwrap(), parse_hm("07:00").unwrap());
        assert!(in_quiet(23 * 60, f, t) && in_quiet(3 * 60, f, t));
        assert!(!in_quiet(7 * 60, f, t) && !in_quiet(12 * 60, f, t));
        assert!(parse_hm("24:00").is_none() && parse_hm("7").is_none());
    }

    #[test]
    fn the_usual_start_is_the_median_first_hour() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(); // a Monday
        let mut b = HashMap::new();
        for (d, hour) in [(7, 8), (6, 9), (5, 8), (4, 10), (3, 8)] {
            b.insert(today - Duration::days(d), (1i64 << hour) | (1 << 15));
        }
        assert_eq!(expected_start(today, &b, 3), Some(8));
        // Last Monday off → not expected today.
        b.remove(&(today - Duration::days(7)));
        assert_eq!(expected_start(today, &b, 3), None);
    }
}
