//! The channel an installation takes its updates from: the developer wishes another one
//! (`set-channel` or the installation's page), and every answer to that installation names it until
//! a report shows it. ONE-SHOT: a wish fulfilled is never sent again, so a person who changes the
//! channel on the PC later is not fought. The gateway judges the wish by its own config and by the
//! channel's manifest, and says in its reports what came of it; a refused wish goes on being named
//! until it is taken back.

use chrono::{DateTime, Utc};
use prro_telemetry_contract::{channel_name_ok, Updates};
use sqlx::{SqliteConnection, SqlitePool};

use crate::state::AppState;
use crate::util::ts;
use crate::web::{esc, seg, when};

/// After so many reports without the wished channel the page says it was not done. Three: the
/// first one's answer may be what brings the wish, the gateway reports what came of it within a
/// minute, and one more leaves room for a report that was already queued.
const REPORTS_TO_NOT_DONE: i64 = 3;

/// A channel's name as typed.
pub fn parse(text: &str) -> Result<String, String> {
    let name = text.trim();
    if channel_name_ok(name) {
        Ok(name.to_string())
    } else {
        Err(format!(
            "{text:?}: 1 to 32 of a-z, 0-9 and -, not beginning with -"
        ))
    }
}

/// Wish `channel` for an installation (`None` — for every one known now), in place of an earlier
/// wish. One whose newest report shows it already has nothing to be told. How many were wished
/// for.
pub async fn set(
    pool: &SqlitePool,
    install_id: Option<&str>,
    channel: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "INSERT INTO channel_wishes (install_id, channel, set_at, reports, done_at) \
         SELECT install_id, ?1, ?2, 0, \
                CASE WHEN json_extract(updates_json, '$.channel') = ?1 THEN ?2 END \
         FROM installations WHERE ?3 IS NULL OR install_id = ?3 \
         ON CONFLICT(install_id) DO UPDATE SET channel = excluded.channel, \
         set_at = excluded.set_at, reports = 0, done_at = excluded.done_at",
    )
    .bind(channel)
    .bind(ts(now))
    .bind(install_id)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Take the wish back (`None` — from every installation). What the gateway has done stays done.
/// How many had one waiting.
pub async fn clear(pool: &SqlitePool, install_id: Option<&str>) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM channel_wishes WHERE done_at IS NULL AND (?1 IS NULL OR install_id = ?1)",
    )
    .bind(install_id)
    .execute(pool)
    .await?
    .rows_affected())
}

/// What an answer to `install_id` names: the channel wished, until a report shows it.
pub async fn wish(pool: &SqlitePool, install_id: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT channel FROM channel_wishes WHERE install_id = ? AND done_at IS NULL",
    )
    .bind(install_id)
    .fetch_optional(pool)
    .await
}

/// The newest report of `install_id` says this of its updates.
pub(crate) async fn reported(
    conn: &mut SqliteConnection,
    install_id: &str,
    updates: Option<&Updates>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let json = updates.and_then(|u| serde_json::to_string(u).ok());
    sqlx::query("UPDATE installations SET updates_json = ? WHERE install_id = ?")
        .bind(json)
        .bind(install_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE channel_wishes SET reports = reports + 1, \
         done_at = CASE WHEN channel = ? THEN ? END \
         WHERE install_id = ? AND done_at IS NULL",
    )
    .bind(updates.and_then(|u| u.channel.as_deref()))
    .bind(ts(now))
    .bind(install_id)
    .execute(conn)
    .await?;
    Ok(())
}

fn chosen_by(by: &str) -> &str {
    match by {
        "collector" => "за бажанням звідси",
        "admin_ui" => "на сторінці шлюзу",
        "cli" => "командою на ПК",
        other => other,
    }
}

fn check_words(what: &str) -> &str {
    match what {
        "checking" => "триває",
        "up_to_date" => "новішого немає",
        "staged" => "нову версію завантажено",
        "waits_second_signature" => "випуск чекає на другий підпис",
        "refused" => "випуск відхилено",
        "not_retried" => "цей випуск уже не вдався, сам не береться",
        "failed" => "не вдалася",
        other => other,
    }
}

fn refused_words(code: &str) -> &str {
    match code {
        "NOT_ALLOWED" => "налаштування шлюзу не дозволяють цей канал",
        "BAD_NAME" => "хибна назва каналу",
        "NO_SOURCE" => "у шлюзі не вказано адресу оновлень",
        "NO_CHANNEL_IN_ADDRESS" => "адреса оновлень у шлюзі каналу не називає",
        "NOT_PROVEN" => "на каналі немає перевіреного випуску",
        other => other,
    }
}

fn outcome_words(outcome: &str) -> &str {
    match outcome {
        "confirmed" => "встановлено, працює",
        "rolled_back" => "не запрацювала, повернуто попередню",
        "not_installed" => "не встановлено",
        other => other,
    }
}

/// Are the updates on (HTML).
pub(crate) fn switch_cell(u: &Updates) -> &'static str {
    if u.enabled {
        "увімкнені"
    } else {
        "<span class=\"b n\">вимкнені</span>"
    }
}

/// The release that waits to be installed and since when (HTML); `—` — none, or not said.
pub(crate) fn waiting_cell(st: &AppState, u: &Updates) -> String {
    match &u.waiting {
        Some(w) => format!(
            "{}{}",
            esc(&w.version),
            if w.since.is_some() {
                format!(" (з {})", when(st, &w.since))
            } else {
                String::new()
            }
        ),
        None => "—".into(),
    }
}

/// The last installation: the version, how it ended, when (HTML); `—` — none, or not said.
pub(crate) fn last_install_cell(st: &AppState, u: &Updates) -> String {
    match &u.last_install {
        Some(i) => format!(
            "{}: {}, {}",
            esc(&i.version),
            esc(outcome_words(&i.outcome)),
            when(st, &Some(i.at.clone()))
        ),
        None => "—".into(),
    }
}

/// How the updates are installed there: on or off, by whom, what waits, how the last one ended
/// (HTML).
fn installing(st: &AppState, says: Option<&Updates>) -> String {
    let Some(u) = says else {
        return "Оновлення: —".into();
    };
    format!(
        "Оновлення: {}; встановлюються: {}; чекає на встановлення: {}; останнє встановлення: {}",
        switch_cell(u),
        match u.only_by_button {
            Some(true) => "лише за кнопкою на ПК",
            Some(false) => "самі",
            None => "—",
        },
        waiting_cell(st, u),
        last_install_cell(st, u)
    )
}

/// The installation page's block: the channel in force, what was wished and what came of it, how
/// the updates are installed there, and the form.
pub(crate) async fn block(st: &AppState, install_id: &str, csrf: &str) -> sqlx::Result<String> {
    let mut conn = st.pool.acquire().await?;
    let (json, reported): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT updates_json, latest_report_at FROM installations WHERE install_id = ?",
    )
    .bind(install_id)
    .fetch_one(&mut *conn)
    .await?;
    let wished: Option<(String, i64)> = sqlx::query_as(
        "SELECT channel, reports FROM channel_wishes WHERE install_id = ? AND done_at IS NULL",
    )
    .bind(install_id)
    .fetch_optional(&mut *conn)
    .await?;
    let says: Option<Updates> = json.and_then(|j| serde_json::from_str(&j).ok());
    let now = says.as_ref().and_then(|u| u.channel.as_deref());

    let mut b = format!(
        "<h2>Оновлення шлюзу</h2><p id=\"channel\">Канал: {}",
        esc(now.unwrap_or("—"))
    );
    if let Some((channel, reports)) = &wished {
        let refused = says
            .as_ref()
            .and_then(|u| u.channel_refused.as_ref())
            .filter(|r| r.by == "collector" && r.channel == *channel);
        let state = match refused {
            Some(r) => {
                let why = r.why.as_deref().map(|w| format!(" ({w})"));
                format!(
                    "не виконано: {}{}",
                    refused_words(&r.code),
                    why.unwrap_or_default()
                )
            }
            None if *reports >= REPORTS_TO_NOT_DONE => "не виконано".to_string(),
            None => "очікує".to_string(),
        };
        b.push_str(&format!(" → {} ({})", esc(channel), esc(&state)));
    }
    b.push_str("</p>");
    let detail = match &says {
        None if reported.is_none() => "звітів не було".to_string(),
        None => "шлюз не повідомляє (старша версія)".to_string(),
        Some(u) => {
            let mut parts = vec![match (&u.channel_set_by, &u.channel_set_at) {
                (Some(by), at) => format!(
                    "канал вибрано {}{}",
                    chosen_by(by),
                    at.as_deref().map(|a| format!(", {a}")).unwrap_or_default()
                ),
                _ => "канал із файлу налаштувань".to_string(),
            }];
            if let Some(what) = &u.last_check {
                parts.push(format!(
                    "остання перевірка: {}{}",
                    check_words(what),
                    u.last_check_at
                        .as_deref()
                        .map(|a| format!(", {a}"))
                        .unwrap_or_default()
                ));
            }
            parts.join("; ")
        }
    };
    b.push_str(&format!(
        "<p id=\"channel-reported\" class=\"m\">За останнім звітом: {}</p>\
         <p id=\"updates-installed\">{}</p>",
        esc(&detail),
        installing(st, says.as_ref())
    ));
    b.push_str(&format!(
        "<form method=\"post\" action=\"{}/install/{}/channel\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <label>Канал <input name=\"channel\" size=\"12\" maxlength=\"32\"></label> \
         <button name=\"act\" value=\"set\">Перевести на канал</button> \
         <button name=\"act\" value=\"clear\">Скасувати бажання</button></form>",
        esc(&st.cfg.base_path),
        seg(install_id),
        esc(csrf),
    ));
    Ok(b)
}
