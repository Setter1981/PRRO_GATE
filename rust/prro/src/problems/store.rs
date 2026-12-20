//! The `problems` and `gateway_meta` tables (migration 045): single-statement reads and
//! writes, never inside a transaction of the fiscal write path.

use sqlx::SqlitePool;

use super::{classify, fingerprint, ProblemClass, Source};

/// The timestamp format of the journal: SQLite's `CURRENT_TIMESTAMP` (UTC), the audit log's.
pub const TS_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

pub fn ts(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format(TS_FORMAT).to_string()
}

/// One or more sightings of a problem to add to the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub source: Source,
    pub kind: String,
    pub code: String,
    /// `''` — the gateway as a whole.
    pub fiscal_number: String,
    pub count: i64,
    pub first_seen_at: String,
    pub last_seen_at: String,
    /// The newest document it was seen on, when it is tied to one.
    pub document_id: Option<Vec<u8>>,
}

impl Occurrence {
    pub fn class(&self) -> ProblemClass {
        classify(self.source, &self.kind, &self.code)
    }
}

/// Add `occ` to its row (created when new). Returns `true` when the row is new.
pub async fn record(pool: &SqlitePool, occ: &Occurrence, version: &str) -> sqlx::Result<bool> {
    let fp = fingerprint(occ.source, &occ.kind, &occ.code);
    let count: i64 = sqlx::query_scalar(
        "INSERT INTO problems (fingerprint, fiscal_number, source, kind, code, class, count, \
             first_seen_at, last_seen_at, gateway_version, last_document_id, rev) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
                 (SELECT COALESCE(MAX(rev), 0) + 1 FROM problems)) \
         ON CONFLICT(fingerprint, fiscal_number) DO UPDATE SET \
             count = problems.count + excluded.count, \
             first_seen_at = min(problems.first_seen_at, excluded.first_seen_at), \
             last_seen_at = max(problems.last_seen_at, excluded.last_seen_at), \
             gateway_version = excluded.gateway_version, \
             class = excluded.class, \
             last_document_id = COALESCE(excluded.last_document_id, problems.last_document_id), \
             rev = excluded.rev \
         RETURNING count",
    )
    .bind(&fp)
    .bind(&occ.fiscal_number)
    .bind(occ.source.as_str())
    .bind(&occ.kind)
    .bind(&occ.code)
    .bind(occ.class().as_str())
    .bind(occ.count.max(1))
    .bind(&occ.first_seen_at)
    .bind(&occ.last_seen_at)
    .bind(version)
    .bind(occ.document_id.as_deref())
    .fetch_one(pool)
    .await?;
    Ok(count == occ.count.max(1))
}

/// A journal row.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ProblemRow {
    pub problem_id: i64,
    pub fingerprint: String,
    pub fiscal_number: String,
    pub source: String,
    pub kind: String,
    pub code: String,
    pub class: String,
    pub count: i64,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub gateway_version: String,
    pub last_document_id: Option<Vec<u8>>,
    pub acknowledged_at: Option<String>,
    pub acknowledged_count: i64,
    pub rev: i64,
}

impl ProblemRow {
    /// Seen again since it was marked "переглянуто" (or never marked).
    pub fn is_new(&self) -> bool {
        self.count > self.acknowledged_count
    }

    pub fn class(&self) -> ProblemClass {
        ProblemClass::parse(&self.class).unwrap_or(ProblemClass::OurDefect)
    }

    pub fn source(&self) -> Option<Source> {
        Source::parse(&self.source)
    }
}

const COLUMNS: &str = "problem_id, fingerprint, fiscal_number, source, kind, code, class, count, \
     first_seen_at, last_seen_at, gateway_version, last_document_id, acknowledged_at, \
     acknowledged_count, rev";

/// The journal, newest first; only `fiscal_number`'s rows when given.
pub async fn list(pool: &SqlitePool, fiscal_number: Option<&str>) -> sqlx::Result<Vec<ProblemRow>> {
    // Total: the final key is `rowid` (= `problem_id`, unique).
    let sql = format!(
        "SELECT {COLUMNS} FROM problems WHERE (?1 IS NULL OR fiscal_number = ?1) \
         ORDER BY last_seen_at DESC, rowid DESC LIMIT 1000"
    );
    sqlx::query_as(&sql)
        .bind(fiscal_number)
        .fetch_all(pool)
        .await
}

/// The rows changed after `rev`, oldest change first, at most `limit`.
pub async fn changed_since(
    pool: &SqlitePool,
    rev: i64,
    limit: i64,
) -> sqlx::Result<Vec<ProblemRow>> {
    let sql =
        format!("SELECT {COLUMNS} FROM problems WHERE rev > ? ORDER BY rev ASC, rowid ASC LIMIT ?");
    sqlx::query_as(&sql)
        .bind(rev)
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// Mark a row "переглянуто" (nothing is deleted). `false` — no such row.
pub async fn acknowledge(pool: &SqlitePool, problem_id: i64, at: &str) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE problems SET acknowledged_at = ?, acknowledged_count = count WHERE problem_id = ?",
    )
    .bind(at)
    .bind(problem_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

// ── gateway_meta ─────────────────────────────────────────────────────────────────────────────

pub async fn meta_get(pool: &SqlitePool, key: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM gateway_meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

pub async fn meta_set(pool: &SqlitePool, key: &str, value: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO gateway_meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove `key` (nothing when it has no value).
pub async fn meta_delete(pool: &SqlitePool, key: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM gateway_meta WHERE key = ?")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Set `key` to `value` only when it has no value yet; returns the value in force.
pub async fn meta_init(pool: &SqlitePool, key: &str, value: &str) -> sqlx::Result<String> {
    sqlx::query("INSERT OR IGNORE INTO gateway_meta (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(meta_get(pool, key)
        .await?
        .unwrap_or_else(|| value.to_string()))
}
