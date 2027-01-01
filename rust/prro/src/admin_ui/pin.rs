//! PIN checking for the admin page (and, in slice B, the cashier console): the factory
//! default, the salted slow hash, the 5-attempt / 5-minute lock, and the audit rows.
//!
//! The PIN itself is never stored, logged, audited or echoed: it lives in the request body,
//! is hashed on a blocking thread and dropped.

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use rand_core::{OsRng, RngCore};
use sha2::Sha256;
use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::db::repositories::ui_credentials::{self, StoredHash, UiRole};

/// The factory default PIN (operator ruling 2026-12-09) — a product value, documented, not
/// anybody's secret. While it is in force every signed-in page asks to change it.
pub const DEFAULT_PIN: &str = "2101";

/// Wrong entries in a row that lock the subject.
pub const MAX_FAILED_ATTEMPTS: i64 = 5;

/// How long a lock lasts.
pub const LOCK_MINUTES: i64 = 5;

/// PBKDF2-HMAC-SHA256 work factor for a newly stored PIN (OWASP 2023 figure for
/// PBKDF2-HMAC-SHA256). Stored per row, so a later change of this constant applies at the
/// next PIN change.
pub const PRODUCTION_KDF_ITERATIONS: u32 = 600_000;

/// The admin page's subject id.
pub const ADMIN_SUBJECT: &str = "admin";

/// Audit `entity_type` of the admin page's rows.
pub const AUDIT_ENTITY: &str = "admin_ui";

/// A PIN is 4 to 12 decimal digits.
pub fn is_valid_pin_format(pin: &str) -> bool {
    (4..=12).contains(&pin.len()) && pin.bytes().all(|b| b.is_ascii_digit())
}

/// Equality that does not stop at the first differing byte.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn derive(pin: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(pin.as_bytes(), salt, iterations.max(1), &mut out);
    out
}

/// Hash `pin` with a fresh random salt.
pub async fn hash_new(pin: String, iterations: u32) -> anyhow::Result<StoredHash> {
    tokio::task::spawn_blocking(move || {
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let hash = derive(&pin, &salt, iterations);
        StoredHash {
            salt: salt.to_vec(),
            pin_hash: hash.to_vec(),
            kdf_iterations: iterations,
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("PIN hashing task failed: {e}"))
}

/// Does `pin` match `stored` (`None` = the default PIN is in force)?
pub async fn matches(pin: String, stored: Option<StoredHash>) -> anyhow::Result<bool> {
    match stored {
        None => Ok(constant_time_eq(pin.as_bytes(), DEFAULT_PIN.as_bytes())),
        Some(h) => tokio::task::spawn_blocking(move || {
            let got = derive(&pin, &h.salt, h.kdf_iterations);
            constant_time_eq(&got, &h.pin_hash)
        })
        .await
        .map_err(|e| anyhow::anyhow!("PIN check task failed: {e}")),
    }
}

/// The outcome of one PIN entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Ok,
    /// Wrong PIN; `left` entries remain before the lock.
    Wrong {
        left: i64,
    },
    /// Locked until this instant (this entry was not checked, or it was the 5th wrong one).
    Locked {
        until: DateTime<Utc>,
    },
}

/// Whether the subject is still on the factory default PIN.
pub async fn default_in_force(
    secure: &SqlitePool,
    role: UiRole,
    subject: &str,
) -> sqlx::Result<bool> {
    Ok(ui_credentials::get(secure, role, subject)
        .await?
        .is_none_or(|c| c.hash.is_none()))
}

/// The entries made during a lock, per subject. They are not checked, so whoever makes them can make
/// thousands: the first one of a lock gets its audit row, the others are counted, and the count is
/// written at the subject's first entry after the lock. In memory: a restart forgets it.
#[derive(Debug, Default)]
pub struct LockedEntries(Mutex<HashMap<(&'static str, String), Locked>>);

#[derive(Debug)]
struct Locked {
    until: DateTime<Utc>,
    suppressed: u64,
}

impl LockedEntries {
    fn inner(&self) -> std::sync::MutexGuard<'_, HashMap<(&'static str, String), Locked>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether this entry is the first one of the lock that ends at `until`.
    fn is_first(&self, role: UiRole, subject: &str, until: DateTime<Utc>) -> bool {
        let mut inner = self.inner();
        match inner.get_mut(&(role.as_str(), subject.to_string())) {
            Some(lock) if lock.until == until => {
                lock.suppressed += 1;
                false
            }
            _ => {
                let lock = Locked {
                    until,
                    suppressed: 0,
                };
                inner.insert((role.as_str(), subject.to_string()), lock);
                true
            }
        }
    }

    /// The lock that is over, if entries of it were left out of the audit.
    fn take(&self, role: UiRole, subject: &str) -> Option<Locked> {
        let lock = self.inner().remove(&(role.as_str(), subject.to_string()));
        lock.filter(|lock| lock.suppressed > 0)
    }
}

/// What a PIN entry is checked against and audited in.
pub struct Desk<'a> {
    pub main: &'a SqlitePool,
    pub secure: &'a SqlitePool,
    pub locked: &'a LockedEntries,
}

/// Check one PIN entry: lock, counter, audit. `purpose` goes into the audit payload
/// (`"login"` / `"pin_change"`). The caller serialises entries (one at a time), so the
/// counter cannot be raced.
pub async fn check_entry(
    desk: Desk<'_>,
    role: UiRole,
    subject: &str,
    pin: String,
    now: DateTime<Utc>,
    purpose: &str,
) -> anyhow::Result<CheckOutcome> {
    let Desk {
        main,
        secure,
        locked,
    } = desk;
    let cred = ui_credentials::get(secure, role, subject).await?;
    if let Some(until) = cred
        .as_ref()
        .and_then(|c| c.locked_until.as_deref())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
        .filter(|until| *until > now)
    {
        if locked.is_first(role, subject, until) {
            audit(
                main,
                "ADMIN_UI_LOGIN_FAILED",
                Severity::Warning,
                subject,
                serde_json::json!({ "role": role.as_str(), "purpose": purpose, "reason": "locked",
                                    "locked_until": until.to_rfc3339() }),
            )
            .await;
        }
        return Ok(CheckOutcome::Locked { until });
    }
    if let Some(over) = locked.take(role, subject) {
        audit(
            main,
            "ADMIN_UI_LOGIN_FAILED",
            Severity::Warning,
            subject,
            serde_json::json!({ "role": role.as_str(), "reason": "locked",
                                "locked_until": over.until.to_rfc3339(),
                                "suppressed": over.suppressed }),
        )
        .await;
    }
    let stored = cred.and_then(|c| c.hash);
    if matches(pin, stored).await? {
        ui_credentials::record_success(secure, role, subject).await?;
        if purpose == "login" {
            audit(
                main,
                "ADMIN_UI_LOGIN_OK",
                Severity::Info,
                subject,
                serde_json::json!({ "role": role.as_str() }),
            )
            .await;
        }
        return Ok(CheckOutcome::Ok);
    }
    let failed = ui_credentials::record_failure(secure, role, subject).await?;
    audit(
        main,
        "ADMIN_UI_LOGIN_FAILED",
        Severity::Warning,
        subject,
        serde_json::json!({ "role": role.as_str(), "purpose": purpose, "reason": "wrong_pin",
                            "failed_attempts": failed }),
    )
    .await;
    if failed >= MAX_FAILED_ATTEMPTS {
        let until = now + Duration::minutes(LOCK_MINUTES);
        ui_credentials::lock_until(
            secure,
            role,
            subject,
            &until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
        .await?;
        audit(
            main,
            "ADMIN_UI_LOCKED",
            Severity::Warning,
            subject,
            serde_json::json!({ "role": role.as_str(), "failed_attempts": failed,
                                "locked_until": until.to_rfc3339() }),
        )
        .await;
        return Ok(CheckOutcome::Locked { until });
    }
    Ok(CheckOutcome::Wrong {
        left: MAX_FAILED_ATTEMPTS - failed,
    })
}

/// Store a new PIN for the subject and audit it (no PIN in the payload).
pub async fn change(
    main: &SqlitePool,
    secure: &SqlitePool,
    role: UiRole,
    subject: &str,
    new_pin: String,
    iterations: u32,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let hash = hash_new(new_pin, iterations).await?;
    ui_credentials::set_hash(
        secure,
        role,
        subject,
        &hash,
        &now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
    .await?;
    audit(
        main,
        "ADMIN_UI_PIN_CHANGED",
        Severity::Info,
        subject,
        serde_json::json!({ "role": role.as_str() }),
    )
    .await;
    Ok(())
}

/// Append an admin-page audit row; a failure is traced, never surfaced to the browser.
async fn audit(
    main: &SqlitePool,
    event: &str,
    severity: Severity,
    subject: &str,
    payload: serde_json::Value,
) {
    if let Err(e) = audit_log::append(
        main,
        AUDIT_ENTITY,
        subject,
        event,
        severity,
        Some("admin_ui"),
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::error!(target: "prro::admin_ui", event, error = %e, "admin UI audit row failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_format() {
        assert!(is_valid_pin_format("2101"));
        assert!(is_valid_pin_format("123456789012"));
        assert!(!is_valid_pin_format("123"));
        assert!(!is_valid_pin_format("1234567890123"));
        assert!(!is_valid_pin_format("12a4"));
        assert!(!is_valid_pin_format(" 1234"));
    }

    #[tokio::test]
    async fn hash_round_trip_and_salt_is_fresh() {
        let a = hash_new("5555".into(), 10).await.unwrap();
        let b = hash_new("5555".into(), 10).await.unwrap();
        assert_ne!(a.salt, b.salt);
        assert_ne!(a.pin_hash, b.pin_hash);
        assert!(matches("5555".into(), Some(a.clone())).await.unwrap());
        assert!(!matches("5556".into(), Some(a)).await.unwrap());
        assert!(matches(DEFAULT_PIN.into(), None).await.unwrap());
        assert!(!matches("0000".into(), None).await.unwrap());
    }
}
