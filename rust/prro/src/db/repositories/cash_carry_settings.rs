//! Repository for `cash_carry_settings` (MAIN database, `migrations/052`): a register's cash in the
//! drawer across shifts — carried into the next shift, or reset to 0 at every shift open (like
//! WebCheck; operator decision 2026-12-14).
//!
//! Read by [`get`] — `services::cash_ledger::opening_for_new_shift` (the shift open, online and
//! offline) and the admin settings page; the default ([`CashCarryMode::DEFAULT`]) when the register
//! has no row. Written by [`upsert`] only, inside the caller's `BEGIN IMMEDIATE` transaction
//! (`admin_w4_z0::set_cash_carry_by`, with its audit row).
//!
//! The mode a shift was opened in is recorded on the shift itself (`shifts.opening_cash_mode`, the
//! same migration), so a change here applies from the NEXT shift open and the invariant scan
//! re-derives each shift's opening under its own mode.

use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// What a new shift opens with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CashCarryMode {
    /// The previous closed shift's closing drawer (`shifts.cash_balance_kop`) — the behaviour
    /// before 052 (operator decision 2026-07-10).
    Carry,
    /// 0 — the drawer is the shift's own cash, like WebCheck's `Nal()`; the cashiers record the
    /// morning float with a service deposit.
    Reset,
}

impl CashCarryMode {
    /// No row: reset, like WebCheck (operator decision 2026-12-14) — existing registers included.
    pub const DEFAULT: CashCarryMode = CashCarryMode::Reset;

    /// The stored value (`cash_carry_settings.mode`, `shifts.opening_cash_mode`).
    pub fn as_db_str(self) -> &'static str {
        match self {
            CashCarryMode::Carry => "CARRY",
            CashCarryMode::Reset => "RESET",
        }
    }

    /// A stored value; `None` for anything else (the tables' CHECKs admit only these two).
    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "CARRY" => Some(CashCarryMode::Carry),
            "RESET" => Some(CashCarryMode::Reset),
            _ => None,
        }
    }

    /// The command line's spelling (`prro admin set-cash-carry --mode carry|reset`) and the
    /// audit row's.
    pub fn as_cli_str(self) -> &'static str {
        match self {
            CashCarryMode::Carry => "carry",
            CashCarryMode::Reset => "reset",
        }
    }

    /// `carry` / `reset` (surrounding spaces and letter case ignored); `None` for anything else.
    pub fn from_cli_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "carry" => Some(CashCarryMode::Carry),
            "reset" => Some(CashCarryMode::Reset),
            _ => None,
        }
    }

    /// The opening drawer of a shift opened in this mode, `carried_kop` being the closing drawer
    /// of the register's previous closed shift. ONE rule for the shift open
    /// (`cash_ledger::opening_for_new_shift`) and the scan's re-derivation
    /// (`cash_ledger::reconcile_opening_anchor`).
    pub fn opening_kop(self, carried_kop: i64) -> i64 {
        match self {
            CashCarryMode::Carry => carried_kop,
            CashCarryMode::Reset => carried_kop, // CANARY C1
        }
    }
}

/// The register's stored mode, if one was ever set (`None` — no row: the default applies).
pub async fn get_stored(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<CashCarryMode>> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT mode FROM cash_carry_settings WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    row.map(|m| {
        CashCarryMode::from_db_str(&m)
            .ok_or_else(|| sqlx::Error::Decode(format!("cash_carry_settings.mode {m:?}").into()))
    })
    .transpose()
}

/// The register's mode in force: the stored one, or [`CashCarryMode::DEFAULT`] when it has no row.
pub async fn get(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<CashCarryMode> {
    Ok(get_stored(pool, fiscal_number)
        .await?
        .unwrap_or(CashCarryMode::DEFAULT))
}

/// Write the register's mode (one statement, in the caller's write transaction). The caller
/// checked the register exists (the foreign key refuses an unknown one anyway).
pub async fn upsert(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    mode: CashCarryMode,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO cash_carry_settings (fiscal_number, mode, updated_at) VALUES (?, ?, ?) \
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
    fn the_default_is_reset_like_webcheck() {
        assert_eq!(CashCarryMode::DEFAULT, CashCarryMode::Reset);
    }

    #[test]
    fn stored_and_command_line_spellings_round_trip_and_nothing_else_parses() {
        for m in [CashCarryMode::Carry, CashCarryMode::Reset] {
            assert_eq!(CashCarryMode::from_db_str(m.as_db_str()), Some(m));
            assert_eq!(CashCarryMode::from_cli_str(m.as_cli_str()), Some(m));
        }
        assert_eq!(
            CashCarryMode::from_cli_str(" Carry "),
            Some(CashCarryMode::Carry)
        );
        assert_eq!(
            CashCarryMode::from_cli_str("RESET"),
            Some(CashCarryMode::Reset)
        );
        for bad in ["", "keep", "carry-over", "0", "zero"] {
            assert_eq!(CashCarryMode::from_cli_str(bad), None, "{bad:?}");
        }
        for bad in ["carry", "reset", "", "Carry"] {
            assert_eq!(CashCarryMode::from_db_str(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_opening_is_the_carry_or_zero() {
        assert_eq!(CashCarryMode::Carry.opening_kop(15_000), 15_000);
        assert_eq!(CashCarryMode::Carry.opening_kop(0), 0);
        assert_eq!(CashCarryMode::Reset.opening_kop(15_000), 0);
        assert_eq!(CashCarryMode::Reset.opening_kop(-500), 0);
    }
}
