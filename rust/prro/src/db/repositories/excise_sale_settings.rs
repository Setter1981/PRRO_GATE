//! Repository for `excise_sale_settings` (MAIN database, `migrations/054`): a register's "sale of
//! excisable goods is allowed" setting (operator decision 2026-12-16). The operator turns it on when
//! the register's fiscal number is entered in a licence to sell excisable goods (the Unified
//! register of licensees, Law № 3817-IX art. 34), or when the shop sells only excisable goods that
//! need no licence (wine without added spirit); without it a SALE with a line in an excise tax
//! group is refused at the ingress.
//!
//! Read by [`get`] — the ingress conversion's excise guard (`runtime::ingress::convert`, a pool
//! read before the inbox insert) and the admin settings page; [`DEFAULT_ALLOWED`] (not allowed)
//! when the register has no row. Written by [`upsert`] only, inside the caller's `BEGIN IMMEDIATE`
//! transaction (`admin_w4_z0::set_excise_sale_by`, with its audit row).

use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// No row: the register may NOT sell excisable goods (operator decision 2026-12-16) — existing
/// registers included.
pub const DEFAULT_ALLOWED: bool = false;

/// The command line's spelling of the setting (`prro admin set-excise-sale --allowed yes|no`):
/// `yes` / `no`, surrounding spaces and letter case ignored; `None` for anything else.
pub fn from_cli_str(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// The command line's spelling of a value (`yes` / `no`).
pub fn as_cli_str(allowed: bool) -> &'static str {
    if allowed {
        "yes"
    } else {
        "no"
    }
}

/// The register's stored setting, if one was ever set (`None` — no row: the default applies).
pub async fn get_stored(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Option<bool>> {
    let row: Option<i64> =
        sqlx::query_scalar("SELECT allowed FROM excise_sale_settings WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    row.map(|v| match v {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(sqlx::Error::Decode(
            format!("excise_sale_settings.allowed {other}").into(),
        )),
    })
    .transpose()
}

/// The register's setting in force: the stored one, or [`DEFAULT_ALLOWED`] when it has no row.
pub async fn get(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    Ok(get_stored(pool, fiscal_number)
        .await?
        .unwrap_or(DEFAULT_ALLOWED))
}

/// Write the register's setting (one statement, in the caller's write transaction). The caller
/// checked the register exists (the foreign key refuses an unknown one anyway).
pub async fn upsert(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    allowed: bool,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO excise_sale_settings (fiscal_number, allowed, updated_at) \
         VALUES (?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET allowed = excluded.allowed, \
         updated_at = excluded.updated_at",
    )
    .bind(fiscal_number)
    .bind(i64::from(allowed))
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_not_allowed() {
        assert!(!DEFAULT_ALLOWED);
    }

    #[test]
    fn the_command_line_spelling_round_trips_and_nothing_else_parses() {
        for v in [true, false] {
            assert_eq!(from_cli_str(as_cli_str(v)), Some(v));
        }
        assert_eq!(from_cli_str(" Yes "), Some(true));
        assert_eq!(from_cli_str("NO"), Some(false));
        for bad in ["", "y", "n", "true", "false", "1", "0", "так", "ні"] {
            assert_eq!(from_cli_str(bad), None, "{bad:?}");
        }
    }
}
