//! More frequent reports from an installation, for a while: the developer asks (`set-pace` or the
//! installation's page), every answer to that installation carries the wish with the seconds left
//! ([`ReportFaster`]), and it ends by itself. The gateway goes back to its own interval when an
//! answer comes without the wish, or when the seconds run out.

use chrono::{DateTime, Duration, Utc};
use prro_telemetry_contract::{ReportFaster, FASTEST_REPORT_S, LONGEST_FASTER_S};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::state::AppState;
use crate::util::{parse_ts, ts};
use crate::web::{esc, seg};

/// The shortest time worth asking for (seconds): a gateway hears of it with its next pulse or
/// report, minutes later.
const SHORTEST_S: u32 = 60;

/// `90s`, `30m`, `2h` → seconds.
pub(crate) fn seconds(text: &str) -> Result<u32, String> {
    let bad = || format!("{text:?}: write a duration as 90s, 30m or 2h");
    let t = text.trim();
    let (number, unit) = t.split_at(t.len() - t.chars().last().map_or(0, char::len_utf8));
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(bad()),
    };
    number
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(bad)
}

/// [`seconds`], within what a gateway accepts.
pub fn parse_for(text: &str) -> Result<u32, String> {
    let secs = seconds(text)?;
    if (SHORTEST_S..=LONGEST_FASTER_S).contains(&secs) {
        Ok(secs)
    } else {
        Err(format!("{text:?}: from 1m to 24h"))
    }
}

/// An interval as typed → seconds. Below the shortest one a gateway accepts it would report at
/// that one anyway, and the page would promise what does not happen.
pub fn parse_every(text: &str) -> Result<u32, String> {
    match text.trim().parse::<u32>() {
        Ok(n) if (FASTEST_REPORT_S..=LONGEST_FASTER_S).contains(&n) => Ok(n),
        _ => Err(format!(
            "{text:?}: whole seconds, from {FASTEST_REPORT_S} to {LONGEST_FASTER_S}"
        )),
    }
}

/// Ask an installation (`None` — every one known now) for a report every `every_s` seconds for
/// `for_s` seconds from `now`, in place of what was asked before. How many were asked.
pub async fn set(
    pool: &SqlitePool,
    install_id: Option<&str>,
    every_s: u32,
    for_s: u32,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "INSERT INTO report_pace (install_id, every_s, until, set_at) \
         SELECT install_id, ?1, ?2, ?3 FROM installations WHERE ?4 IS NULL OR install_id = ?4 \
         ON CONFLICT(install_id) DO UPDATE SET every_s = excluded.every_s, \
         until = excluded.until, set_at = excluded.set_at",
    )
    .bind(i64::from(every_s))
    .bind(ts(now + Duration::seconds(i64::from(for_s))))
    .bind(ts(now))
    .bind(install_id)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Take the wish back (`None` — from every installation): the next answer comes without it. How
/// many had one, an ended one included.
pub async fn clear(pool: &SqlitePool, install_id: Option<&str>) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM report_pace WHERE ?1 IS NULL OR install_id = ?1")
            .bind(install_id)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

async fn asked(
    conn: &mut SqliteConnection,
    install_id: &str,
) -> sqlx::Result<Option<(u32, DateTime<Utc>)>> {
    let row = sqlx::query("SELECT every_s, until FROM report_pace WHERE install_id = ?")
        .bind(install_id)
        .fetch_optional(conn)
        .await?;
    Ok(row.and_then(|r| {
        let every = u32::try_from(r.get::<i64, _>(0)).ok()?;
        Some((every, parse_ts(r.get::<&str, _>(1))?))
    }))
}

/// What an answer to `install_id` at `now` carries: the wish with the seconds left; nothing once
/// it has ended.
pub async fn wish(
    pool: &SqlitePool,
    install_id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<ReportFaster>> {
    let mut conn = pool.acquire().await?;
    Ok(asked(&mut conn, install_id)
        .await?
        .and_then(|(every_s, until)| {
            let for_s = u32::try_from((until - now).num_seconds()).ok()?;
            (for_s > 0).then_some(ReportFaster { every_s, for_s })
        }))
}

/// A moment for the page: the time, and the day when it is not today's.
pub(crate) fn clock(st: &AppState, t: DateTime<Utc>) -> String {
    let same_day = st.local_day(t) == st.local_day(st.now());
    t.with_timezone(&st.tz())
        .format(if same_day { "%H:%M" } else { "%d.%m %H:%M" })
        .to_string()
}

/// The installation page's block: what was asked, what the newest report says it was made under,
/// and the form.
pub(crate) async fn block(st: &AppState, install_id: &str, csrf: &str) -> sqlx::Result<String> {
    let mut conn = st.pool.acquire().await?;
    let now = st.now();
    let clock = |t: DateTime<Utc>| clock(st, t);
    let mut b = String::from("<h2>Частота звітів</h2>");
    match asked(&mut conn, install_id).await? {
        Some((every_s, until)) if until > now => b.push_str(&format!(
            "<p id=\"pace\">Частіші звіти: кожні {every_s} с, до {}</p>",
            clock(until)
        )),
        Some((_, until)) => b.push_str(&format!(
            "<p id=\"pace\" class=\"m\">Частіші звіти: закінчились, {}</p>",
            clock(until)
        )),
        None => {}
    }
    let (every_s, left_s, reported): (Option<i64>, Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT pace_every_s, pace_left_s, latest_report_at FROM installations \
         WHERE install_id = ?",
    )
    .bind(install_id)
    .fetch_one(&mut *conn)
    .await?;
    let words = crate::reports::stage_words;
    let by_report = match (every_s, left_s) {
        (Some(e), Some(left)) => format!("кожні {}, ще {}", words(e), words(left)),
        (Some(e), None) => format!("кожні {} (власний інтервал шлюзу)", words(e)),
        (None, _) if reported.is_some() => "шлюз не повідомляє (старша версія)".into(),
        (None, _) => "звітів не було".into(),
    };
    b.push_str(&format!(
        "<p id=\"pace-reported\">За останнім звітом: {by_report}</p>"
    ));
    b.push_str(&format!(
        "<form method=\"post\" action=\"{}/install/{}/pace\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <label>Кожні <input name=\"every\" size=\"5\" value=\"{FASTEST_REPORT_S}\"> с</label> \
         <label>протягом <input name=\"for\" size=\"5\" value=\"2h\"> (30m, 2h; до 24h)</label> \
         <button name=\"act\" value=\"set\">Частіші звіти</button> \
         <button name=\"act\" value=\"clear\">Скасувати</button></form>",
        esc(&st.cfg.base_path),
        seg(install_id),
        esc(csrf),
    ));
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_and_an_interval_read_within_what_a_gateway_accepts() {
        for (text, want) in [("90s", 90), ("1m", 60), (" 30m ", 1800), ("24h", 86_400)] {
            assert_eq!(parse_for(text), Ok(want), "{text}");
        }
        for text in ["", "h", "2", "2d", "59s", "25h", "-1h", "99999999h", "2ч"] {
            assert!(parse_for(text).is_err(), "{text:?}");
        }
        assert_eq!(
            (parse_every("30"), parse_every("86400")),
            (Ok(30), Ok(86_400))
        );
        for text in ["29", "0", "86401", "30s", ""] {
            assert!(parse_every(text).is_err(), "{text:?}");
        }
    }
}
