//! Migration 052 — `cash_carry_settings` + `shifts.opening_cash_mode` (operator decision
//! 2026-12-14). Pinned on an UPGRADE of a database migrated up to 050 that already holds shifts:
//! every existing shift row (opened when the carry was the only behaviour) reads CARRY, the
//! register has no setting row (the default, RESET, applies), and the two CHECKs refuse anything
//! but CARRY / RESET.

use std::str::FromStr;

use prro::db::repositories::cash_carry_settings::{self, CashCarryMode};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000052";

async fn raw_pool(path: &std::path::Path) -> SqlitePool {
    let opts = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap()
}

/// The real migration set up to and including `last`.
async fn migrate_up_to(pool: &SqlitePool, last: i64) {
    let mut m = sqlx::migrate::Migrator::new(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations"
    )))
    .await
    .unwrap();
    m.migrations = std::borrow::Cow::Owned(
        m.migrations
            .iter()
            .filter(|x| x.version <= last)
            .cloned()
            .collect(),
    );
    m.run(pool).await.unwrap();
}

async fn insert_shift(pool: &SqlitePool, id: u8, state: &str, kop: i64) {
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
            opened_by_cashier_id) VALUES (?, ?, ?, 'ONLINE', ?, 'cashier-1')",
    )
    .bind(vec![id; 16])
    .bind(FN)
    .bind(state)
    .bind(kop)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn upgrade_from_050_reads_existing_shifts_as_carry_and_the_register_as_reset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");

    let old = raw_pool(&path).await;
    migrate_up_to(&old, 50).await;
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&old)
    .await
    .unwrap();
    insert_shift(&old, 1, "CLOSED", 15_000).await;
    insert_shift(&old, 2, "OPENED", 15_000).await;
    old.close().await;

    // The gateway opens it: 052 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    let modes: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT state, cash_balance_kop, opening_cash_mode FROM shifts ORDER BY rowid",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        modes,
        vec![
            ("CLOSED".to_string(), 15_000, "CARRY".to_string()),
            ("OPENED".to_string(), 15_000, "CARRY".to_string()),
        ],
        "a shift that exists before 052 was opened under the carry"
    );
    assert_eq!(
        cash_carry_settings::get_stored(&pool, FN).await.unwrap(),
        None
    );
    assert_eq!(
        cash_carry_settings::get(&pool, FN).await.unwrap(),
        CashCarryMode::Reset,
        "no row: the default"
    );

    // The CHECKs: only CARRY / RESET, in both places.
    for (mode, ok) in [
        ("CARRY", true),
        ("RESET", true),
        ("carry", false),
        ("KEEP", false),
    ] {
        let r = sqlx::query(
            "INSERT OR REPLACE INTO cash_carry_settings (fiscal_number, mode, updated_at) \
             VALUES (?, ?, '2026-12-14T00:00:00Z')",
        )
        .bind(FN)
        .bind(mode)
        .execute(&pool)
        .await;
        assert_eq!(r.is_ok(), ok, "cash_carry_settings.mode {mode}: {r:?}");
    }
    let r = sqlx::query("UPDATE shifts SET opening_cash_mode = 'KEEP'")
        .execute(&pool)
        .await;
    assert!(r.is_err(), "shifts.opening_cash_mode KEEP: {r:?}");
    // An unknown register has no setting row.
    let r = sqlx::query(
        "INSERT INTO cash_carry_settings (fiscal_number, mode, updated_at) \
         VALUES ('4999999999', 'RESET', '2026-12-14T00:00:00Z')",
    )
    .execute(&pool)
    .await;
    assert!(r.is_err(), "the foreign key: {r:?}");
}
