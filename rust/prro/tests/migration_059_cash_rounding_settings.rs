//! Migration 059 — `cash_rounding_settings`: how a register's cash console rounds. Pinned on an
//! UPGRADE of a database migrated up to 058 that already holds a register: it has no row and rounds
//! to 10 kopecks, and the table refuses any other word and an unknown register. The reverse script
//! is round-tripped with every other one in `migrations_undo.rs`.

use std::str::FromStr;

use prro::db::repositories::cash_rounding_settings::{self, CashRoundingMode};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000059";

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

#[tokio::test]
async fn upgrade_from_058_leaves_the_register_without_a_row_and_rounding_to_ten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let old = raw_pool(&path).await;
    migrate_up_to(&old, 58).await;
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&old)
    .await
    .unwrap();
    old.close().await;

    // The gateway opens it: 059 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    assert_eq!(
        cash_rounding_settings::get_stored(&pool, FN).await.unwrap(),
        None
    );
    assert_eq!(
        cash_rounding_settings::get(&pool, FN).await.unwrap(),
        CashRoundingMode::Ten,
        "no row: the default"
    );

    for (fiscal_number, mode, ok) in [
        (FN, "TEN", true),
        (FN, "FIFTY", true),
        (FN, "NONE", true),
        (FN, "ten", false),
        (FN, "HUNDRED", false),
        ("4999999999", "TEN", false),
    ] {
        let r = sqlx::query(
            "INSERT OR REPLACE INTO cash_rounding_settings (fiscal_number, mode, updated_at) \
             VALUES (?, ?, '2026-12-25T00:00:00Z')",
        )
        .bind(fiscal_number)
        .bind(mode)
        .execute(&pool)
        .await;
        assert_eq!(r.is_ok(), ok, "{fiscal_number} {mode}: {r:?}");
    }
    assert_eq!(
        cash_rounding_settings::get(&pool, FN).await.unwrap(),
        CashRoundingMode::None,
        "the last word the table took"
    );
}
