//! A free offline code is one a document can take (`offline_sessions::usable_codes`): the count and
//! `acquire_code_tx` agree, the drill rows (`dps_code NULL`) are passed over by both, and nobody
//! else in the source tells a free code by itself.

use prro::db::models::ids::DocumentId;
use prro::db::repositories::offline_sessions;
use prro::db::tx::with_immediate;
use prro::db::types::DbDocumentId;

const FN: &str = "4000162280";

async fn fresh_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("open_pool");
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    (dir, pool)
}

async fn insert_dps_codes(pool: &sqlx::SqlitePool, codes: &[&str]) {
    let codes: Vec<String> = codes.iter().map(|s| s.to_string()).collect();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            offline_sessions::insert_dps_codes_tx(tx, FN, &codes)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
}

/// The least a document row needs for a code to be taken by it.
async fn insert_fiscal_doc(pool: &sqlx::SqlitePool, lnd: i64) -> DocumentId {
    let doc_id = DocumentId::new();
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical) \
         VALUES (?, ?, ?, ?, 'SELL', 'PREPARED', 'b', 't', 'OFFLINE', \
            '2026-07-07T00:00:00Z', '{}', ?)",
    )
    .bind(DbDocumentId(doc_id))
    .bind(uuid::Uuid::now_v7().as_bytes().to_vec())
    .bind(FN)
    .bind(lnd)
    .bind(vec![0u8; 32])
    .execute(pool)
    .await
    .unwrap();
    doc_id
}

/// The codes counted as free are the codes documents take: on a pool of both kinds of rows the count
/// goes down by one with every code taken and is 0 exactly when none can be.
#[tokio::test]
async fn the_free_codes_are_the_codes_a_document_can_take() {
    let (_d, pool) = fresh_pool().await;
    prro::admin::seed_offline_codes(&pool, FN, 1, 3, "drill")
        .await
        .expect("seed-codes");
    insert_dps_codes(&pool, &["dps-1", "dps-2"]).await;

    for (lnd, left) in [(1, 2), (2, 1), (3, 0)] {
        let free = offline_sessions::usable_codes(&pool, FN).await.unwrap();
        assert_eq!(free, left);
        let doc_id = insert_fiscal_doc(&pool, lnd).await;
        let taken = with_immediate(&pool, move |tx| {
            Box::pin(async move {
                offline_sessions::acquire_code_tx(tx, FN, doc_id)
                    .await
                    .map_err(anyhow::Error::from)
            })
        })
        .await;
        assert_eq!(taken.is_ok(), left > 0, "{taken:?}");
    }
}

/// "Is this code free" is asked in one place, `offline_sessions::usable_codes`: no other source
/// file tells an unused code row by itself. The two named here ask other questions: the adoption
/// deletes every unused row, the ledger scan compares a row's two "used" columns.
#[test]
fn free_codes_are_counted_by_the_one_definition() {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    let mut askers: Vec<String> = files
        .iter()
        .filter(|path| {
            let text = std::fs::read_to_string(path).expect("source file");
            // Comments and `\`-continued literals flattened: a query split over lines is found.
            let code = text
                .lines()
                .map(str::trim)
                .filter(|line| !line.starts_with("//"))
                .map(|line| line.trim_end_matches('\\'))
                .collect::<Vec<_>>()
                .join(" ");
            let words = code.split_whitespace().collect::<Vec<_>>().join(" ");
            words.contains("consumed_at IS NULL")
                || words.contains("consumed_by_document_id IS NULL")
        })
        .map(|path| {
            let name = path.strip_prefix(&src).expect("under src");
            name.to_string_lossy().replace('\\', "/")
        })
        .collect();
    askers.sort();
    assert_eq!(
        askers,
        [
            "db/invariant_scan.rs",
            "db/repositories/offline_sessions.rs",
            "services/reconciliation/adopt.rs",
        ]
    );
}
