//! Alerts: an episode is one `alerts_log` row (its `dedup_key` is unique, so a condition that
//! persists is alerted once). A separate loop sends the pending ones to Telegram, grouped into
//! one message, within an hourly message budget; a failure is logged (without the address,
//! which carries the bot token) and retried with backoff. Ingestion only inserts rows — it
//! never waits on Telegram.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{Row, SqliteConnection};

use crate::state::AppState;
use crate::util::{truncate, ts};

/// Record an alert episode. `false` — this episode was already recorded.
pub async fn enqueue(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
    kind: &str,
    dedup_key: &str,
    text: &str,
) -> sqlx::Result<bool> {
    let n = sqlx::query(
        "INSERT OR IGNORE INTO alerts_log (created_at, kind, dedup_key, text, next_attempt_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(ts(now))
    .bind(kind)
    .bind(truncate(dedup_key, 300))
    .bind(truncate(text, 1500))
    .bind(ts(now))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if n > 0 {
        tracing::info!(kind, "alert recorded");
    }
    Ok(n > 0)
}

/// Telegram's limit is 4096 characters; stay well below.
const MESSAGE_BUDGET: usize = 3500;

fn backoff(attempts: i64) -> chrono::Duration {
    let secs = 30i64.saturating_mul(1i64 << attempts.clamp(0, 7));
    chrono::Duration::seconds(secs.min(3600))
}

/// Send what is due, as one message. Returns how many alerts were delivered.
pub async fn flush(st: &AppState) -> anyhow::Result<usize> {
    let tg = &st.cfg.telegram;
    let now = st.now();
    if !tg.enabled() {
        let _w = st.write_lock.lock().await;
        sqlx::query("UPDATE alerts_log SET status = 'unsent' WHERE status = 'pending'")
            .execute(&st.pool)
            .await?;
        return Ok(0);
    }
    let sent_last_hour: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(1), 0) FROM telegram_sends WHERE sent_at > ?")
            .bind(ts(now - chrono::Duration::hours(1)))
            .fetch_one(&st.pool)
            .await?;
    if sent_last_hour >= i64::from(tg.max_messages_per_hour) {
        return Ok(0);
    }
    let rows = sqlx::query(
        "SELECT id, text, attempts FROM alerts_log WHERE status = 'pending' \
         AND next_attempt_at <= ? ORDER BY id LIMIT 100",
    )
    .bind(ts(now))
    .fetch_all(&st.pool)
    .await?;
    let mut picked: Vec<(i64, i64)> = Vec::new();
    let mut body = String::new();
    for row in &rows {
        let text: String = row.get(1);
        if !picked.is_empty() && body.len() + text.len() + 2 > MESSAGE_BUDGET {
            break;
        }
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&text);
        picked.push((row.get(0), row.get(2)));
    }
    if picked.is_empty() {
        return Ok(0);
    }
    let message = if picked.len() > 1 {
        format!("PRRO: сповіщень {}\n\n{body}", picked.len())
    } else {
        body
    };
    let api = format!(
        "{}/bot{}/sendMessage",
        tg.api_base.trim_end_matches('/'),
        tg.bot_token.clone().unwrap_or_default()
    );
    let chat = tg.chat_id.clone().unwrap_or_default();
    let timeout = Duration::from_secs(tg.timeout_seconds.max(1));
    let message = truncate(&message, 4000).to_string();
    let outcome = tokio::task::spawn_blocking(move || send(&api, &chat, &message, timeout))
        .await
        .unwrap_or_else(|e| Err(format!("task: {e}")));
    let _w = st.write_lock.lock().await;
    let now = st.now();
    match outcome {
        Ok(()) => {
            for (id, _) in &picked {
                sqlx::query("UPDATE alerts_log SET status = 'sent', sent_at = ? WHERE id = ?")
                    .bind(ts(now))
                    .bind(id)
                    .execute(&st.pool)
                    .await?;
            }
            sqlx::query("INSERT INTO telegram_sends (sent_at, alerts) VALUES (?, ?)")
                .bind(ts(now))
                .bind(picked.len() as i64)
                .execute(&st.pool)
                .await?;
            Ok(picked.len())
        }
        Err(why) => {
            tracing::warn!(error = %why, alerts = picked.len(), "telegram send failed; will retry");
            for (id, attempts) in &picked {
                sqlx::query(
                    "UPDATE alerts_log SET attempts = attempts + 1, next_attempt_at = ?, \
                     last_error = ? WHERE id = ?",
                )
                .bind(ts(now + backoff(*attempts)))
                .bind(&why)
                .bind(id)
                .execute(&st.pool)
                .await?;
            }
            Ok(0)
        }
    }
}

/// One `sendMessage`. The error never names the address (it holds the token).
fn send(api: &str, chat_id: &str, text: &str, timeout: Duration) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout(timeout)
        .redirects(0)
        .build();
    let body = serde_json::json!({
        "chat_id": chat_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    match agent
        .post(api)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
    {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, _)) => Err(format!("status {code}")),
        Err(ureq::Error::Transport(t)) => Err(format!("transport: {}", t.kind())),
    }
}

/// The daily digest's text (the last 24 hours).
pub async fn digest_text(conn: &mut SqliteConnection, now: DateTime<Utc>) -> sqlx::Result<String> {
    let since = ts(now - chrono::Duration::hours(24));
    let day_from = crate::util::day(now - chrono::Duration::hours(24));
    let installs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM installations")
        .fetch_one(&mut *conn)
        .await?;
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM installations WHERE last_seen_at > ?")
        .bind(&since)
        .fetch_one(&mut *conn)
        .await?;
    let red: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM installations WHERE health = 'red'")
        .fetch_one(&mut *conn)
        .await?;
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
    let docs: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(count), 0) FROM daily_docs WHERE day >= ?")
            .bind(&day_from)
            .fetch_one(&mut *conn)
            .await?;
    let user_reports: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_reports WHERE received_at > ?")
            .bind(&since)
            .fetch_one(&mut *conn)
            .await?;
    let top = sqlx::query(
        "SELECT p.source, p.kind, p.code, SUM(o.count) AS n FROM problem_occurrences o \
         JOIN problems p ON p.fingerprint = o.fingerprint WHERE o.day >= ? \
         AND p.status != 'ignored' GROUP BY o.fingerprint ORDER BY n DESC LIMIT 5",
    )
    .bind(&day_from)
    .fetch_all(&mut *conn)
    .await?;
    let mut text = format!(
        "PRRO: зведення за добу\nУстановок: {installs}, на зв'язку: {seen}, червоних: {red}\n\
         Документів: {docs}\nНових проблем: {new_problems}, падінь: {crashes}, \
         повідомлень користувачів: {user_reports}"
    );
    if !top.is_empty() {
        text.push_str("\nНайчастіші проблеми:");
        for r in top {
            let (s, k, c, n): (String, String, String, i64) =
                (r.get(0), r.get(1), r.get(2), r.get(3));
            text.push_str(&format!("\n• {s}/{k}/{c}: {n}"));
        }
    }
    Ok(text)
}
