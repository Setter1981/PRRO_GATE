//! The archive database: where it is, how it is opened, and every statement on it.
//!
//! Its own file and its own migration set (`migrations_archive/`, applied by
//! `sqlx::migrate!` with checksum enforcement, independently of the main and secure sets).
//! Same pragmas as the main database (WAL, FULL synchronous, foreign keys); owner-only file
//! mode like the secure database (the documents carry cashiers' names and tax numbers).
//!
//! Two ways in: [`open_for_import`] creates and migrates it (the import command only);
//! [`open_for_reading`] never creates, never migrates and refuses a file that is not an
//! archive or is newer than this program. Runtime-bound statements only (`sqlx::query`), so
//! no offline query metadata is needed for this database.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use super::verify::{Gap, Verified};
use super::Refusal;
use crate::config::AppConfig;
use crate::db::tx::WriteTxConn;

/// A table only the archive has.
pub const MARKER_TABLE: &str = "archive_documents";

/// The archive's path: `[archive] path`, else beside the main database as
/// `<main file stem>-archive.db`.
pub fn archive_path(cfg: &AppConfig) -> PathBuf {
    if let Some(path) = &cfg.archive.path {
        return path.clone();
    }
    let main = &cfg.database.db_path;
    let stem = main
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "prro".to_string());
    main.with_file_name(format!("{stem}-archive.db"))
}

/// The newest archive schema this program knows.
pub fn known_schema_version() -> i64 {
    sqlx::migrate!("./migrations_archive")
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(0)
}

/// The writer's options: created when missing, WAL, FULL synchronous (the main database's
/// durability posture), foreign keys.
fn writer_options(path: &Path) -> Result<SqliteConnectOptions, sqlx::Error> {
    Ok(
        SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))?
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Full)
            .busy_timeout(std::time::Duration::from_secs(5)),
    )
}

/// A reader's options: never created, and the journal mode left as the file has it (setting
/// it would be a write).
fn reader_options(path: &Path) -> Result<SqliteConnectOptions, sqlx::Error> {
    Ok(
        SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))?
            .create_if_missing(false)
            .busy_timeout(std::time::Duration::from_secs(5)),
    )
}

/// Open the archive to import into: created when missing, migrated, owner-only.
pub async fn open_for_import(path: &Path) -> anyhow::Result<SqlitePool> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(writer_options(path)?)
        .await?;
    sqlx::migrate!("./migrations_archive").run(&pool).await?;
    crate::db::set_owner_only_perms(path)?;
    Ok(pool)
}

/// How the archive could be opened for reading.
pub enum ReadOpen {
    /// There is no archive file: nothing was ever imported.
    Absent,
    Open {
        pool: SqlitePool,
        schema: i64,
    },
}

/// Open an existing archive for reading: no file is created, nothing migrated. A file that
/// cannot be opened, is not an archive or is of a newer schema is refused
/// (`ARCHIVE_UNREADABLE`).
pub async fn open_for_reading(path: &Path) -> Result<ReadOpen, Refusal> {
    if !path.exists() {
        return Ok(ReadOpen::Absent);
    }
    let unreadable = |what: String| {
        Refusal::new(
            "ARCHIVE_UNREADABLE",
            format!("the archive {} cannot be read: {what}", path.display()),
        )
    };
    let opts = reader_options(path).map_err(|e| unreadable(e.to_string()))?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|e| unreadable(e.to_string()))?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN (?, '_sqlx_migrations')",
    )
    .bind(MARKER_TABLE)
    .fetch_all(&pool)
    .await
    .map_err(|e| unreadable(e.to_string()))?;
    if tables.len() != 2 {
        pool.close().await;
        return Err(unreadable("it is not an archive database".into()));
    }
    let schema: Option<i64> =
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success = 1")
            .fetch_one(&pool)
            .await
            .map_err(|e| unreadable(e.to_string()))?;
    let schema = schema.unwrap_or(0);
    if schema > known_schema_version() {
        pool.close().await;
        return Err(unreadable(format!(
            "it is of schema {schema}, this program knows {} — use a newer prro",
            known_schema_version()
        )));
    }
    Ok(ReadOpen::Open { pool, schema })
}

// ─── Import runs ─────────────────────────────────────────────────────────────────────────

/// An import run already on record for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub run_id: i64,
    pub register_fn: String,
    pub completed_at: Option<String>,
    pub added: i64,
    pub already: i64,
}

pub async fn run_by_file(
    pool: &SqlitePool,
    file_sha256: &[u8; 32],
) -> sqlx::Result<Option<RunRow>> {
    let row: Option<(i64, String, Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT run_id, register_fn, completed_at, added_count, already_count \
         FROM archive_import_runs WHERE file_sha256 = ?",
    )
    .bind(&file_sha256[..])
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(run_id, register_fn, completed_at, added, already)| RunRow {
            run_id,
            register_fn,
            completed_at,
            added,
            already,
        },
    ))
}

/// A new run, before its documents (owned: it moves into the write transaction).
pub struct NewRun {
    pub file_sha256: [u8; 32],
    pub file_name: String,
    pub file_bytes: u64,
    pub header: prro_archive_contract::Header,
    pub record_count: u64,
    pub lines_sha256: [u8; 32],
    pub chain_tip: Option<[u8; 32]>,
    pub starts_after: Option<[u8; 32]>,
    pub gaps: Vec<Gap>,
    pub anchor: &'static str,
    pub already: u64,
}

/// `now`, as the archive writes times (UTC, seconds).
pub fn now_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Insert a run and its gaps; its id.
pub async fn insert_run_tx(tx: &mut WriteTxConn<'_>, run: &NewRun) -> sqlx::Result<i64> {
    let h = &run.header;
    let result = sqlx::query(
        "INSERT INTO archive_import_runs (file_sha256, file_name, file_bytes, schema_version, \
         producer_name, producer_version, source_program, register_fn, period_from, period_to, \
         record_count, lines_sha256, chain_tip_sha256, starts_after_sha256, gap_count, anchor, \
         started_at, already_count) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&run.file_sha256[..])
    .bind(&run.file_name)
    .bind(run.file_bytes as i64)
    .bind(&h.schema_version)
    .bind(&h.producer.name)
    .bind(&h.producer.version)
    .bind(&h.source_program)
    .bind(&h.register_fn)
    .bind(&h.period.from)
    .bind(&h.period.to)
    .bind(run.record_count as i64)
    .bind(&run.lines_sha256[..])
    .bind(run.chain_tip.map(|t| t.to_vec()))
    .bind(run.starts_after.map(|t| t.to_vec()))
    .bind(run.gaps.len() as i64)
    .bind(run.anchor)
    .bind(now_utc())
    .bind(run.already as i64)
    .execute(&mut **tx)
    .await?;
    let run_id = result.last_insert_rowid();
    for gap in &run.gaps {
        sqlx::query(
            "INSERT INTO archive_gaps (run_id, file_line, register_fn, kind, record_sha256, \
             names_sha256, after_sha256) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id)
        .bind(gap.line as i64)
        .bind(&h.register_fn)
        .bind(gap.kind.as_str())
        .bind(&gap.record_sha256[..])
        .bind(gap.names.map(|n| n.to_vec()))
        .bind(&gap.after_sha256[..])
        .execute(&mut **tx)
        .await?;
    }
    Ok(run_id)
}

/// Mark a run complete.
pub async fn complete_run_tx(
    tx: &mut WriteTxConn<'_>,
    run_id: i64,
    already: u64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE archive_import_runs SET completed_at = ?, already_count = ? WHERE run_id = ?",
    )
    .bind(now_utc())
    .bind(already as i64)
    .bind(run_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// When the archive last changed (the newest completed run), if ever.
pub async fn last_change(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT MAX(completed_at) FROM archive_import_runs")
        .fetch_one(pool)
        .await
}

// ─── Documents ───────────────────────────────────────────────────────────────────────────

/// What the archive already holds of a record: by its content, and by its fiscal number.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Held {
    /// The archived document with the same content: its status, fiscal number and the run
    /// that archived it.
    pub same_content: Option<(String, Option<String>, i64)>,
    /// The content hash of the archived document with the same fiscal number.
    pub same_fiscal_id: Option<Vec<u8>>,
}

pub async fn held(
    pool: &SqlitePool,
    register_fn: &str,
    content_sha256: &[u8; 32],
    fiscal_id: Option<&str>,
) -> sqlx::Result<Held> {
    let same_content: Option<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT status, fiscal_id, import_run_id FROM archive_documents \
         WHERE register_fn = ? AND content_sha256 = ?",
    )
    .bind(register_fn)
    .bind(&content_sha256[..])
    .fetch_optional(pool)
    .await?;
    let same_fiscal_id: Option<Vec<u8>> = match fiscal_id {
        None => None,
        Some(id) => {
            sqlx::query_scalar(
                "SELECT content_sha256 FROM archive_documents \
                 WHERE register_fn = ? AND fiscal_id = ?",
            )
            .bind(register_fn)
            .bind(id)
            .fetch_optional(pool)
            .await?
        }
    };
    Ok(Held {
        same_content,
        same_fiscal_id,
    })
}

/// Insert verified documents of a run; how many.
pub async fn insert_documents_tx(
    tx: &mut WriteTxConn<'_>,
    run_id: i64,
    source_program: &str,
    batch: &[Verified],
) -> sqlx::Result<u64> {
    for v in batch {
        let r = &v.record;
        let answer_kind = r.server_answer.as_ref().map_or("NONE", |a| a.kind.as_str());
        let extras = r.extras.as_ref().map(|e| e.to_string());
        sqlx::query(
            "INSERT INTO archive_documents (register_fn, kind, c_type, status, issued_at, \
             fiscal_id, issued_offline, offline_code, local_number, z_number, total_kop, \
             content_sha256, previous_hash, signed_bytes, xml_bytes, answer_kind, answer_bytes, \
             source_program, source_record_id, shift_ref, offline_session_ref, extras_json, \
             import_run_id, file_line) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&v.facts.register_fn)
        .bind(v.facts.kind.as_str())
        .bind(v.facts.c_type.as_deref())
        .bind(r.status.as_str())
        .bind(v.facts.issued_at.format("%Y-%m-%dT%H:%M:%S").to_string())
        .bind(r.fiscal_id.as_deref())
        .bind(i64::from(v.facts.offline_code.is_some()))
        .bind(v.facts.offline_code.as_deref())
        .bind(v.facts.local_number.map(i64::from))
        .bind(v.facts.z_number.map(i64::from))
        .bind(v.total_kop())
        .bind(&v.content_sha256[..])
        .bind(v.facts.previous_hash.map(|h| h.to_vec()))
        .bind(v.signed.as_deref())
        .bind(v.xml.as_deref())
        .bind(answer_kind)
        .bind(v.answer.as_deref())
        .bind(source_program)
        .bind(r.source_record_id.as_deref())
        .bind(r.shift_ref.as_deref())
        .bind(r.offline_session_ref.as_deref())
        .bind(extras)
        .bind(run_id)
        .bind(v.line as i64)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("UPDATE archive_import_runs SET added_count = added_count + ? WHERE run_id = ?")
        .bind(batch.len() as i64)
        .bind(run_id)
        .execute(&mut **tx)
        .await?;
    Ok(batch.len() as u64)
}

/// One archived document, as `archive-find` lists it and `archive-export` writes it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ArchivedDocument {
    pub doc_id: i64,
    pub register_fn: String,
    pub kind: String,
    pub status: String,
    pub issued_at: String,
    pub fiscal_id: Option<String>,
    pub issued_offline: i64,
    pub offline_code: Option<String>,
    pub local_number: Option<i64>,
    pub z_number: Option<i64>,
    pub total_kop: Option<i64>,
    pub content_sha256: Vec<u8>,
    pub previous_hash: Option<Vec<u8>>,
    pub answer_kind: String,
    pub source_program: String,
    pub source_record_id: Option<String>,
    pub import_run_id: i64,
}

/// What to find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    FiscalId(String),
    /// Kyiv local days `YYYY-MM-DD`, both included.
    Days {
        from: String,
        to: String,
    },
}

const DOCUMENT_COLUMNS: &str = "doc_id, register_fn, kind, status, issued_at, fiscal_id, \
     issued_offline, offline_code, local_number, z_number, total_kop, content_sha256, \
     previous_hash, answer_kind, source_program, source_record_id, import_run_id";

pub async fn find(
    pool: &SqlitePool,
    register_fn: &str,
    query: &Query,
    kind: Option<&str>,
) -> sqlx::Result<Vec<ArchivedDocument>> {
    let kind_clause = if kind.is_some() { " AND kind = ?" } else { "" };
    let rows = match query {
        Query::FiscalId(id) => {
            let sql = format!(
                "SELECT {DOCUMENT_COLUMNS} FROM archive_documents \
                 WHERE register_fn = ? AND fiscal_id = ?{kind_clause} ORDER BY issued_at, doc_id"
            );
            let mut q = sqlx::query_as::<_, ArchivedDocument>(&sql)
                .bind(register_fn)
                .bind(id);
            if let Some(k) = kind {
                q = q.bind(k);
            }
            q.fetch_all(pool).await?
        }
        Query::Days { from, to } => {
            let sql = format!(
                "SELECT {DOCUMENT_COLUMNS} FROM archive_documents \
                 WHERE register_fn = ? AND issued_at >= ? AND issued_at <= ?{kind_clause} \
                 ORDER BY issued_at, doc_id"
            );
            let mut q = sqlx::query_as::<_, ArchivedDocument>(&sql)
                .bind(register_fn)
                .bind(format!("{from}T00:00:00"))
                .bind(format!("{to}T23:59:59"));
            if let Some(k) = kind {
                q = q.bind(k);
            }
            q.fetch_all(pool).await?
        }
    };
    Ok(rows)
}

/// The bytes of one archived document: signed original, XML, the tax service's answer.
pub async fn bytes_of(
    pool: &SqlitePool,
    doc_id: i64,
) -> sqlx::Result<(Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>)> {
    sqlx::query_as(
        "SELECT signed_bytes, xml_bytes, answer_bytes FROM archive_documents WHERE doc_id = ?",
    )
    .bind(doc_id)
    .fetch_one(pool)
    .await
}

/// How many documents of how many registers, and how many runs are not complete.
pub async fn totals(pool: &SqlitePool) -> sqlx::Result<(i64, i64, i64)> {
    let (documents, registers): (i64, i64) =
        sqlx::query_as("SELECT COUNT(*), COUNT(DISTINCT register_fn) FROM archive_documents")
            .fetch_one(pool)
            .await?;
    let unfinished: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM archive_import_runs WHERE completed_at IS NULL")
            .fetch_one(pool)
            .await?;
    Ok((documents, registers, unfinished))
}
