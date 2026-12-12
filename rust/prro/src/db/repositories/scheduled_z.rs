//! Repository for `scheduled_z` (MAIN database, `migrations/044`): a register's daily Z report
//! at a time of day, on top of the unconditional 24 h one. Written only by
//! `admin_w4_z0::set_scheduled_z_by`; read by the automatic Z (`services::write_path::auto_z`).

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use chrono_tz::Europe::Kiev;
use sqlx::SqlitePool;

/// A register's schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledZ {
    /// Minutes after midnight, Kyiv time (0..=1439).
    pub at_minute: i64,
    pub enabled: bool,
    /// RFC 3339 UTC of the last change.
    pub updated_at: String,
}

impl ScheduledZ {
    /// `HH:MM`.
    pub fn at_text(&self) -> String {
        minute_text(self.at_minute)
    }
}

/// `HH:MM` of a minute of the day.
pub fn minute_text(at_minute: i64) -> String {
    format!("{:02}:{:02}", at_minute / 60, at_minute % 60)
}

/// `HH:MM` (or `H:MM`) as a minute of the day; `None` when it is not a time of day.
pub fn parse_hh_mm(s: &str) -> Option<i64> {
    let (h, m) = s.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let h: i64 = h.parse().ok()?;
    let m: i64 = m.parse().ok()?;
    ((0..24).contains(&h) && (0..60).contains(&m)).then_some(h * 60 + m)
}

/// The register's schedule, if one was ever set.
pub async fn get(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Option<ScheduledZ>> {
    let row: Option<(i64, i64, String)> = sqlx::query_as(
        "SELECT at_minute, enabled, updated_at FROM scheduled_z WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(at_minute, enabled, updated_at)| ScheduledZ {
        at_minute,
        enabled: enabled == 1,
        updated_at,
    }))
}

/// Write the register's schedule (one statement). The caller checked the register exists and
/// `at_minute` is a minute of the day (the table's CHECK refuses anything else anyway).
pub async fn upsert(
    pool: &SqlitePool,
    fiscal_number: &str,
    at_minute: i64,
    enabled: bool,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO scheduled_z (fiscal_number, at_minute, enabled, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET at_minute = excluded.at_minute, \
         enabled = excluded.enabled, updated_at = excluded.updated_at",
    )
    .bind(fiscal_number)
    .bind(at_minute)
    .bind(i64::from(enabled))
    .bind(updated_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// The latest instant at or before `now` whose Kyiv wall-clock time is `at_minute`.
///
/// A time skipped by the spring DST change (03:00–03:59 on that Sunday) falls on the first
/// minute after the gap; a time repeated in autumn is its earlier occurrence.
pub fn last_due_at(at_minute: i64, now: DateTime<Utc>) -> DateTime<Utc> {
    let at = NaiveTime::from_hms_opt(
        (at_minute.clamp(0, 1439) / 60) as u32,
        (at_minute.clamp(0, 1439) % 60) as u32,
        0,
    )
    .expect("a minute of the day");
    let today = now.with_timezone(&Kiev).date_naive();
    let instant = |date: chrono::NaiveDate| -> DateTime<Utc> {
        let naive = date.and_time(at);
        match Kiev.from_local_datetime(&naive) {
            chrono::LocalResult::Single(t) => t.with_timezone(&Utc),
            chrono::LocalResult::Ambiguous(early, _) => early.with_timezone(&Utc),
            // In the spring gap: the first valid minute after it.
            chrono::LocalResult::None => Kiev
                .from_local_datetime(&(naive + Duration::hours(1)))
                .earliest()
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or(now),
        }
    };
    let candidate = instant(today);
    if candidate <= now {
        candidate
    } else {
        instant(today - Duration::days(1))
    }
}

/// Is the scheduled Z due for a shift opened at `shift_opened_at`: has the schedule's time of
/// day come since the shift was opened? (A shift opened after today's time waits for
/// tomorrow's.)
pub fn due(at_minute: i64, shift_opened_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let last = last_due_at(at_minute, now);
    last > shift_opened_at && last <= now
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn hh_mm() {
        assert_eq!(parse_hh_mm("22:00"), Some(1320));
        assert_eq!(parse_hh_mm("7:05"), Some(425));
        assert_eq!(parse_hh_mm("00:00"), Some(0));
        assert_eq!(parse_hh_mm("23:59"), Some(1439));
        for bad in [
            "24:00", "12:60", "1200", "12:5", "", "-1:00", "aa:bb", "123:00", "001:00", "022:00",
            ":30",
        ] {
            assert_eq!(parse_hh_mm(bad), None, "{bad}");
        }
        assert_eq!(minute_text(425), "07:05");
    }

    #[test]
    fn kyiv_wall_clock_winter_and_summer() {
        // Winter: Kyiv = UTC+2. 22:00 Kyiv = 20:00 UTC.
        assert_eq!(
            last_due_at(1320, t("2026-12-11T20:30:00Z")),
            t("2026-12-11T20:00:00Z")
        );
        assert_eq!(
            last_due_at(1320, t("2026-12-11T19:59:00Z")),
            t("2026-12-10T20:00:00Z")
        );
        // Summer: Kyiv = UTC+3. 22:00 Kyiv = 19:00 UTC.
        assert_eq!(
            last_due_at(1320, t("2026-07-01T19:00:00Z")),
            t("2026-07-01T19:00:00Z")
        );
    }

    #[test]
    fn due_only_once_the_time_has_come_since_the_shift_opened() {
        let opened = t("2026-12-11T08:00:00Z"); // 10:00 Kyiv
        assert!(!due(1320, opened, t("2026-12-11T19:59:59Z")));
        assert!(due(1320, opened, t("2026-12-11T20:00:00Z")));
        assert!(due(1320, opened, t("2026-12-11T23:00:00Z")));
        // Opened after today's time → tomorrow's.
        let late = t("2026-12-11T20:30:00Z");
        assert!(!due(1320, late, t("2026-12-11T21:00:00Z")));
        assert!(due(1320, late, t("2026-12-12T20:00:00Z")));
        // Opened AT today's time (22:00:00 Kyiv): that moment is the shift's start, not its
        // schedule — tomorrow's.
        let at_the_time = t("2026-12-11T20:00:00Z");
        assert!(!due(1320, at_the_time, t("2026-12-11T20:00:30Z")));
        assert!(due(1320, at_the_time, t("2026-12-12T20:00:00Z")));
    }

    #[test]
    fn the_spring_gap_and_the_autumn_repeat() {
        // 2027-03-28: Kyiv 03:00 → 04:00. 03:30 does not exist → 04:30 local = 01:30 UTC.
        assert_eq!(
            last_due_at(210, t("2027-03-28T02:00:00Z")),
            t("2027-03-28T01:30:00Z")
        );
        // 2026-10-25: 03:00 → 03:00 again. 03:30 is its earlier occurrence (UTC+3) = 00:30 UTC.
        assert_eq!(
            last_due_at(210, t("2026-10-25T05:00:00Z")),
            t("2026-10-25T00:30:00Z")
        );
    }
}
