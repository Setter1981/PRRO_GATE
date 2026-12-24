//! Who may post: an enrollment key we issued (not revoked) and the installation's own secret —
//! trusted on first use (bound to the install id), then it must match. Only SHA-256 hashes of
//! keys and secrets are stored; secrets are compared in constant time. A new installation
//! without a key goes by [`crate::admission`].

use chrono::{DateTime, Utc};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::util::{ct_eq, random_hex, sha256_hex, ts};

/// The outcome of a successful check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    /// An installation we know; its secret matched.
    Known,
    /// A new installation with a valid enrollment key: bind this secret to it.
    New { key_id: i64, secret_sha256: String },
    /// A new installation without a key: refused, or — when its gateway understands admission —
    /// it waits ([`crate::admission`]). If it has a card, its secret matched the card's.
    Stranger { secret_sha256: String },
}

/// The two rows of `enrollment_keys` that stand for "admitted without a key": what
/// `key_sha256` holds for them (never a SHA-256, so no key matches).
pub const RESERVED_LIST: &str = "reserved:list";
pub const RESERVED_HAND: &str = "reserved:hand";

/// Install ids are the gateway's random hex; accept a tolerant, safe alphabet.
pub fn valid_install_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The secret from `Authorization: Bearer <secret>`.
pub fn bearer(header: Option<&str>) -> Option<&str> {
    let v = header?.trim();
    let rest = v
        .strip_prefix("Bearer ")
        .or_else(|| v.strip_prefix("bearer "))?;
    let s = rest.trim();
    (!s.is_empty()).then_some(s)
}

/// A usable key: issued and not revoked → its id.
async fn live_key(conn: &mut SqliteConnection, key: &str) -> sqlx::Result<Option<i64>> {
    let row =
        sqlx::query("SELECT id FROM enrollment_keys WHERE key_sha256 = ? AND revoked_at IS NULL")
            .bind(sha256_hex(key.as_bytes()))
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row.map(|r| r.get::<i64, _>(0)))
}

/// `None` = 401. Runs under the write lock (so a first use cannot race another).
pub async fn authenticate(
    conn: &mut SqliteConnection,
    install_id: &str,
    secret: Option<&str>,
    enrollment_key: Option<&str>,
) -> sqlx::Result<Option<Identity>> {
    let Some(secret) = secret.filter(|s| s.len() >= 16 && s.len() <= 256) else {
        return Ok(None);
    };
    // A key in the header must always be a live one.
    let header_key = match enrollment_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => match live_key(conn, k).await? {
            Some(id) => Some(id),
            None => return Ok(None),
        },
        None => None,
    };
    let row = sqlx::query(
        "SELECT i.secret_sha256, k.revoked_at FROM installations i \
         JOIN enrollment_keys k ON k.id = i.enrollment_key_id WHERE i.install_id = ?",
    )
    .bind(install_id)
    .fetch_optional(&mut *conn)
    .await?;
    let presented = sha256_hex(secret.as_bytes());
    match row {
        Some(row) => {
            let stored: String = row.get(0);
            let revoked: Option<String> = row.get(1);
            // Revoking the key an installation enrolled with cuts that installation off.
            if revoked.is_some() || !ct_eq(stored.as_bytes(), presented.as_bytes()) {
                return Ok(None);
            }
            Ok(Some(Identity::Known))
        }
        None => {
            // Waiting or refused: the secret was bound when its card was made.
            let bound: Option<String> =
                sqlx::query_scalar("SELECT secret_sha256 FROM admission_cards WHERE install_id = ?")
                    .bind(install_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if bound.is_some_and(|b| !ct_eq(b.as_bytes(), presented.as_bytes())) {
                return Ok(None);
            }
            Ok(Some(match header_key {
                Some(key_id) => Identity::New {
                    key_id,
                    secret_sha256: presented,
                },
                None => Identity::Stranger {
                    secret_sha256: presented,
                },
            }))
        }
    }
}

/// Issue a key: `pek_` + 32 random hex digits. The key is returned once and only its hash kept.
pub async fn issue_key(
    pool: &SqlitePool,
    label: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<(i64, String)> {
    let key = format!("pek_{}", random_hex(16));
    let id = sqlx::query(
        "INSERT INTO enrollment_keys (key_sha256, key_prefix, label, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(sha256_hex(key.as_bytes()))
    .bind(&key[..8])
    .bind(label)
    .bind(ts(now))
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok((id, key))
}

/// The label of the reserved row `which` names by its id — `None` for a real key.
pub async fn reserved_row(pool: &SqlitePool, which: &str) -> sqlx::Result<Option<String>> {
    let Ok(id) = which.trim().parse::<i64>() else {
        return Ok(None);
    };
    sqlx::query_scalar("SELECT label FROM enrollment_keys WHERE id = ? AND key_sha256 IN (?, ?)")
        .bind(id)
        .bind(RESERVED_LIST)
        .bind(RESERVED_HAND)
        .fetch_optional(pool)
        .await
}

/// Revoke by id (`"7"`) or by the key itself. `false` — no such live key (a reserved row is
/// none: revoking it would cut off every installation admitted that way).
pub async fn revoke_key(pool: &SqlitePool, which: &str, now: DateTime<Utc>) -> sqlx::Result<bool> {
    if reserved_row(pool, which).await?.is_some() {
        return Ok(false);
    }
    let n = match which.parse::<i64>() {
        Ok(id) => {
            sqlx::query(
                "UPDATE enrollment_keys SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
            )
            .bind(ts(now))
            .bind(id)
            .execute(pool)
            .await?
        }
        Err(_) => sqlx::query(
            "UPDATE enrollment_keys SET revoked_at = ? WHERE key_sha256 = ? AND revoked_at IS NULL",
        )
        .bind(ts(now))
        .bind(sha256_hex(which.trim().as_bytes()))
        .execute(pool)
        .await?,
    };
    Ok(n.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_bearer() {
        assert!(valid_install_id("0123abcdef"));
        assert!(!valid_install_id("../x") && !valid_install_id("") && !valid_install_id("a b"));
        assert_eq!(bearer(Some("Bearer abc")), Some("abc"));
        assert_eq!(bearer(Some("Basic abc")), None);
        assert_eq!(bearer(Some("Bearer ")), None);
    }
}
