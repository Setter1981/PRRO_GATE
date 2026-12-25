//! Repository for `cash_rounding_settings` (MAIN database, `migrations/059`): how a register's cash
//! console rounds a cash receipt — by which of the National Bank's two rules (resolution № 25 of
//! 2018-03-15 as amended by № 115 of 2025-09-08), or not at all.
//!
//! Read by [`get`] — the cash console of the admin UI (a pool read before the ingress is called)
//! and the register's settings page; the default ([`CashRoundingMode::DEFAULT`]) when the register
//! has no row. Written by [`upsert`] only, inside the caller's `BEGIN IMMEDIATE` transaction
//! (`admin_w4_z0::set_cash_rounding_by`, with its audit row).
//!
//! The ingress never reads it: a cash-register program states the rounding of its own receipts.

use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// How the console rounds a cash receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CashRoundingMode {
    /// To 10 kopecks (point 4: no coins under 10 kopecks in the till).
    Ten,
    /// To a whole or a half hryvnia, by the table (point 4-1: no 10-kopeck coins either).
    Fifty,
    /// Not rounded (the till has small coins).
    None,
}

impl CashRoundingMode {
    /// No row: to 10 kopecks — existing registers included.
    pub const DEFAULT: CashRoundingMode = CashRoundingMode::Ten;

    pub const ALL: [CashRoundingMode; 3] = [
        CashRoundingMode::Ten,
        CashRoundingMode::Fifty,
        CashRoundingMode::None,
    ];

    /// The stored value (`cash_rounding_settings.mode`).
    pub fn as_db_str(self) -> &'static str {
        match self {
            CashRoundingMode::Ten => "TEN",
            CashRoundingMode::Fifty => "FIFTY",
            CashRoundingMode::None => "NONE",
        }
    }

    /// A stored value; `None` for anything else (the table's CHECK admits only these three).
    pub fn from_db_str(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_db_str() == s)
    }

    /// The command line's spelling (`prro admin set-cash-rounding --mode ten|fifty|none`) and the
    /// audit row's.
    pub fn as_cli_str(self) -> &'static str {
        match self {
            CashRoundingMode::Ten => "ten",
            CashRoundingMode::Fifty => "fifty",
            CashRoundingMode::None => "none",
        }
    }

    /// `ten` / `fifty` / `none` (surrounding spaces and letter case ignored); `None` for anything
    /// else.
    pub fn from_cli_str(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|m| m.as_cli_str() == s)
    }
}

/// The register's stored mode, if one was ever set (`None` — no row: the default applies).
pub async fn get_stored(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<CashRoundingMode>> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT mode FROM cash_rounding_settings WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    row.map(|m| {
        CashRoundingMode::from_db_str(&m)
            .ok_or_else(|| sqlx::Error::Decode(format!("cash_rounding_settings.mode {m:?}").into()))
    })
    .transpose()
}

/// The register's mode in force: the stored one, or [`CashRoundingMode::DEFAULT`] when it has no
/// row.
pub async fn get(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<CashRoundingMode> {
    Ok(get_stored(pool, fiscal_number)
        .await?
        .unwrap_or(CashRoundingMode::DEFAULT))
}

/// Write the register's mode (one statement, in the caller's write transaction). The caller
/// checked the register exists (the foreign key refuses an unknown one anyway).
pub async fn upsert(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    mode: CashRoundingMode,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO cash_rounding_settings (fiscal_number, mode, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET mode = excluded.mode, \
         updated_at = excluded.updated_at",
    )
    .bind(fiscal_number)
    .bind(mode.as_db_str())
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_to_ten_kopecks() {
        assert_eq!(CashRoundingMode::DEFAULT, CashRoundingMode::Ten);
    }

    #[test]
    fn stored_and_command_line_spellings_round_trip_and_nothing_else_parses() {
        for (mode, db, cli) in [
            (CashRoundingMode::Ten, "TEN", "ten"),
            (CashRoundingMode::Fifty, "FIFTY", "fifty"),
            (CashRoundingMode::None, "NONE", "none"),
        ] {
            assert_eq!((mode.as_db_str(), mode.as_cli_str()), (db, cli));
            assert_eq!(CashRoundingMode::from_db_str(db), Some(mode));
            assert_eq!(CashRoundingMode::from_cli_str(cli), Some(mode));
            assert_eq!(
                CashRoundingMode::from_cli_str(&format!(" {db} ")),
                Some(mode)
            );
        }
        for bad in ["", "10", "50", "table", "off"] {
            assert_eq!(CashRoundingMode::from_cli_str(bad), None, "{bad:?}");
        }
        for bad in ["ten", "", "Ten", "50"] {
            assert_eq!(CashRoundingMode::from_db_str(bad), None, "{bad:?}");
        }
    }
}
