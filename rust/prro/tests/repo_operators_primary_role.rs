//! `operators` repository after migration 022: the first operator of a register is its
//! primary, later ones are additional; the same cashier twice is the only duplicate.

use prro::db::open_secure_pool;
use prro::db::repositories::operators::{self as repo, NewOperator, OperatorsRepoError};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

async fn fresh_secure_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open_secure_pool");
    (dir, pool)
}

fn sample(operator_id: &str, fn_id: &str) -> NewOperator {
    NewOperator {
        operator_id: operator_id.to_string(),
        fiscal_number: fn_id.to_string(),
        name: "Test Cashier".to_string(),
        key_path: format!("/var/keys/{operator_id}.dat"),
        key_pass_enc: vec![0xCA, 0xFE, 0xBA, 0xBE],
    }
}

/// `(fiscal_number, operator_id, is_primary)` of every row, in insertion order.
async fn shape(pool: &SqlitePool) -> Vec<(String, String, bool)> {
    repo::list_all(pool)
        .await
        .expect("list_all")
        .into_iter()
        .map(|r| (r.fiscal_number, r.operator_id, r.is_primary))
        .collect()
}

fn row(fn_id: &str, op: &str, primary: bool) -> (String, String, bool) {
    (fn_id.to_string(), op.to_string(), primary)
}

#[tokio::test]
async fn the_first_operator_is_the_primary_the_next_are_additional() {
    let (_dir, pool) = fresh_secure_pool().await;

    repo::insert(&pool, &sample("OP-A", FN))
        .await
        .expect("first");
    repo::insert(&pool, &sample("OP-B", FN))
        .await
        .expect("second — an additional operator, refused before migration 022");
    repo::insert(&pool, &sample("OP-C", FN))
        .await
        .expect("third");

    assert_eq!(
        shape(&pool).await,
        vec![
            row(FN, "OP-A", true),
            row(FN, "OP-B", false),
            row(FN, "OP-C", false),
        ]
    );
}

#[tokio::test]
async fn each_register_gets_its_own_primary() {
    let (_dir, pool) = fresh_secure_pool().await;
    repo::insert(&pool, &sample("OP-A", FN)).await.unwrap();
    repo::insert(&pool, &sample("OP-A", "4000000002"))
        .await
        .expect("the same cashier on another register");
    repo::insert(&pool, &sample("OP-B", "4000000002"))
        .await
        .unwrap();
    assert_eq!(
        shape(&pool).await,
        vec![
            row(FN, "OP-A", true),
            row("4000000002", "OP-A", true),
            row("4000000002", "OP-B", false),
        ]
    );
}

#[tokio::test]
async fn the_same_cashier_twice_on_one_register_is_a_typed_conflict() {
    let (_dir, pool) = fresh_secure_pool().await;
    repo::insert(&pool, &sample("OP-A", FN))
        .await
        .expect("first");
    repo::insert(&pool, &sample("OP-B", FN))
        .await
        .expect("second");

    for dup in ["OP-A", "OP-B"] {
        let err = repo::insert(&pool, &sample(dup, FN))
            .await
            .expect_err("the same cashier again");
        match err {
            OperatorsRepoError::DuplicateActive(fn_id) => assert_eq!(fn_id, FN),
            other => panic!("{dup}: expected DuplicateActive, got: {other:?}"),
        }
    }
    assert_eq!(
        shape(&pool).await.len(),
        2,
        "a refused insert writes nothing"
    );
}

#[tokio::test]
async fn find_by_fiscal_number_returns_the_primary() {
    let (_dir, pool) = fresh_secure_pool().await;
    repo::insert(&pool, &sample("OP-A", FN)).await.unwrap();
    repo::insert(&pool, &sample("OP-B", FN)).await.unwrap();
    repo::insert(&pool, &sample("OP-C", FN)).await.unwrap();

    let primary = repo::find_by_fiscal_number(&pool, FN)
        .await
        .unwrap()
        .expect("the register has a primary");
    assert_eq!(primary.operator_id, "OP-A");
    assert!(primary.is_primary);

    assert!(repo::find_by_fiscal_number(&pool, "4000000009")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn find_active_operator_is_per_cashier_and_per_register() {
    let (_dir, pool) = fresh_secure_pool().await;
    repo::insert(&pool, &sample("OP-A", FN)).await.unwrap();
    repo::insert(&pool, &sample("OP-B", FN)).await.unwrap();

    let b = repo::find_active_operator(&pool, FN, "OP-B")
        .await
        .unwrap()
        .expect("OP-B is active on the register");
    assert_eq!(b.operator_id, "OP-B");
    assert!(!b.is_primary);
    assert_eq!(b.key_path, "/var/keys/OP-B.dat");

    assert!(repo::find_active_operator(&pool, FN, "OP-Z")
        .await
        .unwrap()
        .is_none());
    assert!(repo::find_active_operator(&pool, "4000000002", "OP-B")
        .await
        .unwrap()
        .is_none());

    // An inactive row is not "active".
    sqlx::query("UPDATE operators SET is_active = 0 WHERE operator_id = 'OP-B'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(repo::find_active_operator(&pool, FN, "OP-B")
        .await
        .unwrap()
        .is_none());
}

/// A deactivated cashier can be registered again, and a register whose primary was
/// deactivated gets a new primary from the next insert.
#[tokio::test]
async fn deactivated_rows_do_not_block_re_registration() {
    let (_dir, pool) = fresh_secure_pool().await;
    repo::insert(&pool, &sample("OP-A", FN)).await.unwrap();
    sqlx::query("UPDATE operators SET is_active = 0")
        .execute(&pool)
        .await
        .unwrap();

    repo::insert(&pool, &sample("OP-B", FN))
        .await
        .expect("no active operator left: OP-B becomes the primary");
    repo::insert(&pool, &sample("OP-A", FN))
        .await
        .expect("OP-A again, as an additional operator");

    let active: Vec<_> = repo::list_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.is_active)
        .map(|r| (r.operator_id, r.is_primary))
        .collect();
    assert_eq!(
        active,
        vec![("OP-B".to_string(), true), ("OP-A".to_string(), false)]
    );
}

#[test]
fn debug_output_redacts_the_cashier() {
    let mut op = sample("3456789012", FN);
    // `key_path` is printed as-is; keep the INN out of it so the assertion is about the
    // redacted fields only.
    op.key_path = "/var/keys/cashier.dat".to_string();
    let dbg = format!("{op:?}");
    assert!(!dbg.contains("3456789012"), "the INN is redacted: {dbg}");
    assert!(!dbg.contains("Test Cashier"), "the name is redacted: {dbg}");
}

/// The row read back from the database is redacted the same way — it is the one that ends
/// up in `{:?}` of a registry or an error — and still shows what an operator needs to tell
/// rows apart: the register, the key path, active / primary.
#[tokio::test]
async fn debug_output_of_a_stored_row_redacts_the_cashier_and_keeps_the_rest() {
    let (_dir, pool) = fresh_secure_pool().await;
    let mut op = sample("3456789012", FN);
    op.key_path = "/var/keys/cashier.dat".to_string();
    repo::insert(&pool, &op).await.expect("insert");

    let row = repo::find_by_fiscal_number(&pool, FN)
        .await
        .unwrap()
        .expect("row");
    let dbg = format!("{row:?}");

    assert!(!dbg.contains("3456789012"), "the INN is redacted: {dbg}");
    assert!(!dbg.contains("Test Cashier"), "the name is redacted: {dbg}");
    assert!(
        !dbg.contains("202, 254") && !dbg.contains("CAFE") && !dbg.contains("cafe"),
        "the encoded password is redacted: {dbg}"
    );
    assert!(dbg.starts_with("OperatorRow {"), "{dbg}");
    for shown in [
        "fiscal_number: \"4000000001\"",
        "key_path: \"/var/keys/cashier.dat\"",
        "is_active: true",
        "is_primary: true",
        "operator_id: \"<redacted>\"",
        "name: \"<redacted>\"",
        "key_pass_enc: \"<redacted>\"",
    ] {
        assert!(dbg.contains(shown), "missing {shown:?} in {dbg}");
    }
}
