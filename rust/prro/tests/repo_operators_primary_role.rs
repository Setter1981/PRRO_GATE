//! `operators` repository after migration 022: the first operator of a register is its
//! primary and senior cashier, later ones are additional; the same cashier twice is the only
//! duplicate.

use prro::db::open_secure_pool;
use prro::db::repositories::operators::{
    self as repo, NewOperator, OperatorRole, OperatorsRepoError,
};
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

/// `(operator_id, is_primary, role)` of every row, in insertion order.
async fn shape(pool: &SqlitePool) -> Vec<(String, bool, OperatorRole)> {
    repo::list_all(pool)
        .await
        .expect("list_all")
        .into_iter()
        .map(|r| (r.operator_id, r.is_primary, r.role))
        .collect()
}

#[tokio::test]
async fn the_first_operator_is_primary_and_senior_the_next_are_additional() {
    let (_dir, pool) = fresh_secure_pool().await;

    repo::insert(&pool, &sample("OP-A", FN))
        .await
        .expect("first");
    repo::insert(&pool, &sample("OP-B", FN))
        .await
        .expect("second — an additional operator, refused before migration 022");
    repo::insert_with_role(&pool, &sample("OP-C", FN), OperatorRole::Senior)
        .await
        .expect("third, as a senior cashier");

    assert_eq!(
        shape(&pool).await,
        vec![
            ("OP-A".to_string(), true, OperatorRole::Senior),
            ("OP-B".to_string(), false, OperatorRole::Cashier),
            ("OP-C".to_string(), false, OperatorRole::Senior),
        ]
    );
}

/// The first operator is senior whatever role the caller asked for: the primary is the
/// one who signs unattended closes.
#[tokio::test]
async fn the_first_operator_is_senior_even_when_cashier_was_asked_for() {
    let (_dir, pool) = fresh_secure_pool().await;
    repo::insert_with_role(&pool, &sample("OP-A", FN), OperatorRole::Cashier)
        .await
        .expect("first");
    assert_eq!(
        shape(&pool).await,
        vec![("OP-A".to_string(), true, OperatorRole::Senior)]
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
            ("OP-A".to_string(), true, OperatorRole::Senior),
            ("OP-A".to_string(), true, OperatorRole::Senior),
            ("OP-B".to_string(), false, OperatorRole::Cashier),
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
    assert_eq!(primary.role, OperatorRole::Senior);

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
        .map(|r| (r.operator_id, r.is_primary, r.role))
        .collect();
    assert_eq!(
        active,
        vec![
            ("OP-B".to_string(), true, OperatorRole::Senior),
            ("OP-A".to_string(), false, OperatorRole::Cashier),
        ]
    );
}

#[test]
fn the_role_vocabulary_round_trips() {
    for role in [OperatorRole::Cashier, OperatorRole::Senior] {
        assert_eq!(OperatorRole::from_sql_str(role.as_str()), Some(role));
    }
    assert_eq!(OperatorRole::Cashier.as_str(), "CASHIER");
    assert_eq!(OperatorRole::Senior.as_str(), "SENIOR");
    for bad in ["", "cashier", "senior", "ADMIN"] {
        assert_eq!(OperatorRole::from_sql_str(bad), None, "{bad:?}");
    }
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
