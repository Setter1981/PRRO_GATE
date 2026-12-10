//! Repository for `ui_credentials` (SECURE database, `migrations_secure/043`): the PINs of
//! the local admin page — salt + slow hash + attempt counters, never the PIN.
//!
//! No row for a subject means the factory default PIN is in force (see the migration
//! header); [`get`] returns `None` then. Every function takes the SECURE pool.

use sqlx::SqlitePool;

/// Whose PIN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiRole {
    /// The admin page.
    Admin,
    /// A cashier (console — slice B).
    Cashier,
}

impl UiRole {
    pub fn as_str(self) -> &'static str {
        match self {
            UiRole::Admin => "admin",
            UiRole::Cashier => "cashier",
        }
    }
}

/// A stored credential row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCredential {
    /// `Some` once the PIN has been changed from the default: (salt, hash, iterations).
    pub hash: Option<StoredHash>,
    pub failed_attempts: i64,
    /// RFC 3339 UTC.
    pub locked_until: Option<String>,
    /// RFC 3339 UTC.
    pub changed_at: Option<String>,
}

/// A salted PBKDF2 hash as stored.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredHash {
    pub salt: Vec<u8>,
    pub pin_hash: Vec<u8>,
    pub kdf_iterations: u32,
}

impl std::fmt::Debug for StoredHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredHash")
            .field("salt", &"<redacted>")
            .field("pin_hash", &"<redacted>")
            .field("kdf_iterations", &self.kdf_iterations)
            .finish()
    }
}

type Row = (
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<i64>,
    i64,
    Option<String>,
    Option<String>,
);

/// The row of `(role, subject_id)`; `None` = never written (default PIN, no failures).
pub async fn get(
    pool: &SqlitePool,
    role: UiRole,
    subject_id: &str,
) -> sqlx::Result<Option<UiCredential>> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT salt, pin_hash, kdf_iterations, failed_attempts, locked_until, changed_at \
         FROM ui_credentials WHERE role = ? AND subject_id = ?",
    )
    .bind(role.as_str())
    .bind(subject_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(salt, pin_hash, iterations, failed_attempts, locked_until, changed_at)| {
            let hash = match (salt, pin_hash, iterations) {
                (Some(salt), Some(pin_hash), Some(it)) => Some(StoredHash {
                    salt,
                    pin_hash,
                    kdf_iterations: u32::try_from(it).unwrap_or(u32::MAX),
                }),
                _ => None,
            };
            UiCredential {
                hash,
                failed_attempts,
                locked_until,
                changed_at,
            }
        },
    ))
}

/// Count one wrong entry; returns the new consecutive count. Creates the row (default PIN
/// still in force) when there is none. One statement — atomic.
pub async fn record_failure(
    pool: &SqlitePool,
    role: UiRole,
    subject_id: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO ui_credentials (role, subject_id, failed_attempts) VALUES (?, ?, 1) \
         ON CONFLICT (role, subject_id) DO UPDATE SET failed_attempts = failed_attempts + 1 \
         RETURNING failed_attempts",
    )
    .bind(role.as_str())
    .bind(subject_id)
    .fetch_one(pool)
    .await
}

/// Lock the subject until `locked_until` (RFC 3339 UTC) and restart the counter.
pub async fn lock_until(
    pool: &SqlitePool,
    role: UiRole,
    subject_id: &str,
    locked_until: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE ui_credentials SET locked_until = ?, failed_attempts = 0 \
         WHERE role = ? AND subject_id = ?",
    )
    .bind(locked_until)
    .bind(role.as_str())
    .bind(subject_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// A correct entry: clear the counter and any expired lock. No-op without a row.
pub async fn record_success(pool: &SqlitePool, role: UiRole, subject_id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE ui_credentials SET failed_attempts = 0, locked_until = NULL \
         WHERE role = ? AND subject_id = ?",
    )
    .bind(role.as_str())
    .bind(subject_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Store a new PIN hash (the default PIN is no longer in force), clearing counters.
pub async fn set_hash(
    pool: &SqlitePool,
    role: UiRole,
    subject_id: &str,
    hash: &StoredHash,
    changed_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO ui_credentials \
             (role, subject_id, salt, pin_hash, kdf_iterations, failed_attempts, locked_until, changed_at) \
         VALUES (?, ?, ?, ?, ?, 0, NULL, ?) \
         ON CONFLICT (role, subject_id) DO UPDATE SET \
             salt = excluded.salt, pin_hash = excluded.pin_hash, \
             kdf_iterations = excluded.kdf_iterations, failed_attempts = 0, \
             locked_until = NULL, changed_at = excluded.changed_at",
    )
    .bind(role.as_str())
    .bind(subject_id)
    .bind(&hash.salt)
    .bind(&hash.pin_hash)
    .bind(i64::from(hash.kdf_iterations))
    .bind(changed_at)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_hash_debug_redacts_salt_and_hash() {
        let h = StoredHash {
            salt: vec![0xAB; 16],
            pin_hash: vec![0xCD; 32],
            kdf_iterations: 7,
        };
        let d = format!("{h:?}");
        assert!(
            d.contains("<redacted>") && d.contains("kdf_iterations: 7"),
            "{d}"
        );
        assert!(
            !d.contains("171") && !d.contains("205") && !d.contains("ab"),
            "{d}"
        );
    }
}
