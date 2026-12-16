//! Migration 054 — `excise_sale_settings` (operator decision 2026-12-16). Pinned on an UPGRADE of a
//! database migrated up to 052 that already holds a register: the register has no row, so the
//! default — sale of excisable goods NOT allowed — applies; the CHECK admits only 0 / 1, and the
//! foreign key refuses an unknown register.

use std::str::FromStr;

use prro::db::repositories::excise_sale_settings;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000054";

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
async fn upgrade_from_052_leaves_an_existing_register_not_allowed_to_sell_excisable_goods() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");

    let old = raw_pool(&path).await;
    migrate_up_to(&old, 52).await;
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&old)
    .await
    .unwrap();
    old.close().await;

    // The gateway opens it: 054 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    assert_eq!(
        excise_sale_settings::get_stored(&pool, FN).await.unwrap(),
        None,
        "an existing register has no row"
    );
    assert!(
        !excise_sale_settings::get(&pool, FN).await.unwrap(),
        "no row: not allowed"
    );

    // The CHECK: only 0 / 1.
    for (allowed, ok) in [(1_i64, true), (0, true), (2, false), (-1, false)] {
        let r = sqlx::query(
            "INSERT OR REPLACE INTO excise_sale_settings (fiscal_number, allowed, updated_at) \
             VALUES (?, ?, '2026-12-16T00:00:00Z')",
        )
        .bind(FN)
        .bind(allowed)
        .execute(&pool)
        .await;
        assert_eq!(
            r.is_ok(),
            ok,
            "excise_sale_settings.allowed {allowed}: {r:?}"
        );
    }
    assert_eq!(
        excise_sale_settings::get_stored(&pool, FN).await.unwrap(),
        Some(false),
        "the last accepted value"
    );
    // An unknown register has no setting row.
    let r = sqlx::query(
        "INSERT INTO excise_sale_settings (fiscal_number, allowed, updated_at) \
         VALUES ('4999999999', 1, '2026-12-16T00:00:00Z')",
    )
    .execute(&pool)
    .await;
    assert!(r.is_err(), "the foreign key: {r:?}");
}
