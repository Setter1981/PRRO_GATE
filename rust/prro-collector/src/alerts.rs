//! Alerts: an episode is one `alerts_log` row (its `dedup_key` is unique, so a condition that
//! persists is alerted once). A separate loop sends the pending ones to Telegram, grouped into
//! one message, within an hourly message budget; a failure is logged (without the address,
//! which carries the bot token) and retried with backoff. Ingestion only inserts rows — it
//! never waits on Telegram. While Telegram is not configured a row stays pending; once it is,
//! the rows older than a day are marked `expired` and counted in one line, the rest are sent.
//! Every row, with its delivery state, is on the page «Сповіщення» (`/alerts`).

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

/// Telegram's limit is 4096 characters; stay well below (alerts are grouped up to this many
/// bytes).
const MESSAGE_BUDGET: usize = 3500;
/// Telegram's limit on one message, characters.
pub const TELEGRAM_CHARS: usize = 4096;

/// Record one part of a daily report (`crate::reports`): kept whole (a part is built under
/// Telegram's limit), sent as a message of its own. `false` — already recorded.
pub async fn enqueue_report(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
    kind: &str,
    dedup_key: &str,
    text: &str,
) -> sqlx::Result<bool> {
    let text: String = text.chars().take(TELEGRAM_CHARS).collect();
    let n = sqlx::query(
        "INSERT OR IGNORE INTO alerts_log (created_at, kind, dedup_key, text, next_attempt_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(ts(now))
    .bind(kind)
    .bind(truncate(dedup_key, 300))
    .bind(&text)
    .bind(ts(now))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if n > 0 {
        tracing::info!(kind, "report recorded");
    }
    Ok(n > 0)
}

/// A daily report's part: sent alone and whole.
pub fn is_report(kind: &str) -> bool {
    kind == crate::reports::MORNING_KIND || kind == crate::reports::EVENING_KIND
}

fn backoff(attempts: i64) -> chrono::Duration {
    let secs = 30i64.saturating_mul(1i64 << attempts.clamp(0, 7));
    chrono::Duration::seconds(secs.min(3600))
}

/// The next message from the due rows (`(id, kind, text, attempts)`, oldest first): the
/// pending alerts grouped (as many as fit [`MESSAGE_BUDGET`]); when none, the oldest report
/// part alone.
fn next_message(rows: &[(i64, String, String, i64)]) -> Option<(Vec<(i64, i64)>, String)> {
    let mut picked: Vec<(i64, i64)> = Vec::new();
    let mut body = String::new();
    for (id, _, text, attempts) in rows.iter().filter(|r| !is_report(&r.1)) {
        if !picked.is_empty() && body.len() + text.len() + 2 > MESSAGE_BUDGET {
            break;
        }
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(text);
        picked.push((*id, *attempts));
    }
    if !picked.is_empty() {
        let message = if picked.len() > 1 {
            format!("PRRO: сповіщень {}\n\n{body}", picked.len())
        } else {
            body
        };
        return Some((picked, truncate(&message, 4000).to_string()));
    }
    let (id, _, text, attempts) = rows.iter().find(|r| is_report(&r.1))?;
    Some((
        vec![(*id, *attempts)],
        text.chars().take(TELEGRAM_CHARS).collect(),
    ))
}

/// A row not delivered this long after it was raised is no longer sent: it is marked
/// `expired` (readable on the page «Сповіщення») and counted in ONE line.
pub const EXPIRE_AFTER_HOURS: i64 = 24;

/// Mark the pending rows older than [`EXPIRE_AFTER_HOURS`] `expired` and, when there were any,
/// record ONE line saying how many — instead of a flood of stale alerts. `n` — how many.
pub async fn expire_old(conn: &mut SqliteConnection, now: DateTime<Utc>) -> sqlx::Result<u64> {
    let n = sqlx::query(
        "UPDATE alerts_log SET status = 'expired' WHERE status = 'pending' AND created_at < ?",
    )
    .bind(ts(now - chrono::Duration::hours(EXPIRE_AFTER_HOURS)))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if n > 0 {
        let text = format!(
            "[колектор] Не доставлено сповіщень: {n} — Telegram був вимкнений або недоступний \
             понад {EXPIRE_AFTER_HOURS} год; їх видно на сторінці «Сповіщення» колектора."
        );
        enqueue(conn, now, "expired", &format!("expired:{}", ts(now)), &text).await?;
        tracing::warn!(expired = n, "alerts not delivered in time marked expired");
    }
    Ok(n)
}

/// Send what is due while the hourly message budget lasts: the pending alerts grouped into
/// messages, each pending report part as a message of its own. Quiet hours do not hold
/// anything back here (they only keep the silence alert from being raised). Returns how many
/// rows were delivered; a failed send ends the round (its rows back off).
///
/// Without Telegram nothing changes: the rows stay pending. Once it can send, the rows older
/// than [`EXPIRE_AFTER_HOURS`] are expired first ([`expire_old`]: one line), the rest are sent.
pub async fn flush(st: &AppState) -> anyhow::Result<usize> {
    let tg = &st.cfg.telegram;
    if !tg.enabled() {
        return Ok(0);
    }
    {
        let _w = st.write_lock.lock().await;
        let mut tx = st.pool.begin().await?;
        expire_old(&mut tx, st.now()).await?;
        tx.commit().await?;
    }
    let mut delivered = 0;
    loop {
        let now = st.now();
        let sent_last_hour: i64 =
            sqlx::query_scalar("SELECT COALESCE(SUM(1), 0) FROM telegram_sends WHERE sent_at > ?")
                .bind(ts(now - chrono::Duration::hours(1)))
                .fetch_one(&st.pool)
                .await?;
        if sent_last_hour >= i64::from(tg.max_messages_per_hour) {
            break;
        }
        let rows: Vec<(i64, String, String, i64)> = sqlx::query(
            "SELECT id, kind, text, attempts FROM alerts_log WHERE status = 'pending' \
             AND next_attempt_at <= ? ORDER BY id LIMIT 100",
        )
        .bind(ts(now))
        .fetch_all(&st.pool)
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
        let Some((picked, message)) = next_message(&rows) else {
            break;
        };
        let api = format!(
            "{}/bot{}/sendMessage",
            tg.api_base.trim_end_matches('/'),
            tg.bot_token.clone().unwrap_or_default()
        );
        let chat = tg.chat_id.clone().unwrap_or_default();
        let timeout = Duration::from_secs(tg.timeout_seconds.max(1));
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
                delivered += picked.len();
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
                break;
            }
        }
    }
    Ok(delivered)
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
