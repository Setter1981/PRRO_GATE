//! Migration 055 — `excise_stamp_marks`, the ledger of excise stamps sold and returned (operator
//! decisions 2026-12-16), pinned on an UPGRADE of a database migrated up to 054 that already holds
//! SALE / RETURN documents of a test and a production register:
//!
//! - the backfill writes one mark per distinct stamp of every SALE (SOLD) / RETURN (RETURNED), in
//!   the documents' order, scoped by the register's mode, dated like its document;
//! - it cannot fail: a payload that is not JSON, an `items` / `excise_stamps` that is not a list, a
//!   line that is not an object, a stamp that is not text, empty, 100 characters long or holding a
//!   control character (a NUL included) — skipped;
//!   a stamp twice in one document — one mark; a Z carrying stamps — none;
//! - the table's CHECKs refuse what the ledger never holds;
//! - the read rule over the backfilled marks;
//! - the invariant scan's ES-1 / ES-2 are clean over the backfill and each goes RED on a
//!   hand-corrupted row.

use std::str::FromStr;

use prro::db::invariant_scan::{scan, Violation};
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::excise_stamp_marks::{self, HeldBy};
use prro::db::tx::with_immediate;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN_TEST: &str = "4000000551";
const FN_PROD: &str = "4000000552";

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

fn doc_id(n: u8) -> Vec<u8> {
    vec![n; 16]
}

fn hex(n: u8) -> String {
    format!("{n:02x}").repeat(16)
}

/// A document as the ledger stores it (issued, `ACK`), created at `created_at`.
async fn plant(
    pool: &SqlitePool,
    n: u8,
    fiscal_number: &str,
    lnd: i64,
    doc_type: &str,
    payload: &str,
    created_at: &str,
) {
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            server_fiscal_no, payload_json, payload_sha256_canonical, created_at) \
         VALUES (?, ?, ?, ?, ?, 'ACK', 'b', 't', 'ONLINE', '2026-12-16T10:00:00Z', ?, ?, ?, ?)",
    )
    .bind(doc_id(n))
    .bind(vec![n ^ 0xFF; 16])
    .bind(fiscal_number)
    .bind(lnd)
    .bind(doc_type)
    .bind(format!("SFN-{n}"))
    .bind(payload)
    .bind(vec![0u8; 32])
    .bind(created_at)
    .execute(pool)
    .await
    .expect("plant a document");
}

fn items(stamps_json: &str) -> String {
    format!(
        r#"{{"items":[{{"code":"1","name":"Вино","price_kop":10000,"quantity_thousandths":1000,"sum_kop":10000,"excise_stamps":{stamps_json}}}],"payments":[{{"name":"Готівка","sum_kop":10000,"type_code":"0"}}]}}"#
    )
}

/// A database at 054 with the documents below, then opened by the gateway (055 applied).
async fn upgraded() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let old = raw_pool(&path).await;
    migrate_up_to(&old, 54).await;
    for (fiscal_number, mode) in [(FN_TEST, "test"), (FN_PROD, "prod")] {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', ?)",
        )
        .bind(fiscal_number)
        .bind(mode)
        .execute(&old)
        .await
        .unwrap();
    }
    let long = "A".repeat(100);
    // 1: two stamps, one of them given twice.
    let p1 = items(r#"["ABCD000001","ABCD000002","ABCD000001"]"#);
    plant(&old, 1, FN_TEST, 1, "SELL", &p1, "2026-12-16 10:00:01").await;
    // 2: a payload that is not JSON at all.
    plant(
        &old,
        2,
        FN_TEST,
        2,
        "SELL",
        "this is not json {",
        "2026-12-16 10:00:02",
    )
    .await;
    // 3: one good stamp among a 100-character one, a number, an empty one; a line that is a
    //    string; a line whose stamps are not a list.
    let p3 = format!(
        r#"{{"items":[{{"excise_stamps":["{long}","ABCD000003",7,""]}},"a line",{{"excise_stamps":"ABCD000004"}}]}}"#
    );
    plant(&old, 3, FN_TEST, 3, "SELL", &p3, "2026-12-16 10:00:03").await;
    // 4: a return of the first stamp.
    let p4 = items(r#"["ABCD000001"]"#);
    plant(&old, 4, FN_TEST, 4, "RETURN", &p4, "2026-12-16 10:00:04").await;
    // 5: a Z whose body carries stamps — not a sale, no mark.
    plant(
        &old,
        5,
        FN_TEST,
        5,
        "Z_REPORT",
        &items(r#"["ABCD000005"]"#),
        "2026-12-16 10:00:05",
    )
    .await;
    // 6: the production register sells the same stamp as the test one.
    plant(
        &old,
        6,
        FN_PROD,
        1,
        "SELL",
        &items(r#"["ABCD000001"]"#),
        "2026-12-16 10:00:06",
    )
    .await;
    // 7: `items` is an object; 8: the payload is a list.
    let p7 = r#"{"items":{"excise_stamps":["ABCD000007"]}}"#;
    plant(&old, 7, FN_TEST, 6, "SELL", p7, "2026-12-16 10:00:07").await;
    plant(&old, 8, FN_TEST, 7, "SELL", "[1,2]", "2026-12-16 10:00:08").await;
    // 20: stamps holding a NUL (escaped), a tab, a DEL and a C1 control (raw) — none is kept.
    let p20 = "{\"items\":[{\"excise_stamps\":[\"AB\\u0000CD\",\"AB\\tCD\",\"AB\u{7f}CD\",\"AB\u{85}CD\"]}]}";
    plant(&old, 20, FN_TEST, 20, "SELL", p20, "2026-12-16 10:00:20").await;
    old.close().await;

    // The gateway opens it: 055 is applied.
    let pool = prro::db::open_pool(&path).await.expect("055 applies");
    (dir, pool)
}

type Mark = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<i64>,
    String,
);

async fn marks(pool: &SqlitePool) -> Vec<Mark> {
    sqlx::query_as(
        "SELECT mark_id, scope, stamp, kind, lower(hex(document_id)), fiscal_number, \
                admitted_over_mark_id, created_at \
         FROM excise_stamp_marks ORDER BY mark_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn mark(id: i64, scope: &str, stamp: &str, kind: &str, doc: u8, fiscal_number: &str) -> Mark {
    (
        id,
        scope.into(),
        stamp.into(),
        kind.into(),
        hex(doc),
        fiscal_number.into(),
        None,
        format!("2026-12-16 10:00:0{doc}"),
    )
}

/// The scan's excise findings (the planted documents trip other checks — no KVT1 evidence, no
/// `node_state` — that are not this migration's concern).
async fn excise_violations(pool: &SqlitePool) -> Vec<Violation> {
    scan(pool)
        .await
        .unwrap()
        .into_iter()
        .filter(|v| {
            matches!(
                v,
                Violation::ExciseStampNotMarked { .. }
                    | Violation::ExciseMarkNotInPayload { .. }
                    | Violation::ExciseMarkMismatch { .. }
            )
        })
        .collect()
}

async fn holder(pool: &SqlitePool, scope: FiscalMode, stamp: &str) -> Option<HeldBy> {
    let stamp = stamp.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            excise_stamp_marks::holding_mark_tx(tx, scope, &stamp)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn the_backfill_marks_every_stamp_of_every_sale_and_return_and_skips_what_it_cannot_read() {
    let (_dir, pool) = upgraded().await;
    assert_eq!(
        marks(&pool).await,
        vec![
            mark(1, "test", "ABCD000001", "SOLD", 1, FN_TEST),
            mark(2, "test", "ABCD000002", "SOLD", 1, FN_TEST),
            mark(3, "test", "ABCD000003", "SOLD", 3, FN_TEST),
            mark(4, "test", "ABCD000001", "RETURNED", 4, FN_TEST),
            mark(5, "prod", "ABCD000001", "SOLD", 6, FN_PROD),
        ],
        "one mark per distinct markable stamp, in the documents' order"
    );
    assert_eq!(excise_violations(&pool).await, vec![], "ES-1 / ES-2 clean");

    // The read rule over the backfill: the test stamp ABCD000001 was returned, ABCD000002 is
    // held by its sale; the production register's ABCD000001 is its own.
    assert_eq!(holder(&pool, FiscalMode::Test, "ABCD000001").await, None);
    let held = holder(&pool, FiscalMode::Test, "ABCD000002")
        .await
        .expect("held");
    assert_eq!(
        (
            held.mark_id,
            held.fiscal_number.as_str(),
            held.lnd,
            held.business_ts.as_deref()
        ),
        (2, FN_TEST, Some(1), Some("2026-12-16T10:00:00Z"))
    );
    assert_eq!(
        holder(&pool, FiscalMode::Prod, "ABCD000001")
            .await
            .map(|h| h.mark_id),
        Some(5)
    );
    assert_eq!(holder(&pool, FiscalMode::Prod, "ABCD000002").await, None);
}

#[tokio::test]
async fn the_table_refuses_what_the_ledger_never_holds() {
    let (_dir, pool) = upgraded().await;
    let long = "A".repeat(65);
    for (scope, stamp, kind, doc, ok) in [
        // A document's own mark: accepted.
        ("test", "ABCD000002", "RETURNED", Some(4u8), true),
        // An operator's release / an import's seed name no document.
        ("test", "ABCD000002", "RELEASED", None, true),
        ("test", "ABCD000002", "SEEDED", None, true),
        ("test", "ABCD000002", "RELEASED", Some(4), false),
        ("test", "ABCD000002", "SEEDED", Some(4), false),
        ("test", "ABCD000002", "SOLD", None, false),
        ("test", "ABCD000002", "RETURNED", None, false),
        // Only the two scopes, only the four kinds, 1 to 64 characters.
        ("demo", "ABCD000002", "SOLD", Some(7), false),
        ("test", "ABCD000002", "LOST", Some(7), false),
        ("test", "", "SOLD", Some(7), false),
        ("test", long.as_str(), "SOLD", Some(7), false),
        // No control character — a NUL included (SQLite's `length` stops at it).
        ("test", "AB\u{0}CD", "SOLD", Some(7), false),
        ("test", "AB\tCD", "SOLD", Some(7), false),
        ("test", "AB\u{7f}CD", "SOLD", Some(7), false),
        ("test", "AB\u{85}CD", "SOLD", Some(7), false),
        ("test", "ЖЖЖЖ000001", "SOLD", Some(7), true),
        // One mark per stamp of a document.
        ("test", "ABCD000001", "SOLD", Some(1), false),
    ] {
        let r = sqlx::query(
            "INSERT INTO excise_stamp_marks (scope, stamp, kind, document_id, fiscal_number) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(scope)
        .bind(stamp)
        .bind(kind)
        .bind(doc.map(doc_id))
        .bind(FN_TEST)
        .execute(&pool)
        .await;
        assert_eq!(r.is_ok(), ok, "({scope}, {stamp}, {kind}, {doc:?}): {r:?}");
    }
    // An unknown register or document.
    let r = sqlx::query(
        "INSERT INTO excise_stamp_marks (scope, stamp, kind, fiscal_number) \
         VALUES ('test', 'ABCD000009', 'RELEASED', '4999999999')",
    )
    .execute(&pool)
    .await;
    assert!(r.is_err(), "the register's foreign key: {r:?}");
    let r = sqlx::query(
        "INSERT INTO excise_stamp_marks (scope, stamp, kind, document_id, fiscal_number) \
         VALUES ('test', 'ABCD000009', 'SOLD', ?, ?)",
    )
    .bind(doc_id(0x99))
    .bind(FN_TEST)
    .execute(&pool)
    .await;
    assert!(r.is_err(), "the document's foreign key: {r:?}");
    // A document with marks is not deleted from under them.
    let r = sqlx::query("DELETE FROM fiscal_documents WHERE document_id = ?")
        .bind(doc_id(1))
        .execute(&pool)
        .await;
    assert!(r.is_err(), "ON DELETE RESTRICT: {r:?}");
}

async fn exec(pool: &SqlitePool, sql: &str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

/// The invariant scan's ES-1 / ES-2, each RED on one hand-corrupted row and clean again once the
/// row is put back.
#[tokio::test]
async fn the_invariant_scan_sees_every_corrupted_mark() {
    let (_dir, pool) = upgraded().await;
    assert_eq!(excise_violations(&pool).await, vec![]);

    // ES-1a: a sale whose stamp has no mark.
    plant(
        &pool,
        9,
        FN_TEST,
        8,
        "SELL",
        &items(r#"["ABCD000077"]"#),
        "2026-12-16 10:00:09",
    )
    .await;
    assert_eq!(
        excise_violations(&pool).await,
        vec![Violation::ExciseStampNotMarked {
            document_id_hex: hex(9),
            stamp: "ABCD000077".into()
        }]
    );
    sqlx::query(
        "INSERT INTO excise_stamp_marks (scope, stamp, kind, document_id, fiscal_number) \
         VALUES ('test', 'ABCD000077', 'SOLD', ?, ?)",
    )
    .bind(doc_id(9))
    .bind(FN_TEST)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(excise_violations(&pool).await, vec![], "marked: clean");

    // ES-1b: a mark of a stamp its document does not carry.
    exec(
        &pool,
        "UPDATE excise_stamp_marks SET stamp = 'ABCD000088' WHERE mark_id = 6",
    )
    .await;
    let v = excise_violations(&pool).await;
    assert!(
        v.contains(&Violation::ExciseMarkNotInPayload {
            mark_id: 6,
            stamp: "ABCD000088".into()
        }),
        "{v:#?}"
    );
    exec(
        &pool,
        "UPDATE excise_stamp_marks SET stamp = 'ABCD000077' WHERE mark_id = 6",
    )
    .await;
    assert_eq!(excise_violations(&pool).await, vec![]);

    // ES-2, one corruption at a time.
    for (corrupt, restore, mark_id, what) in [
        (
            "UPDATE excise_stamp_marks SET kind = 'RETURNED' WHERE mark_id = 3",
            "UPDATE excise_stamp_marks SET kind = 'SOLD' WHERE mark_id = 3",
            3,
            "kind RETURNED on a SELL",
        ),
        (
            "UPDATE excise_stamp_marks SET scope = 'prod' WHERE mark_id = 1",
            "UPDATE excise_stamp_marks SET scope = 'test' WHERE mark_id = 1",
            1,
            "scope prod on a test register",
        ),
        (
            "UPDATE excise_stamp_marks SET fiscal_number = '4000000552' WHERE mark_id = 2",
            "UPDATE excise_stamp_marks SET fiscal_number = '4000000551' WHERE mark_id = 2",
            2,
            "register 4000000552, its document's 4000000551",
        ),
        // Admitted over: a mark of another scope …
        (
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = 1 WHERE mark_id = 5",
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 5",
            5,
            "admitted over mark 1",
        ),
        // … a later mark that is a RETURNED one …
        (
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = 4 WHERE mark_id = 1",
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 1",
            1,
            "admitted over mark 4",
        ),
        // … a RETURNED mark …
        (
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = 1 WHERE mark_id = 4",
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 4",
            4,
            "admitted over mark 1",
        ),
        // … a mark of another stamp …
        (
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = 2 WHERE mark_id = 3",
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 3",
            3,
            "admitted over mark 2",
        ),
        // … a mark that does not exist.
        (
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = 999 WHERE mark_id = 6",
            "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 6",
            6,
            "admitted over mark 999",
        ),
    ] {
        exec(&pool, corrupt).await;
        let v = excise_violations(&pool).await;
        assert!(
            v.contains(&Violation::ExciseMarkMismatch {
                mark_id,
                what: what.into()
            }),
            "{corrupt}: {v:#?}"
        );
        exec(&pool, restore).await;
        assert_eq!(excise_violations(&pool).await, vec![], "{restore}");
    }

    // An honest admission: a later sale of a held stamp, admitted over its holder.
    plant(
        &pool,
        10,
        FN_TEST,
        9,
        "SELL",
        &items(r#"["ABCD000002"]"#),
        "2026-12-16 10:00:10",
    )
    .await;
    sqlx::query(
        "INSERT INTO excise_stamp_marks \
         (scope, stamp, kind, document_id, fiscal_number, admitted_over_mark_id) \
         VALUES ('test', 'ABCD000002', 'SOLD', ?, ?, 2)",
    )
    .bind(doc_id(10))
    .bind(FN_TEST)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(excise_violations(&pool).await, vec![]);
    // The other way round: the earlier sale admitted over the LATER one — the same stamp, scope
    // and kind, only the order is wrong.
    exec(
        &pool,
        "UPDATE excise_stamp_marks SET admitted_over_mark_id = 7 WHERE mark_id = 2",
    )
    .await;
    assert_eq!(
        excise_violations(&pool).await,
        vec![Violation::ExciseMarkMismatch {
            mark_id: 2,
            what: "admitted over mark 7".into()
        }]
    );
    exec(
        &pool,
        "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 2",
    )
    .await;
    assert_eq!(excise_violations(&pool).await, vec![]);
    // A sale admitted over an EARLIER mark of its stamp and scope that is a RETURN — it held
    // nothing; only the holder's kind is wrong.
    plant(
        &pool,
        11,
        FN_TEST,
        10,
        "SELL",
        &items(r#"["ABCD000001"]"#),
        "2026-12-16 10:00:11",
    )
    .await;
    sqlx::query(
        "INSERT INTO excise_stamp_marks \
         (scope, stamp, kind, document_id, fiscal_number, admitted_over_mark_id) \
         VALUES ('test', 'ABCD000001', 'SOLD', ?, ?, 4)",
    )
    .bind(doc_id(11))
    .bind(FN_TEST)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        excise_violations(&pool).await,
        vec![Violation::ExciseMarkMismatch {
            mark_id: 8,
            what: "admitted over mark 4".into()
        }]
    );
    exec(
        &pool,
        "UPDATE excise_stamp_marks SET admitted_over_mark_id = NULL WHERE mark_id = 8",
    )
    .await;
    assert_eq!(excise_violations(&pool).await, vec![]);
}
