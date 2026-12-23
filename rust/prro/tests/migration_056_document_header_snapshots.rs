//! Migration 056 — `document_header_snapshots` and `fiscal_documents.header_snapshot_id`,
//! pinned on an UPGRADE of a database migrated up to 055 that already holds documents of a test
//! and a production register (and a register with none):
//!
//! - the backfill writes one snapshot per register that holds documents, from its current
//!   settings, with `"letters":null` (not recorded: the tax table is in the secure database), and
//!   every document points to its register's; a register without documents gets none;
//! - every document's `updated_at` is as it was (the trigger is dropped around the backfill and is
//!   back after it);
//! - deduplication is an economy, not an invariant: two rows of one register with the same
//!   content under two texts are harmless — each document reads its own row;
//! - the way back: the reverse script on this ledger gives back the 055 structure with every
//!   document byte for byte, and the gateway's open applies 056 again (forward again).

use std::collections::BTreeSet;
use std::str::FromStr;

use prro::db::invariant_scan::{documents_without_header_snapshot, scan, Violation};
use prro::db::migrations_undo::{undo_for_target, UndoOutcome, UndoSet};
use prro::db::repositories::document_header_snapshots::{self, DocumentHeader};
use prro::db::tx::with_immediate;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN_TEST: &str = "4000000561";
const FN_PROD: &str = "4000000562";
const FN_EMPTY: &str = "4000000563";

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

/// A document as the ledger stores it (issued, `ACK`), with a set `updated_at`.
async fn plant(pool: &SqlitePool, n: u8, fiscal_number: &str, lnd: i64) {
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            server_fiscal_no, payload_json, payload_sha256_canonical, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'SHIFT_OPEN', 'ACK', 'b', 't', 'ONLINE', '2026-12-20T10:00:00Z', ?, \
            '{}', ?, '2026-12-20 10:00:00', '2026-12-20 10:00:01')",
    )
    .bind(vec![n; 16])
    .bind(vec![n ^ 0xFF; 16])
    .bind(fiscal_number)
    .bind(lnd)
    .bind(format!("SFN-{n}"))
    .bind(vec![0u8; 32])
    .execute(pool)
    .await
    .expect("plant a document");
}

/// Every document row, each as SQLite quotes its columns, by id.
async fn document_rows(pool: &SqlitePool) -> Vec<String> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('fiscal_documents') ORDER BY cid")
            .fetch_all(pool)
            .await
            .unwrap();
    let quoted = columns
        .iter()
        .filter(|c| c.as_str() != "header_snapshot_id")
        .map(|c| format!("quote(\"{c}\")"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    sqlx::query_scalar(&format!(
        "SELECT {quoted} FROM fiscal_documents ORDER BY document_id"
    ))
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn objects(pool: &SqlitePool) -> BTreeSet<String> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT type || ' ' || name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    names.into_iter().collect()
}

async fn columns_of_documents(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info('fiscal_documents') ORDER BY cid")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A database at 055: a test register with the shop's data and a VAT number (two documents), a
/// production register with none of it (one document), a register with no document.
async fn at_055(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("upgrade.db");
    let old = raw_pool(&path).await;
    migrate_up_to(&old, 55).await;
    sqlx::query(
        "INSERT INTO fiscal_number_config (fiscal_number, tax_number, vat_payer_inn, fiscal_mode, \
            org_name, point_name, org_address) \
         VALUES (?, '12345678', '123456789012', 'test', 'ТОВ «ВИГАДАНА \"Лапка\"»', \
            'Кіоск №1', 'м. Умовне, вул. Вигадана, буд. 1')",
    )
    .bind(FN_TEST)
    .execute(&old)
    .await
    .unwrap();
    for fiscal_number in [FN_PROD, FN_EMPTY] {
        sqlx::query(
            "INSERT INTO fiscal_number_config (fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '87654321', 'prod')",
        )
        .bind(fiscal_number)
        .execute(&old)
        .await
        .unwrap();
    }
    plant(&old, 1, FN_TEST, 1).await;
    plant(&old, 2, FN_TEST, 2).await;
    plant(&old, 3, FN_PROD, 1).await;
    old.close().await;
    path
}

fn test_register() -> DocumentHeader {
    DocumentHeader {
        org_name: Some("ТОВ «ВИГАДАНА \"Лапка\"»".into()),
        point_name: Some("Кіоск №1".into()),
        address: Some("м. Умовне, вул. Вигадана, буд. 1".into()),
        vat_number: Some("123456789012".into()),
        tax_number: "12345678".into(),
        test_mode: true,
        letters: None,
    }
}

fn prod_register() -> DocumentHeader {
    DocumentHeader {
        org_name: None,
        point_name: None,
        address: None,
        vat_number: None,
        tax_number: "87654321".into(),
        test_mode: false,
        letters: None,
    }
}

/// `(fiscal_number, header_snapshot_id)` of every document, by id.
async fn pointers(pool: &SqlitePool) -> Vec<(String, Option<i64>)> {
    sqlx::query_as(
        "SELECT fiscal_number, header_snapshot_id FROM fiscal_documents ORDER BY document_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn header_of(pool: &SqlitePool, id: Option<i64>) -> (String, DocumentHeader) {
    let stored = document_header_snapshots::get(pool, id.expect("a header snapshot"))
        .await
        .expect("the header row");
    (stored.fiscal_number, stored.header)
}

/// Every document points to its register's snapshot, read from the settings the register holds.
async fn assert_backfilled(pool: &SqlitePool) {
    let p = pointers(pool).await;
    assert_eq!(p.len(), 3);
    assert_eq!(p[0].1, p[1].1, "one snapshot per register");
    assert_ne!(p[0].1, p[2].1);
    assert_eq!(
        header_of(pool, p[0].1).await,
        (FN_TEST.to_string(), test_register())
    );
    assert_eq!(
        header_of(pool, p[2].1).await,
        (FN_PROD.to_string(), prod_register())
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM document_header_snapshots")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(rows, 2, "none for the register without documents");
    // The backfill records no letters (the tax table is not in this database): `null`.
    let texts: Vec<String> =
        sqlx::query_scalar("SELECT payload_json FROM document_header_snapshots ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    for text in &texts {
        assert!(text.contains("\"letters\":null"), "{text}");
        assert_eq!(
            document_header_snapshots::parse(text).map(|h| h.letters),
            Ok(None),
            "{text}"
        );
    }
    assert_eq!(
        documents_without_header_snapshot(pool).await.unwrap(),
        vec![]
    );
    assert!(
        !scan(pool)
            .await
            .unwrap()
            .iter()
            .any(|v| matches!(v, Violation::HeaderSnapshotNotOfItsRegister { .. })),
        "HS-2 clean"
    );
}

#[tokio::test]
async fn the_backfill_gives_every_document_its_registers_header_and_keeps_updated_at() {
    let dir = tempfile::tempdir().unwrap();
    let path = at_055(&dir).await;
    let pool = prro::db::open_pool(&path).await.expect("056 applies");
    assert_backfilled(&pool).await;
    let updated: Vec<String> =
        sqlx::query_scalar("SELECT updated_at FROM fiscal_documents ORDER BY document_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        updated,
        vec!["2026-12-20 10:00:01"; 3],
        "updated_at untouched"
    );
    // The trigger is back: an update stamps `updated_at`.
    sqlx::query("UPDATE fiscal_documents SET consecutive_holds = 1 WHERE fiscal_number = ?")
        .bind(FN_PROD)
        .execute(&pool)
        .await
        .unwrap();
    let stamped: String =
        sqlx::query_scalar("SELECT updated_at FROM fiscal_documents WHERE fiscal_number = ?")
            .bind(FN_PROD)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(stamped, "2026-12-20 10:00:01", "fd_updated_at fires again");
    pool.close().await;
}

/// Two rows of ONE register with the same content under two texts: each document reads its own
/// row, both are of their register, the checks are clean — deduplication is an economy.
#[tokio::test]
async fn a_second_row_with_the_same_content_is_harmless() {
    let dir = tempfile::tempdir().unwrap();
    let path = at_055(&dir).await;
    let pool = prro::db::open_pool(&path).await.expect("056 applies");
    let backfilled = pointers(&pool).await[0].1.expect("backfilled");
    // The backfilled text, re-spaced and with its keys in another order: the same content.
    let other_text = r#"{ "v": 1, "vat_number": "123456789012", "test_mode": true, "tax_number": "12345678", "point_name": "Кіоск №1", "org_name": "ТОВ «ВИГАДАНА \"Лапка\"»", "letters": null, "address": "м. Умовне, вул. Вигадана, буд. 1" }"#;
    assert_eq!(
        document_header_snapshots::parse(other_text),
        Ok(test_register()),
        "the same content"
    );
    sqlx::query("UPDATE document_header_snapshots SET payload_json = ? WHERE id = ?")
        .bind(other_text)
        .bind(backfilled)
        .execute(&pool)
        .await
        .unwrap();
    // Pinned with no letters recorded: the backfilled row's very content.
    let pinned = with_immediate(&pool, |tx| {
        Box::pin(async move {
            document_header_snapshots::pin_for_new_document_tx(tx, FN_TEST, None)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("the next document's header");
    assert_ne!(pinned, backfilled, "another text, another row");
    let again = with_immediate(&pool, |tx| {
        Box::pin(async move {
            document_header_snapshots::pin_for_new_document_tx(tx, FN_TEST, None)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("the document after it");
    assert_eq!(again, pinned, "the same text, the same row");
    sqlx::query(
        "UPDATE fiscal_documents SET header_snapshot_id = ? WHERE lnd = 2 AND fiscal_number = ?",
    )
    .bind(pinned)
    .bind(FN_TEST)
    .execute(&pool)
    .await
    .unwrap();
    let p = pointers(&pool).await;
    assert_ne!(p[0].1, p[1].1, "two rows of one register");
    assert_eq!(
        header_of(&pool, p[0].1).await,
        header_of(&pool, p[1].1).await
    );
    assert_backfilled_but_two_rows(&pool).await;
    pool.close().await;
}

async fn assert_backfilled_but_two_rows(pool: &SqlitePool) {
    assert_eq!(
        documents_without_header_snapshot(pool).await.unwrap(),
        vec![]
    );
    assert!(
        !scan(pool)
            .await
            .unwrap()
            .iter()
            .any(|v| matches!(v, Violation::HeaderSnapshotNotOfItsRegister { .. })),
        "HS-2 clean"
    );
}

/// The way back on a ledger with documents: the 055 structure and every document byte for byte;
/// then forward again — the gateway's own open applies 056 and backfills again.
#[tokio::test]
async fn reverse_gives_the_055_ledger_back_and_forward_again_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = at_055(&dir).await;
    let old = raw_pool(&path).await;
    let objects_055 = objects(&old).await;
    let columns_055 = columns_of_documents(&old).await;
    let rows_055 = document_rows(&old).await;
    old.close().await;

    let pool = prro::db::open_pool(&path).await.expect("056 applies");
    assert_eq!(
        document_rows(&pool).await,
        rows_055,
        "056 rewrote no old column"
    );
    pool.close().await;

    let set = UndoSet::embedded();
    let target: BTreeSet<i64> = set
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v < 56)
        .collect();
    let newest_first: Vec<i64> = set
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v >= 56)
        .rev()
        .collect();
    let outcome = undo_for_target(&path, &target, &set)
        .await
        .expect("056 reversed");
    assert_eq!(
        outcome,
        UndoOutcome::Reversed {
            versions: newest_first,
            wal_checkpointed: true
        }
    );
    let back = raw_pool(&path).await;
    assert_eq!(objects(&back).await, objects_055, "the 055 objects");
    assert_eq!(columns_of_documents(&back).await, columns_055);
    assert_eq!(
        document_rows(&back).await,
        rows_055,
        "every document, byte for byte"
    );
    back.close().await;

    let pool = prro::db::open_pool(&path).await.expect("forward again");
    assert_backfilled(&pool).await;
    pool.close().await;
}
