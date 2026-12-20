//! The emergency regime for offline work (owner's ruling 2026-12-16).
//!
//! For the period of martial law, a state of emergency or force majeure the law allows offline
//! work and the use of the fiscal numbers the tax service reserved in advance past 36 hours in a
//! row and 168 hours a month (Law 265/95-ВР, section II, transitional point 13). It lifts ONLY
//! the time limits: an offline document still needs an unused offline code the tax service
//! issued (art. 5). So the regime is nothing but the two existing enforcement toggles turned off
//! (`[offline] emergency_regime`, `config::OfflineCfg`); the code checks
//! (`inline::enforce_offline_close_reserve`, the session BEGIN's pool check, `auto_entry`'s
//! count) never read it, and the time is still counted and shown (`time_budget`).
//!
//! What this module adds: the words the admin page and `prro doctor` say about it, and ONE audit
//! row per crossing while a limit is lifted ([`record_crossings`]) — an offline session passing
//! 36 h, a register's month passing 168 h. With the limit enforced nothing is written here: the
//! op over the limit is refused before (the existing refusal path).

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::services::time_budget::{
    Budgets, OFFLINE_MONTH_MAX_SECONDS, OFFLINE_SESSION_MAX_SECONDS,
};

/// An offline session passed 36 h while that limit is lifted. Entity: the session
/// (`offline_session`, its id in hex) — one row per session.
pub const EVENT_SESSION_36H_PASSED: &str = "OFFLINE_SESSION_36H_PASSED_LIMIT_LIFTED";
/// A register's offline time this calendar month (Kyiv) passed 168 h while that limit is lifted.
/// Entity: the register (`fn`); the month in the payload (`"month": "YYYY-MM"`) — one row per
/// register and month.
pub const EVENT_MONTH_168H_PASSED: &str = "OFFLINE_MONTH_168H_PASSED_LIMIT_LIFTED";

/// The config key of the regime itself.
pub const REGIME_KEY: &str = "offline.emergency_regime";

/// Which offline time limits config lifts, and by which key. `None`: the limit is enforced — or
/// the gate carries no policy at all (`time_budget::system_gate`) — and nothing is recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiftedLimits {
    pub session_36h: Option<&'static str>,
    pub month_168h: Option<&'static str>,
}

/// Why a limit is not enforced, in the admin page's words (Ukrainian).
pub const LIFTED_WHY_UA: &str = "На період воєнного, надзвичайного стану або обставин \
     непереборної сили закон дозволяє працювати офлайн довше за 36 год підряд і 168 год на \
     місяць (Закон № 265/95-ВР, розд. II «Прикінцеві положення», п. 13). Офлайн-коди лишаються \
     обов'язковими: офлайн-документ видається лише з невикористаним кодом, який ДПС видала \
     заздалегідь. Час офлайну й далі рахується і показується.";

/// The one `prro doctor` line about the offline time limits.
pub fn doctor_line(
    session_36h_lifted_by: Option<&str>,
    month_168h_lifted_by: Option<&str>,
) -> String {
    match (session_36h_lifted_by, month_168h_lifted_by) {
        (None, None) => {
            "[OK]  offline limits: 36 h per session and 168 h per month enforced".to_string()
        }
        (s, m) => {
            let part = |name: &str, by: Option<&str>| match by {
                Some(key) => format!("{name} LIFTED by {key}"),
                None => format!("{name} enforced"),
            };
            format!(
                "[INFO] offline limits: {}; {} — allowed only for the period of martial law, a \
                 state of emergency or force majeure (Law 265/95-VR, section II, transitional \
                 point 13); offline codes stay mandatory, the time is still counted",
                part("36 h per session", s),
                part("168 h per month", m)
            )
        }
    }
}

/// The "YYYY-MM" of the calendar month the 168 h budget counts at `now` — the Kyiv calendar
/// month, as `time_budget` counts it.
pub fn month_key(now: DateTime<Utc>) -> String {
    now.with_timezone(&chrono_tz::Europe::Kiev)
        .format("%Y-%m")
        .to_string()
}

/// Write the once-per-crossing audit row for every lifted limit `budgets` shows passed: the
/// register's OPEN offline session at or past 36 h, its month at or past 168 h. Already recorded
/// (an existing row for the same session / register and month) — nothing is written: "once"
/// comes from the audit log itself, so it survives a restart. Called by the write path's
/// admission gate under the register's lease, for an op it admitted; one short transaction,
/// only when a lifted limit is passed (reads + at most two inserts; no network, no crypto).
pub async fn record_crossings(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    fiscal_number: &str,
    lifted: LiftedLimits,
    budgets: &Budgets,
) -> anyhow::Result<()> {
    let session = lifted.session_36h.and_then(|key| {
        budgets
            .session_seconds
            .filter(|s| *s >= OFFLINE_SESSION_MAX_SECONDS)
            .map(|s| (key, s))
    });
    let month = lifted.month_168h.and_then(|key| {
        budgets
            .month_seconds
            .filter(|s| *s >= OFFLINE_MONTH_MAX_SECONDS)
            .map(|s| (key, s))
    });
    if session.is_none() && month.is_none() {
        return Ok(());
    }
    let fn_owned = fiscal_number.to_string();
    let month_key = month_key(now);
    crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            if let Some((key, used)) = session {
                let open: Option<(Vec<u8>, String)> = sqlx::query_as(
                    "SELECT offline_session_id, opened_at FROM offline_sessions \
                     WHERE fiscal_number = ? AND state = 'OPEN' LIMIT 1",
                )
                .bind(&fn_owned)
                .fetch_optional(&mut **tx)
                .await?;
                if let Some((id, opened_at)) = open {
                    let id_hex = crate::services::write_path::types::hex_encode_lower(&id);
                    let seen: Option<i64> = sqlx::query_scalar(
                        "SELECT 1 FROM audit_log \
                         WHERE entity_type = 'offline_session' AND entity_id = ? AND event_type = ? \
                         LIMIT 1",
                    )
                    .bind(&id_hex)
                    .bind(EVENT_SESSION_36H_PASSED)
                    .fetch_optional(&mut **tx)
                    .await?;
                    if seen.is_none() {
                        let payload = serde_json::json!({
                            "fiscal_number": fn_owned,
                            "limit": "36h",
                            "offline_session_id": id_hex,
                            "opened_at": opened_at,
                            "used_seconds": used,
                            "used_hours": tenths_of_hours(used),
                            "limit_hours": OFFLINE_SESSION_MAX_SECONDS / 3600,
                            "lifted_by": key,
                        });
                        audit_log::append_tx(
                            tx,
                            "offline_session",
                            &id_hex,
                            EVENT_SESSION_36H_PASSED,
                            Severity::Warning,
                            None,
                            Some(&payload.to_string()),
                        )
                        .await?;
                    }
                }
            }
            if let Some((key, used)) = month {
                let seen: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM audit_log \
                     WHERE entity_type = 'fn' AND entity_id = ? AND event_type = ? \
                       AND json_extract(event_payload_json, '$.month') = ? \
                     LIMIT 1",
                )
                .bind(&fn_owned)
                .bind(EVENT_MONTH_168H_PASSED)
                .bind(&month_key)
                .fetch_optional(&mut **tx)
                .await?;
                if seen.is_none() {
                    let payload = serde_json::json!({
                        "fiscal_number": fn_owned,
                        "limit": "168h",
                        "month": month_key,
                        "used_seconds": used,
                        "used_hours": tenths_of_hours(used),
                        "limit_hours": OFFLINE_MONTH_MAX_SECONDS / 3600,
                        "lifted_by": key,
                    });
                    audit_log::append_tx(
                        tx,
                        "fn",
                        &fn_owned,
                        EVENT_MONTH_168H_PASSED,
                        Severity::Warning,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                }
            }
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// Seconds as hours with one decimal (rounded down), for a person reading the payload.
fn tenths_of_hours(seconds: i64) -> f64 {
    (seconds.max(0) / 360) as f64 / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_doctor_line_says_which_limit_is_lifted_and_by_what() {
        assert_eq!(
            doctor_line(None, None),
            "[OK]  offline limits: 36 h per session and 168 h per month enforced"
        );
        let both = doctor_line(Some(REGIME_KEY), Some(REGIME_KEY));
        assert!(both.starts_with("[INFO] offline limits: 36 h per session LIFTED by offline.emergency_regime; 168 h per month LIFTED by offline.emergency_regime"), "{both}");
        assert!(both.contains("martial law"), "{both}");
        assert!(both.contains("transitional point 13"), "{both}");
        assert!(both.contains("offline codes stay mandatory"), "{both}");
        let one = doctor_line(Some("offline.enforce_offline_session_36h"), None);
        assert!(
            one.starts_with("[INFO] offline limits: 36 h per session LIFTED by offline.enforce_offline_session_36h; 168 h per month enforced"),
            "{one}"
        );
    }

    #[test]
    fn hours_and_month_are_read_as_a_person_reads_them() {
        assert_eq!(tenths_of_hours(36 * 3600 + 1799), 36.4);
        assert_eq!(tenths_of_hours(-5), 0.0);
        // Re-based 2026-12-20: the month is the Kyiv calendar month — its last second of
        // December is 21:59:59 UTC (winter time); 22:00 UTC is already January there.
        assert_eq!(
            month_key(
                DateTime::parse_from_rfc3339("2026-12-31T21:59:59Z")
                    .unwrap()
                    .with_timezone(&Utc)
            ),
            "2026-12"
        );
        assert_eq!(
            month_key(
                DateTime::parse_from_rfc3339("2026-12-31T22:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            ),
            "2027-01"
        );
    }
}
