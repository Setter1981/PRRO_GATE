//! Repository for `excise_sale_settings` (MAIN database, `migrations/054`): a register's two
//! settings for excisable goods (operator decisions 2026-12-16):
//!
//! - "sale of excisable goods is allowed" — turned on when the register's fiscal number is entered
//!   in a licence to sell excisable goods (the Unified register of licensees, Law № 3817-IX
//!   art. 34), or when the shop sells only excisable goods that need no licence (wine without
//!   added spirit); without it a SALE with a line in an excise tax group is refused at the ingress;
//! - "sale by whole bottles only" — the strict check of excise stamps (a whole quantity, one stamp
//!   per unit, no stamp twice in a receipt); off where alcohol is poured by the portion.
//!
//! Read by [`get`] — the ingress conversion's excise guard (`runtime::ingress::convert`, a pool
//! read before the inbox insert) and the admin settings page; [`ExciseSaleSettings::DEFAULT`] when
//! the register has no row. Written by [`upsert`] only, inside the caller's `BEGIN IMMEDIATE`
//! transaction (`admin_w4_z0::set_excise_sale_by`, with its audit row).

use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// A register's two settings for excisable goods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExciseSaleSettings {
    /// "Sale of excisable goods is allowed".
    pub allowed: bool,
    /// "Sale by whole bottles only" — the strict check of excise stamps.
    pub whole_units_only: bool,
}

impl ExciseSaleSettings {
    /// No row: NOT allowed, and stamps not counted (operator decisions 2026-12-16) — existing
    /// registers included.
    pub const DEFAULT: ExciseSaleSettings = ExciseSaleSettings {
        allowed: false,
        whole_units_only: false,
    };
}

/// The command line's spelling of a setting (`prro admin set-excise-sale --allowed yes|no
/// --whole-bottles yes|no`): `yes` / `no`, surrounding spaces and letter case ignored; `None` for
/// anything else.
pub fn from_cli_str(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// The command line's spelling of a value (`yes` / `no`).
pub fn as_cli_str(on: bool) -> &'static str {
    if on {
        "yes"
    } else {
        "no"
    }
}

fn flag(column: &str, v: i64) -> sqlx::Result<bool> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(sqlx::Error::Decode(
            format!("excise_sale_settings.{column} {other}").into(),
        )),
    }
}

/// The register's stored settings, if they were ever set (`None` — no row: the defaults apply).
pub async fn get_stored(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<ExciseSaleSettings>> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT allowed, whole_units_only FROM excise_sale_settings WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    row.map(|(allowed, whole)| {
        Ok(ExciseSaleSettings {
            allowed: flag("allowed", allowed)?,
            whole_units_only: flag("whole_units_only", whole)?,
        })
    })
    .transpose()
}

/// The register's settings in force: the stored ones, or [`ExciseSaleSettings::DEFAULT`] when it
/// has no row.
pub async fn get(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<ExciseSaleSettings> {
    Ok(get_stored(pool, fiscal_number)
        .await?
        .unwrap_or(ExciseSaleSettings::DEFAULT))
}

/// Write the register's settings (one statement, in the caller's write transaction). The caller
/// checked the register exists (the foreign key refuses an unknown one anyway).
pub async fn upsert(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    settings: ExciseSaleSettings,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO excise_sale_settings (fiscal_number, allowed, whole_units_only, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET allowed = excluded.allowed, \
         whole_units_only = excluded.whole_units_only, updated_at = excluded.updated_at",
    )
    .bind(fiscal_number)
    .bind(i64::from(settings.allowed))
    .bind(i64::from(settings.whole_units_only))
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
