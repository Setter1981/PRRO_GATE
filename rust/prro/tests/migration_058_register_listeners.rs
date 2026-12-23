//! Migration 058 — `register_listeners`: the listeners made on the settings page. Pinned on an
//! UPGRADE of a database migrated up to 057 that already holds a register: it has no row (its
//! listener stays the config file's), and the table refuses what no listener may be. The reverse
//! script is round-tripped with every other one in `migrations_undo.rs`.

use std::str::FromStr;

use prro::db::repositories::register_listeners::{self, RegisterListener, KIND_REST_HTTP};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000058";
const OTHER: &str = "4000000059";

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

async fn insert(
    pool: &SqlitePool,
    fiscal_number: &str,
    kind: &str,
    addr: &str,
    port: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO register_listeners (fiscal_number, kind, listen_addr, port, updated_at) \
         VALUES (?, ?, ?, ?, '2026-12-23T00:00:00Z')",
    )
    .bind(fiscal_number)
    .bind(kind)
    .bind(addr)
    .bind(port)
    .execute(pool)
    .await
    .map(|_| ())
}

fn row(fiscal_number: &str, port: u16) -> RegisterListener {
    RegisterListener {
        fiscal_number: fiscal_number.into(),
        kind: KIND_REST_HTTP.into(),
        listen_addr: "127.0.0.1".into(),
        port,
    }
}

async fn upsert(pool: &SqlitePool, r: RegisterListener) -> anyhow::Result<()> {
    prro::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            register_listeners::upsert(tx, &r, "2026-12-23T00:00:00Z").await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

#[tokio::test]
async fn upgrade_from_057_adds_an_empty_table_that_refuses_what_no_listener_may_be() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let old = raw_pool(&path).await;
    migrate_up_to(&old, 57).await;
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

    // The gateway opens it: 058 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    assert_eq!(register_listeners::list_all(&pool).await.unwrap(), vec![]);

    for (what, r) in [
        (
            "a port below 1024",
            insert(&pool, FN, "rest_http", "127.0.0.1", 1023).await,
        ),
        (
            "a port above 65535",
            insert(&pool, FN, "rest_http", "127.0.0.1", 65536).await,
        ),
        ("no kind", insert(&pool, FN, "", "127.0.0.1", 20000).await),
        (
            "no address",
            insert(&pool, FN, "rest_http", "", 20000).await,
        ),
        (
            "a register the gateway does not have",
            insert(&pool, "4999999999", "rest_http", "127.0.0.1", 20000).await,
        ),
    ] {
        assert!(r.is_err(), "{what}");
    }
    for port in [1024, 65535] {
        insert(&pool, FN, "rest_http", "127.0.0.1", port)
            .await
            .unwrap();
        sqlx::query("DELETE FROM register_listeners")
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_register_has_one_listener_a_port_one_register_and_the_row_goes_with_its_register() {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    for fiscal_number in [OTHER, FN] {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(fiscal_number)
        .execute(&pool)
        .await
        .unwrap();
    }
    upsert(&pool, row(OTHER, 20001)).await.unwrap();
    upsert(&pool, row(FN, 20002)).await.unwrap();
    // Written again: the one row is changed.
    upsert(&pool, row(FN, 20003)).await.unwrap();
    let both = vec![row(FN, 20003), row(OTHER, 20001)];
    assert_eq!(register_listeners::list_all(&pool).await.unwrap(), both);
    // Another register's port: refused, nothing changed.
    upsert(&pool, row(FN, 20001)).await.unwrap_err();
    assert_eq!(register_listeners::list_all(&pool).await.unwrap(), both);

    // The row does not keep its register from being deleted, and goes with it.
    sqlx::query("DELETE FROM fiscal_number_config WHERE fiscal_number = ?")
        .bind(OTHER)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        register_listeners::list_all(&pool).await.unwrap(),
        vec![row(FN, 20003)]
    );
}
