//! A register sent offline from here for a term — the tax service answers, but wrongly — and that
//! term ended early: `force-offline` / `return-online`, or the installation's page. Every answer to
//! the installation carries the wish until a report says it was done, never again after; a
//! go-offline not done by the end of its term is not carried any more. The gateway judges it by its
//! own rules and says in its reports what came of it. Ending the term does not put the register
//! online: the gateway asks the tax service again by itself, and goes online when it answers.

use chrono::{DateTime, Duration, Utc};
use prro_telemetry_contract::{ForcedOffline, OfflineWishOutcome, ReturnOnline};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::state::AppState;
use crate::util::{parse_ts, truncate, ts};
use crate::web::{esc, seg, table};

/// The outcome of a wish carried out.
const DONE: &str = "DONE";
/// The wishes one answer carries: what a gateway reads of it.
const MOST: i64 = 64;
/// The shortest term worth asking for (seconds): a gateway hears of it minutes later.
const SHORTEST_S: u32 = 60;
/// The term offered where none is given.
pub const DEFAULT_TERM: &str = "2h";

/// `30m`, `2h` → seconds. No longest one: the gateway ends the term itself when its offline limits
/// would stop the sales.
pub fn parse_term(text: &str) -> Result<u32, String> {
    match crate::pace::seconds(text)? {
        s if s >= SHORTEST_S => Ok(s),
        _ => Err(format!("{text:?}: from 1m")),
    }
}

/// Which registers: of one installation, one by its fiscal number, both, or — neither — every one.
/// Only those of an installation's newest report: a register gone from the PC has nobody to act.
#[derive(Debug, Clone, Copy, Default)]
pub struct Which<'a> {
    pub install_id: Option<&'a str>,
    pub fiscal_number: Option<&'a str>,
}

const CHOSEN: &str = "FROM registers r JOIN installations i ON i.install_id = r.install_id \
     WHERE (?1 IS NULL OR r.install_id = ?1) AND (?2 IS NULL OR r.fiscal_number = ?2) \
     AND TRIM(r.fiscal_number) <> '' AND r.updated_at >= i.latest_report_at";

/// How many registers `which` names.
pub async fn count(pool: &SqlitePool, which: Which<'_>) -> sqlx::Result<i64> {
    sqlx::query_scalar(&format!("SELECT COUNT(*) {CHOSEN}"))
        .bind(which.install_id)
        .bind(which.fiscal_number)
        .fetch_one(pool)
        .await
}

/// Wish the registers offline for `for_s` seconds from `now`. How many were wished for.
pub async fn force(
    pool: &SqlitePool,
    which: Which<'_>,
    for_s: u32,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    let until = now + Duration::seconds(i64::from(for_s));
    set(pool, which, "FORCE", Some(until), now).await
}

/// Wish the registers' forced offline ended (one not carried out yet is dropped with it). How many
/// were wished for.
pub async fn end(pool: &SqlitePool, which: Which<'_>, now: DateTime<Utc>) -> sqlx::Result<u64> {
    set(pool, which, "RETURN", None, now).await
}

async fn set(
    pool: &SqlitePool,
    which: Which<'_>,
    kind: &str,
    until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(&format!(
        "INSERT INTO offline_wishes (install_id, fiscal_number, kind, wish, until, set_at) \
         SELECT r.install_id, r.fiscal_number, ?3, lower(hex(randomblob(8))), ?4, ?5 {CHOSEN} \
         ON CONFLICT(install_id, fiscal_number) DO UPDATE SET kind = excluded.kind, \
         wish = excluded.wish, until = excluded.until, set_at = excluded.set_at, \
         code = NULL, answered_at = NULL"
    ))
    .bind(which.install_id)
    .bind(which.fiscal_number)
    .bind(kind)
    .bind(until.map(ts))
    .bind(ts(now))
    .execute(pool)
    .await?
    .rows_affected())
}

/// What an answer to `install_id` at `now` carries: the wishes no report has called done yet, a
/// go-offline with the seconds left of its term.
pub async fn wishes(
    pool: &SqlitePool,
    install_id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<(Vec<ForcedOffline>, Vec<ReturnOnline>)> {
    // Unanswered ones first: a refused one repeated must not keep a new one out.
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT fiscal_number, wish, until FROM offline_wishes \
         WHERE install_id = ?1 AND code IS NOT ?2 AND (until IS NULL OR until > ?3) \
         ORDER BY code IS NOT NULL, fiscal_number LIMIT ?4",
    )
    .bind(install_id)
    .bind(DONE)
    .bind(ts(now))
    .bind(MOST)
    .fetch_all(pool)
    .await?;
    let (mut force, mut back) = (Vec::new(), Vec::new());
    for (fiscal_number, wish, until) in rows {
        match until {
            None => back.push(ReturnOnline {
                fiscal_number,
                wish,
            }),
            Some(until) => {
                let left = parse_ts(&until).map_or(0, |u| (u - now).num_seconds());
                if let Ok(for_s @ 1..) = u32::try_from(left) {
                    force.push(ForcedOffline {
                        fiscal_number,
                        for_s,
                        wish,
                    });
                }
            }
        }
    }
    Ok((force, back))
}

/// The newest report of `install_id` says this of the wishes. An outcome of a wish replaced since,
/// or of one done already, is not taken.
pub(crate) async fn reported(
    conn: &mut SqliteConnection,
    install_id: &str,
    outcomes: &[OfflineWishOutcome],
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    for o in outcomes.iter().take(1000) {
        sqlx::query(
            "UPDATE offline_wishes SET code = ?1, answered_at = ?2 \
             WHERE install_id = ?3 AND fiscal_number = ?4 AND wish = ?5 \
             AND code IS NOT ?6 AND code IS NOT ?1",
        )
        .bind(truncate(&o.code, 64))
        .bind(ts(now))
        .bind(install_id)
        .bind(&o.fiscal_number)
        .bind(&o.wish)
        .bind(DONE)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

fn refused_words(code: &str) -> String {
    match code {
        "NOT_ALLOWED" => "налаштування шлюзу цього не дозволяють".into(),
        "UNKNOWN_REGISTER" => "такої каси на ПК немає".into(),
        "OFFLINE_DISABLED" => "офлайн для каси вимкнено".into(),
        "HELD_BY_A_PERSON" => "касу тримає в офлайні команда на ПК".into(),
        "NO_OFFLINE_CODES" => "немає офлайн-кодів".into(),
        "MONTH_LIMIT_REACHED" => "вичерпано місячний ліміт офлайну".into(),
        "DELIVERY_IN_FLIGHT" => "триває передача документа".into(),
        "FAILED" => "не вдалося, причина в журналі шлюзу".into(),
        other => match other.strip_prefix("MODE_") {
            Some(mode) => format!("режим каси {mode}"),
            None => other.to_string(),
        },
    }
}

fn held_by(who: &str) -> &str {
    match who {
        "collector" => "звідси",
        "admin_ui" => "на сторінці шлюзу",
        "cli" => "командою на ПК",
        other => other,
    }
}

/// The installation page's block: each register's standing term and what came of its last wish,
/// and the form.
pub(crate) async fn block(st: &AppState, install_id: &str, csrf: &str) -> sqlx::Result<String> {
    let now = st.now();
    let clock = |t: Option<&str>| {
        t.and_then(parse_ts)
            .map_or_else(|| "—".to_string(), |t| crate::pace::clock(st, t))
    };
    // A session ended holds nothing, whatever its last report said.
    let regs = sqlx::query(
        "SELECT r.fiscal_number, r.point_name, r.address, r.ordinal, \
         h.held_by, h.held_until, w.kind, w.until, w.code, w.answered_at \
         FROM registers r JOIN installations i ON i.install_id = r.install_id \
         LEFT JOIN offline_sessions h ON h.install_id = r.install_id \
              AND h.register_key = r.register_key AND h.ended_at IS NULL AND h.held_until > ?2 \
         LEFT JOIN offline_wishes w ON w.install_id = r.install_id \
              AND w.fiscal_number = r.fiscal_number \
         WHERE r.install_id = ?1 AND TRIM(r.fiscal_number) <> '' \
           AND r.updated_at >= i.latest_report_at \
         ORDER BY r.fiscal_number, r.ordinal",
    )
    .bind(install_id)
    .bind(ts(now))
    .fetch_all(&st.pool)
    .await?;
    let (mut rows, mut options) = (Vec::new(), String::new());
    for r in &regs {
        let text = |i: usize| r.get::<Option<String>, _>(i);
        let fiscal_number: String = r.get(0);
        let title = crate::names::register_title(
            text(1).as_deref(),
            text(2).as_deref(),
            Some(&fiscal_number),
            r.get(3),
        );
        options.push_str(&format!(
            "<option value=\"{}\">{}</option>",
            esc(&fiscal_number),
            esc(&title)
        ));
        let hold = text(5).map(|until| {
            let who = text(4).unwrap_or_default();
            format!(
                "Офлайн за командою до {} ({})",
                clock(Some(&until)),
                held_by(&who)
            )
        });
        let wish = text(6).map(|kind| {
            let until = text(7);
            let what = match &until {
                Some(u) if kind == "FORCE" => {
                    format!("перевести в офлайн до {}", clock(Some(u)))
                }
                _ => "повернути".to_string(),
            };
            let over = until
                .as_deref()
                .and_then(parse_ts)
                .is_some_and(|u| u <= now);
            let state = match (text(8).as_deref(), over) {
                (Some(DONE), _) => format!("виконано {}", clock(text(9).as_deref())),
                (Some(code), false) => format!("відмовлено: {}", refused_words(code)),
                (Some(code), true) => {
                    format!("строк минув, не виконано: {}", refused_words(code))
                }
                (None, false) => "очікує".to_string(),
                (None, true) => "строк минув, не виконано".to_string(),
            };
            format!("{what} — {state}")
        });
        if hold.is_some() || wish.is_some() {
            let cell = |v: Option<String>| v.map_or_else(|| "—".to_string(), |v| esc(&v));
            rows.push(vec![esc(&title), cell(hold), cell(wish)]);
        }
    }
    let mut b = String::from("<h2>Офлайн за командою</h2>");
    if !rows.is_empty() {
        b.push_str(&table(&["Каса", "Зараз", "Останнє бажання"], &rows));
    }
    b.push_str(&format!(
        "<form method=\"post\" action=\"{}/install/{}/offline\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <label>Каса <select name=\"register\"><option value=\"\">усі каси цього ПК</option>\
         {options}</select></label> \
         <label>на <input name=\"for\" size=\"5\" value=\"{DEFAULT_TERM}\"> (30m, 2h)</label> \
         <button name=\"act\" value=\"force\">Перевести в офлайн</button> \
         <button name=\"act\" value=\"return\">Повернути</button></form>\
         <p class=\"m\">Повернути — закінчити строк: шлюз сам питає податкову і переходить в \
         онлайн, коли вона відповідає.</p>",
        esc(&st.cfg.base_path),
        seg(install_id),
        esc(csrf),
    ));
    Ok(b)
}
