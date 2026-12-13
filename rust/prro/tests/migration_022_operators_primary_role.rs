//! Secure migration 022 — several active operators per register, one of them primary.
//!
//! Operator rulings 2026-12-05 / 12-06: a register has a primary operator and several
//! additional ones, each with their own key.
//!
//! Pinned here:
//!   - the UPGRADE: a database that held one active operator per register (all 020 allowed)
//!     comes out with that operator as primary; history rows are untouched;
//!   - the new uniqueness rules, and that the old "one active per register" rule is gone;
//!   - the CHECK on the new column;
//!   - that there is NO role column: cashier vs senior cashier is the tax service's fact
//!     (form 5-ПРРО), read from DPS, not typed in locally.

use sqlx::{Row, SqlitePool};

const FN: &str = "4000000001";

async fn fresh_secure_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = prro::db::open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open_secure_pool applies 020..022");
    (dir, pool)
}

/// Raw insert, bypassing the repository, to exercise the schema itself.
async fn raw_insert(
    pool: &SqlitePool,
    operator_id: &str,
    fiscal_number: &str,
    is_active: i64,
    is_primary: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO operators \
            (operator_id, fiscal_number, name, key_path, key_pass_enc, is_active, is_primary) \
         VALUES (?, ?, 'Cashier', '/tmp/k.dat', X'00', ?, ?)",
    )
    .bind(operator_id)
    .bind(fiscal_number)
    .bind(is_active)
    .bind(is_primary)
    .execute(pool)
    .await
    .map(|_| ())
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.is_unique_violation())
}

fn is_check_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.is_check_violation())
}

/// The upgrade path, driven against the migrations' own SQL: 020 on an empty database,
/// rows as a pre-022 gateway would have written them, then 022.
#[tokio::test]
async fn upgrade_makes_the_only_active_operator_the_primary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(dir.path().join("pre022.db"))
                .create_if_missing(true),
        )
        .await
        .expect("raw sqlite");
    sqlx::raw_sql(include_str!("../migrations_secure/020_operators.sql"))
        .execute(&pool)
        .await
        .expect("020 applies");

    // A register with a rotated-out cashier and its current one; a second register.
    for (op, fnum, active) in [
        ("OLD-1", FN, 0_i64),
        ("CUR-1", FN, 1),
        ("CUR-2", "4000000002", 1),
    ] {
        sqlx::query(
            "INSERT INTO operators (operator_id, fiscal_number, name, key_path, key_pass_enc, is_active) \
             VALUES (?, ?, 'Cashier', '/tmp/k.dat', X'00', ?)",
        )
        .bind(op)
        .bind(fnum)
        .bind(active)
        .execute(&pool)
        .await
        .expect("pre-022 row");
    }

    sqlx::raw_sql(include_str!(
        "../migrations_secure/022_operators_primary_role.sql"
    ))
    .execute(&pool)
    .await
    .expect("022 applies on top of live data");

    let rows = sqlx::query(
        "SELECT operator_id, is_active, is_primary FROM operators ORDER BY operator_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let got: Vec<(String, i64, i64)> = rows
        .iter()
        .map(|r| {
            (
                r.get("operator_id"),
                r.get("is_active"),
                r.get("is_primary"),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("CUR-1".to_string(), 1, 1),
            ("CUR-2".to_string(), 1, 1),
            ("OLD-1".to_string(), 0, 0),
        ],
        "active operators become primary; history keeps the default"
    );
}

#[tokio::test]
async fn the_one_active_operator_index_is_replaced_by_two_narrower_ones() {
    let (_dir, pool) = fresh_secure_pool().await;
    let rows = sqlx::query(
        "SELECT name, sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'operators'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let idx: std::collections::HashMap<String, String> = rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("name"),
                r.get::<Option<String>, _>("sql").unwrap_or_default(),
            )
        })
        .collect();

    assert!(
        !idx.contains_key("operators_active_fn_uidx"),
        "the one-active-operator-per-register index is gone"
    );
    let primary = idx
        .get("operators_primary_fn_uidx")
        .expect("operators_primary_fn_uidx exists");
    assert!(primary.contains("UNIQUE"), "{primary}");
    assert!(
        primary.contains("is_active = 1") && primary.contains("is_primary = 1"),
        "partial on active primaries: {primary}"
    );
    let per_op = idx
        .get("operators_active_op_fn_uidx")
        .expect("operators_active_op_fn_uidx exists");
    assert!(per_op.contains("UNIQUE"), "{per_op}");
    assert!(
        per_op.contains("fiscal_number, operator_id") && per_op.contains("is_active = 1"),
        "partial on (register, cashier) of active rows: {per_op}"
    );
    assert!(
        idx.contains_key("operators_fiscal_number_idx"),
        "the lookup index from 020 is kept"
    );
}

#[tokio::test]
async fn several_active_operators_on_one_register_are_accepted() {
    let (_dir, pool) = fresh_secure_pool().await;
    raw_insert(&pool, "OP-A", FN, 1, 1).await.expect("primary");
    raw_insert(&pool, "OP-B", FN, 1, 0)
        .await
        .expect("an additional operator — refused before 022");
    raw_insert(&pool, "OP-C", FN, 1, 0)
        .await
        .expect("and another");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operators WHERE is_active = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn two_active_primaries_on_one_register_are_rejected() {
    let (_dir, pool) = fresh_secure_pool().await;
    raw_insert(&pool, "OP-A", FN, 1, 1)
        .await
        .expect("first primary");
    let err = raw_insert(&pool, "OP-B", FN, 1, 1)
        .await
        .expect_err("a second active primary on the same register");
    assert!(is_unique_violation(&err), "{err}");

    // A primary on ANOTHER register, and an inactive ex-primary on this one, are fine.
    raw_insert(&pool, "OP-B", "4000000002", 1, 1)
        .await
        .expect("another register has its own primary");
    raw_insert(&pool, "OP-OLD", FN, 0, 1)
        .await
        .expect("history rows are unconstrained");
}

#[tokio::test]
async fn the_same_cashier_is_active_at_most_once_per_register() {
    let (_dir, pool) = fresh_secure_pool().await;
    raw_insert(&pool, "OP-A", FN, 1, 1).await.expect("first");
    let err = raw_insert(&pool, "OP-A", FN, 1, 0)
        .await
        .expect_err("the same cashier active twice on one register");
    assert!(is_unique_violation(&err), "{err}");

    raw_insert(&pool, "OP-A", "4000000002", 1, 1)
        .await
        .expect("the same cashier on another register");
    raw_insert(&pool, "OP-A", FN, 0, 0)
        .await
        .expect("an inactive history row of the same cashier");
    raw_insert(&pool, "OP-A", FN, 0, 0)
        .await
        .expect("any number of them");
}

#[tokio::test]
async fn the_primary_flag_is_checked() {
    let (_dir, pool) = fresh_secure_pool().await;
    for bad_flag in [2_i64, -1] {
        let err = raw_insert(&pool, "OP-A", FN, 1, bad_flag)
            .await
            .expect_err("is_primary outside 0/1");
        assert!(is_check_violation(&err), "{bad_flag}: {err}");
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operators")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "nothing slipped in");
}

/// Cashier vs senior cashier is fixed when the register's form 5-ПРРО is filed; DPS reports
/// it per operator. A locally typed role could only disagree with that, so there is none.
#[tokio::test]
async fn there_is_no_local_role_column() {
    let (_dir, pool) = fresh_secure_pool().await;
    let cols: Vec<String> = sqlx::query("PRAGMA table_info(operators)")
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get::<String, _>("name"))
        .collect();
    assert!(
        cols.contains(&"is_primary".to_string()),
        "022 added is_primary: {cols:?}"
    );
    assert!(
        !cols
            .iter()
            .any(|c| c.contains("role") || c.contains("senior")),
        "no local role: {cols:?}"
    );
}

#[tokio::test]
async fn migration_022_is_recorded() {
    let (_dir, pool) = fresh_secure_pool().await;
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    // 043 (`ui_credentials`, admin page PINs) is the next secure migration after 022, then
    // 047 (`operator_next_key`, a cashier's staged next key and the register's next primary).
    assert_eq!(versions, vec![20, 21, 22, 43, 47]);
}
