//! Migration 061 — `ingress_caller_settings` and `caller_keys`: who may call a register's listener.
//! Pinned on an UPGRADE of a database migrated up to 060 that already holds a register: it has no
//! row, so it is called as before, and the tables refuse what no setting and no key may be. The
//! reverse script is round-tripped with every other one in `migrations_undo.rs`.

use std::str::FromStr;

use prro::db::repositories::ingress_callers::{self, CallerSettings};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000061";
const OTHER: &str = "4000000062";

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

async fn insert_key(pool: &SqlitePool, fiscal_number: &str, id: &str, hash: &str) -> bool {
    sqlx::query(
        "INSERT INTO caller_keys (fiscal_number, key_id, label, key_sha256, created_at) \
         VALUES (?, ?, 'till', ?, '2026-12-31T00:00:00Z')",
    )
    .bind(fiscal_number)
    .bind(id)
    .bind(hash)
    .execute(pool)
    .await
    .is_ok()
}

async fn insert_settings(pool: &SqlitePool, network: i64, key: i64, origins: &str) -> bool {
    sqlx::query(
        "INSERT INTO ingress_caller_settings \
         (fiscal_number, accept_network, key_required, allowed_origins, updated_at) \
         VALUES (?, ?, ?, ?, '2026-12-31T00:00:00Z')",
    )
    .bind(FN)
    .bind(network)
    .bind(key)
    .bind(origins)
    .execute(pool)
    .await
    .is_ok()
}

#[tokio::test]
async fn upgrade_from_060_leaves_a_register_as_it_was_and_the_tables_refuse_nonsense() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let old = raw_pool(&path).await;
    migrate_up_to(&old, 60).await;
    for fiscal_number in [FN, OTHER] {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(fiscal_number)
        .execute(&old)
        .await
        .unwrap();
    }
    old.close().await;

    // The gateway opens it: 061 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    let settings = ingress_callers::settings(&pool, FN).await.unwrap();
    assert_eq!(settings, CallerSettings::default());
    assert!(!settings.asks_for_a_key());
    assert!(ingress_callers::network_registers(&pool)
        .await
        .unwrap()
        .is_empty());
    assert!(ingress_callers::list_keys(&pool, FN)
        .await
        .unwrap()
        .is_empty());

    for (network, key, origins) in [(2, 0, "[]"), (0, -1, "[]"), (0, 0, "{}"), (0, 0, "[")] {
        assert!(!insert_settings(&pool, network, key, origins).await);
    }
    assert!(insert_settings(&pool, 1, 0, "[\"https://shop.example\"]").await);
    let settings = ingress_callers::settings(&pool, FN).await.unwrap();
    assert!(settings.asks_for_a_key(), "on the network always");
    assert_eq!(settings.allowed_origins, ["https://shop.example"]);
    // HTTPS is off until somebody turns it on.
    assert!(!settings.tls);
    for (tls, taken) in [(2, false), (-1, false), (1, true)] {
        let set = sqlx::query("UPDATE ingress_caller_settings SET tls = ?")
            .bind(tls)
            .execute(&pool)
            .await;
        assert_eq!(set.is_ok(), taken, "{tls}");
    }
    let over_https = ingress_callers::tls_registers(&pool).await.unwrap();
    assert!(over_https.contains(FN) && over_https.len() == 1);
    let settings = ingress_callers::settings(&pool, FN).await.unwrap();
    assert!(settings.tls && settings.asks_for_a_key(), "HTTPS is no key");

    let hash = "0a".repeat(32);
    for wrong in ["", "0a", &"0A".repeat(32), &"0g".repeat(32)] {
        assert!(!insert_key(&pool, FN, "k1", wrong).await, "{wrong:?}");
    }
    assert!(!insert_key(&pool, "4999999999", "k1", &hash).await);
    assert!(insert_key(&pool, FN, "k1", &hash).await);
    assert!(
        !insert_key(&pool, OTHER, "k1", &hash).await,
        "one key, one register"
    );
    assert!(!insert_key(&pool, FN, "k1", &"0b".repeat(32)).await);
    // An id is the register's own.
    assert!(insert_key(&pool, OTHER, "k1", &"0c".repeat(32)).await);
    assert_eq!(
        ingress_callers::live_key_hashes(&pool, FN).await.unwrap(),
        [hash]
    );

    // The rows do not keep their register from being deleted, and go with it.
    sqlx::query("DELETE FROM fiscal_number_config WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
    let left: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM ingress_caller_settings), (SELECT COUNT(*) FROM caller_keys)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, (0, 1));
}
