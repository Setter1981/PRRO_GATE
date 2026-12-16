//! The archive's commands: `prro admin archive-import`, `archive-find`, `archive-export`, the
//! archive half of `restore-backup`, and the line `prro doctor` prints about the archive.
//!
//! Output is counts, hashes, numbers, kinds and times — never document content, names or the
//! tax numbers of people (as `adopt-register --dry-run`). Strings that come from an exchange
//! file (the producer, the source program) are shown bounded and without control characters.
//!
//! Locks: a real import takes the ARCHIVE's own lock (`<archive>.pid`) for its run — two
//! imports, or an import and `restore-backup --archive`, never overlap — and NOT the main
//! database's process lock nor the settings lock: an import of minutes must not stop the
//! service from starting (a restart, an update) or an operator action from running (with the
//! service stopped every operator action boots the gateway, which takes the process lock). It
//! reads the main database and appends one audit row there; SQLite's own locking orders that
//! append with the service's writes. A dry run, `archive-find` and `archive-export` only read:
//! no lock, nothing migrated, nothing created.
//!
//! Exit codes: 0 done (or would be); 64 refused (the file, the archive's content or the
//! command line); 66 the exchange file cannot be read; 73 an export target exists; 74 a
//! database cannot be read or written; 75 the databases are busy; 78 the configuration.

use std::path::{Path, PathBuf};

use super::backup::{keep_snapshots, snapshot_archive, SnapshotOutcome};
use super::import::{import, Anchor, ImportOptions, Outcome, Report};
use super::store::{self, ArchivedDocument, Query, ReadOpen};
use super::Refusal;
use crate::config::AppConfig;
use crate::db::restore::DatabaseKind;
use prro_archive_contract::{hex_lower, Kind};

/// What a command printed and how it exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub code: i32,
    pub lines: Vec<String>,
}

impl CommandOutput {
    fn new(code: i32, lines: Vec<String>) -> Self {
        CommandOutput { code, lines }
    }

    fn fail(code: i32, line: impl Into<String>) -> Self {
        CommandOutput {
            code,
            lines: vec![line.into()],
        }
    }
}

fn load(config: &Path) -> Result<AppConfig, CommandOutput> {
    let text = std::fs::read_to_string(config).map_err(|e| {
        CommandOutput::fail(
            78,
            format!("cannot read the config {}: {e}", config.display()),
        )
    })?;
    AppConfig::from_toml(&text)
        .map_err(|e| CommandOutput::fail(78, format!("cannot parse the config: {e}")))
}

/// A string from an exchange file, as shown: no control characters, at most `max` of them.
fn shown(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn hash_or(h: Option<[u8; 32]>, none: &str) -> String {
    h.map_or_else(|| none.to_string(), |h| hex_lower(&h))
}

/// The exit code of a refusal.
pub fn refusal_exit_code(refusal: &Refusal) -> i32 {
    match refusal.code {
        "FILE_UNREADABLE" => 66,
        "ARCHIVE_UNREADABLE" | "MAIN_DATABASE" => 74,
        _ => 64,
    }
}

/// The lines of an import report.
pub fn report_lines(report: &Report, dry_run: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(plan) = &report.plan {
        let h = &plan.header;
        lines.push(format!(
            "file: {} ({} bytes, sha256 {})",
            shown(&plan.file_name, 120),
            plan.file.bytes,
            hex_lower(&plan.file.sha256)
        ));
        lines.push(format!(
            "format: {} written by {} {}; source program: {}",
            h.schema_version,
            shown(&h.producer.name, 64),
            shown(&h.producer.version, 32),
            shown(&h.source_program, 64)
        ));
        lines.push(format!(
            "register: {}; period {} .. {}",
            h.register_fn, h.period.from, h.period.to
        ));
        let kinds: Vec<String> = Kind::ALL
            .iter()
            .filter_map(|k| {
                plan.by_kind
                    .get(k.as_str())
                    .map(|n| format!("{} {n}", k.as_str()))
            })
            .collect();
        lines.push(format!(
            "records: {} ({}); issued {}, voided {}, issued offline {}",
            plan.file.summary.record_count,
            kinds.join(", "),
            plan.issued,
            plan.voided,
            plan.issued_offline
        ));
        lines.push(format!(
            "checks: trailer, content hashes, signed content = XML, every claim against its \
             document: OK ({} claims the documents could not confirm, not stored)",
            plan.unchecked_claims
        ));
        lines.push(format!(
            "chain: starts after {}; tip {}; gaps {}",
            hash_or(
                plan.chain.starts_after,
                "nothing (the register's first document)"
            ),
            hash_or(plan.chain.tip, "none"),
            plan.chain.gaps.len()
        ));
        for gap in plan.chain.gaps.iter().take(50) {
            lines.push(format!(
                "  gap at line {}: {} — names {} (after {})",
                gap.line,
                gap.kind.as_str(),
                hash_or(gap.names, "nothing"),
                hex_lower(&gap.after_sha256)
            ));
        }
        if plan.chain.gaps.len() > 50 {
            lines.push(format!("  … {} more gaps", plan.chain.gaps.len() - 50));
        }
        lines.push(match &plan.anchor {
            Anchor::Adoption { adopted_at } => {
                format!("anchor: anchored — the tip is where this gateway's adoption of {adopted_at} began")
            }
            Anchor::Ledger => "anchor: anchored — the tip is a document this gateway issued".into(),
            Anchor::NotAnchored => "anchor: not anchored (no adoption record here)".into(),
            Anchor::NoTip => "anchor: nothing to anchor (no issued document in the file)".into(),
        });
        lines.push(format!(
            "archive: {}: holds {} of these already (skipped), {} {}",
            report.archive_path.display(),
            plan.already,
            if dry_run { "would add" } else { "adds" },
            plan.to_add
        ));
        if let Some(run) = &plan.resumes {
            lines.push(format!(
                "resumes run {} (cut off after {} documents)",
                run.run_id, run.added
            ));
        }
    } else if let Some(sha) = report.file_sha256 {
        lines.push(format!("file sha256 {}", hex_lower(&sha)));
    }
    lines.push(match &report.outcome {
        Outcome::WouldImport => "result: WOULD IMPORT (dry run: nothing was written)".into(),
        Outcome::Imported {
            run_id,
            added,
            resumed,
        } => format!(
            "result: IMPORTED — run {run_id}, {added} documents added{}",
            if *resumed { " (resumed)" } else { "" }
        ),
        Outcome::AlreadyImported {
            run_id,
            completed_at,
        } => format!(
            "result: ALREADY IMPORTED — run {run_id} at {completed_at}; nothing changed{}",
            if dry_run { " (dry run)" } else { "" }
        ),
        Outcome::Interrupted { run_id, added } => format!(
            "result: INTERRUPTED — run {run_id} stopped after {added} documents; run the \
             import again to resume"
        ),
        Outcome::Refused(r) => format!("result: REFUSED {r} — nothing was archived"),
    });
    if let Some(e) = &report.audit_error {
        lines.push(format!("WARNING: the audit row could not be written: {e}"));
    }
    lines
}

/// The main database for a real import: it must exist and be at the schema this program
/// knows (the import reads it and appends one audit row; it never migrates it). Opened
/// without the process lock — whoever holds it (the service, an operator action, a migration)
/// is not waited for and not blocked.
async fn open_main(cfg: &AppConfig) -> Result<sqlx::SqlitePool, CommandOutput> {
    let path = &cfg.database.db_path;
    if !path.exists() {
        return Err(CommandOutput::fail(
            74,
            format!(
                "REFUSED MAIN_DATABASE: there is no main database at {} — the archive is \
                 imported into a gateway that exists (run `prro migrate` first)",
                path.display()
            ),
        ));
    }
    let pool = crate::db::open_pool_no_migrate(path)
        .await
        .map_err(|e| CommandOutput::fail(74, format!("opening the main database: {e}")))?;
    let applied = crate::db::applied_schema_version(&pool).await;
    let known = DatabaseKind::Main.known_schema_version();
    if applied != Some(known) {
        pool.close().await;
        return Err(CommandOutput::fail(
            75,
            format!(
                "the main database's schema is {applied:?}, while this program knows {known}: \
                 use the gateway's own prro, or run `prro migrate` with this one first"
            ),
        ));
    }
    Ok(pool)
}

/// The archive's own lock (`<archive>.pid`): one import or archive restore at a time. Taken by
/// a real import for its whole run; it is not the database's process lock, so the service can
/// start and every operator action runs while an import goes on.
fn archive_lock(archive_path: &Path) -> Result<crate::runtime::singleton::PidLock, CommandOutput> {
    crate::runtime::singleton::acquire(archive_path).map_err(|e| {
        CommandOutput::fail(
            75,
            format!("another archive import or restore is running on this archive: {e:#}"),
        )
    })
}

/// `prro admin archive-import --config … --file … [--dry-run]`.
pub async fn import_command(config: &Path, file: &Path, dry_run: bool) -> CommandOutput {
    import_command_with(config, file, ImportOptions::new(dry_run)).await
}

/// [`import_command`] with the import's options (tests hold an import half-way with them).
pub async fn import_command_with(config: &Path, file: &Path, opts: ImportOptions) -> CommandOutput {
    let cfg = match load(config) {
        Ok(cfg) => cfg,
        Err(out) => return out,
    };
    let archive_path = store::archive_path(&cfg);
    let dry_run = opts.dry_run;
    if dry_run {
        let main = if cfg.database.db_path.exists() {
            match crate::db::open_pool_no_migrate(&cfg.database.db_path).await {
                Ok(pool) => Some(pool),
                Err(e) => {
                    return CommandOutput::fail(74, format!("opening the main database: {e}"))
                }
            }
        } else {
            None
        };
        let report = import(main.as_ref(), &archive_path, file, &opts).await;
        if let Some(pool) = main {
            pool.close().await;
        }
        return CommandOutput::new(exit_code(&report), report_lines(&report, true));
    }

    let lock = match archive_lock(&archive_path) {
        Ok(lock) => lock,
        Err(out) => return out,
    };
    let main = match open_main(&cfg).await {
        Ok(pool) => pool,
        Err(out) => return out,
    };
    let report = import(Some(&main), &archive_path, file, &opts).await;
    main.close().await;
    let mut out = CommandOutput::new(exit_code(&report), report_lines(&report, false));
    let after_import = matches!(report.outcome, Outcome::Imported { .. });
    if after_import || matches!(report.outcome, Outcome::AlreadyImported { .. }) {
        match take_snapshot(&cfg, &archive_path, after_import).await {
            Ok(line) => out.lines.push(line),
            Err(e) => {
                out.lines.push(format!(
                    "WARNING: the import stands, but the archive's snapshot failed: {e} — run \
                     the same import again to take it (nothing is imported twice)"
                ));
                out.code = 74;
            }
        }
    }
    drop(lock);
    out
}

fn exit_code(report: &Report) -> i32 {
    match &report.outcome {
        Outcome::Refused(r) => refusal_exit_code(r),
        Outcome::Interrupted { .. } => 75,
        _ => 0,
    }
}

async fn take_snapshot(
    cfg: &AppConfig,
    archive_path: &Path,
    after_import: bool,
) -> anyhow::Result<String> {
    let pool = store::open_for_import(archive_path).await?;
    let outcome = snapshot_archive(
        &pool,
        archive_path,
        &cfg.backup.dir,
        keep_snapshots(cfg),
        after_import,
    )
    .await;
    pool.close().await;
    Ok(match outcome? {
        SnapshotOutcome::UpToDate => "snapshot: the newest archive snapshot is up to date".into(),
        SnapshotOutcome::Taken { report, pruned } => format!(
            "snapshot: {} ({} bytes, verified){}",
            report.path.display(),
            report.bytes,
            if pruned > 0 {
                format!("; {pruned} older archive snapshot(s) removed")
            } else {
                String::new()
            }
        ),
    })
}

/// The selection of `archive-find` / `archive-export`: a fiscal number, or days.
pub fn select(
    fiscal_id: Option<String>,
    from: Option<String>,
    to: Option<String>,
) -> Result<Query, String> {
    let day = |d: &str| {
        chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
            .map_err(|_| format!("{d:?} is not a day (YYYY-MM-DD)"))
    };
    match (fiscal_id, from, to) {
        (Some(id), None, None) => Ok(Query::FiscalId(id)),
        (None, Some(from), to) => {
            let to = to.unwrap_or_else(|| from.clone());
            if day(&from)? > day(&to)? {
                return Err("--from is after --to".into());
            }
            Ok(Query::Days { from, to })
        }
        _ => Err("give --fiscal-id, or --from (and --to)".into()),
    }
}

fn kind_filter(kind: Option<&str>) -> Result<Option<&'static str>, String> {
    match kind {
        None => Ok(None),
        Some(k) => Kind::from_name(&k.to_ascii_uppercase())
            .map(|k| Some(k.as_str()))
            .ok_or_else(|| {
                format!(
                    "{k:?} is not a kind ({})",
                    Kind::ALL.map(Kind::as_str).join(", ")
                )
            }),
    }
}

fn document_line(d: &ArchivedDocument) -> String {
    let mut line = format!(
        "#{} {} {} {} fiscal {}",
        d.doc_id,
        d.issued_at,
        d.kind,
        d.status,
        d.fiscal_id.as_deref().unwrap_or("-")
    );
    if let Some(code) = &d.offline_code {
        line.push_str(&format!(" offline {code}"));
    }
    if let Some(z) = d.z_number {
        line.push_str(&format!(" z {z}"));
    }
    if let Some(n) = d.local_number {
        line.push_str(&format!(" local {n}"));
    }
    if let Some(total) = d.total_kop {
        line.push_str(&format!(" total {total}"));
    }
    line.push_str(&format!(
        " sha256 {} answer {} source {} record {} run {}",
        hex_lower(&d.content_sha256),
        d.answer_kind,
        shown(&d.source_program, 64),
        d.source_record_id
            .as_deref()
            .map_or("-".into(), |r| shown(r, 64)),
        d.import_run_id
    ));
    line
}

/// Open the archive for a reading command; `Ok(None)` when there is none.
async fn open_reading(path: &Path) -> Result<Option<(sqlx::SqlitePool, i64)>, CommandOutput> {
    match store::open_for_reading(path).await {
        Ok(ReadOpen::Absent) => Ok(None),
        Ok(ReadOpen::Open { pool, schema }) => Ok(Some((pool, schema))),
        Err(r) => Err(CommandOutput::fail(74, format!("REFUSED {r}"))),
    }
}

/// `prro admin archive-find`.
pub async fn find_command(
    config: &Path,
    register_fn: &str,
    query: Query,
    kind: Option<&str>,
) -> CommandOutput {
    let cfg = match load(config) {
        Ok(cfg) => cfg,
        Err(out) => return out,
    };
    let kind = match kind_filter(kind) {
        Ok(kind) => kind,
        Err(e) => return CommandOutput::fail(64, e),
    };
    let path = store::archive_path(&cfg);
    let (pool, schema) = match open_reading(&path).await {
        Ok(Some(open)) => open,
        Ok(None) => {
            return CommandOutput::new(
                0,
                vec![
                    format!(
                        "archive: none at {} (nothing was imported yet)",
                        path.display()
                    ),
                    format!("found 0 documents of register {register_fn}"),
                ],
            )
        }
        Err(out) => return out,
    };
    let found = store::find(&pool, register_fn, &query, kind).await;
    pool.close().await;
    let found = match found {
        Ok(found) => found,
        Err(e) => return CommandOutput::fail(74, format!("reading the archive: {e}")),
    };
    let mut lines = vec![
        format!("archive: {} (schema {schema})", path.display()),
        format!("found {} documents of register {register_fn}", found.len()),
    ];
    lines.extend(found.iter().map(document_line));
    CommandOutput::new(0, lines)
}

/// A fiscal number as part of a file name.
fn file_part(text: &str) -> String {
    text.chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `prro admin archive-export`: the found documents' signed originals (`.p7s`), XML (`.xml`)
/// and the tax service's answers (`.answer.p7s`) into `dir`. Refuses before writing anything
/// when any of the files exists.
pub async fn export_command(
    config: &Path,
    register_fn: &str,
    query: Query,
    kind: Option<&str>,
    dir: &Path,
) -> CommandOutput {
    let cfg = match load(config) {
        Ok(cfg) => cfg,
        Err(out) => return out,
    };
    let kind = match kind_filter(kind) {
        Ok(kind) => kind,
        Err(e) => return CommandOutput::fail(64, e),
    };
    let path = store::archive_path(&cfg);
    let Some((pool, _)) = (match open_reading(&path).await {
        Ok(open) => open,
        Err(out) => return out,
    }) else {
        return CommandOutput::new(
            0,
            vec![
                format!(
                    "archive: none at {} (nothing was imported yet)",
                    path.display()
                ),
                "exported 0 documents".into(),
            ],
        );
    };
    let result = export(&pool, register_fn, &query, kind, dir).await;
    pool.close().await;
    result
}

async fn export(
    pool: &sqlx::SqlitePool,
    register_fn: &str,
    query: &Query,
    kind: Option<&str>,
    dir: &Path,
) -> CommandOutput {
    let found = match store::find(pool, register_fn, query, kind).await {
        Ok(found) => found,
        Err(e) => return CommandOutput::fail(74, format!("reading the archive: {e}")),
    };
    let base = |d: &ArchivedDocument| -> PathBuf {
        let stamp: String = d.issued_at.chars().filter(char::is_ascii_digit).collect();
        dir.join(format!(
            "{}_{stamp}_{}_{}_d{}",
            file_part(&d.register_fn),
            d.kind,
            d.fiscal_id.as_deref().map_or("none".into(), file_part),
            d.doc_id
        ))
    };
    let with = |p: &Path, ext: &str| -> PathBuf {
        let mut name = p.as_os_str().to_os_string();
        name.push(ext);
        PathBuf::from(name)
    };
    // Nothing is written when anything would be overwritten.
    for d in &found {
        for ext in [".p7s", ".xml", ".answer.p7s"] {
            let target = with(&base(d), ext);
            if target.exists() {
                return CommandOutput::fail(
                    73,
                    format!(
                        "REFUSED EXPORT_TARGET_EXISTS: {} exists — nothing was written (choose \
                         an empty directory)",
                        target.display()
                    ),
                );
            }
        }
    }
    if let Err(e) = std::fs::create_dir_all(dir) {
        return CommandOutput::fail(74, format!("creating {}: {e}", dir.display()));
    }
    let mut lines = vec![format!(
        "exporting {} documents of register {register_fn} to {}",
        found.len(),
        dir.display()
    )];
    let mut files = 0usize;
    for d in &found {
        let (signed, xml, answer) = match store::bytes_of(pool, d.doc_id).await {
            Ok(bytes) => bytes,
            Err(e) => return CommandOutput::fail(74, format!("reading the archive: {e}")),
        };
        let xml = xml.or_else(|| {
            signed
                .as_deref()
                .and_then(|s| prro_crypto::cms::signed_data::extract_econtent(s).ok())
        });
        let stem = base(d);
        let mut written = Vec::new();
        for (ext, bytes) in [(".p7s", signed), (".xml", xml), (".answer.p7s", answer)] {
            let Some(bytes) = bytes else { continue };
            let target = with(&stem, ext);
            let result = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes));
            if let Err(e) = result {
                lines.push(format!("FAILED writing {}: {e}", target.display()));
                return CommandOutput::new(74, lines);
            }
            files += 1;
            written.push(ext);
        }
        lines.push(format!(
            "#{} {} {} fiscal {} -> {} [{}]",
            d.doc_id,
            d.issued_at,
            d.kind,
            d.fiscal_id.as_deref().unwrap_or("-"),
            stem.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            written.join(" ")
        ));
    }
    lines.push(format!("exported {} documents: {files} files", found.len()));
    CommandOutput::new(0, lines)
}

/// The line `prro doctor` prints: the archive is reported, never fatal.
pub async fn doctor_line(cfg: &AppConfig) -> String {
    let path = store::archive_path(cfg);
    match store::open_for_reading(&path).await {
        Ok(ReadOpen::Absent) => format!(
            "[--]  archive: none yet at {} (nothing was imported)",
            path.display()
        ),
        Ok(ReadOpen::Open { pool, schema }) => {
            let totals = store::totals(&pool).await;
            pool.close().await;
            match totals {
                Ok((documents, registers, unfinished)) => format!(
                    "[OK]  archive: {}: {documents} documents of {registers} register(s), \
                     schema {schema}{}",
                    path.display(),
                    if unfinished > 0 {
                        format!(
                            "; {unfinished} import(s) cut off — run the same import again to \
                             resume"
                        )
                    } else {
                        String::new()
                    }
                ),
                Err(e) => format!(
                    "[WARN] archive: {} cannot be read: {e} — only the archive commands are \
                     affected",
                    path.display()
                ),
            }
        }
        Err(r) => format!(
            "[WARN] archive: {} — only the archive commands are affected",
            r.detail
        ),
    }
}

/// Check an archive snapshot before `restore-backup` changes anything.
pub async fn check_restore_snapshot(snapshot: &Path) -> Result<i64, String> {
    crate::db::restore::check_snapshot(snapshot, DatabaseKind::Archive)
        .await
        .map_err(|e| e.to_string())
}

/// The archive half of `prro admin restore-backup --archive <snapshot>`: under the process
/// lock (the service must be stopped, as for every restore) and the archive's own (no import
/// is running), the snapshot put in place of the configured archive.
pub async fn restore_command(config: &Path, snapshot: &Path) -> CommandOutput {
    let cfg = match load(config) {
        Ok(cfg) => cfg,
        Err(out) => return out,
    };
    let _lock = match crate::runtime::singleton::acquire(&cfg.database.db_path) {
        Ok(lock) => lock,
        Err(e) => return CommandOutput::fail(75, format!("restore-backup --archive: {e}")),
    };
    let _archive_lock = match archive_lock(&store::archive_path(&cfg)) {
        Ok(lock) => lock,
        Err(out) => return out,
    };
    let main = match crate::db::open_pool(&cfg.database.db_path).await {
        Ok(pool) => pool,
        Err(e) => return CommandOutput::fail(74, format!("opening the main database: {e}")),
    };
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let result = super::backup::restore(&cfg, &main, snapshot, &stamp).await;
    main.close().await;
    match result {
        Ok(r) => {
            let mut lines = vec![format!(
                "ADMIN_ARCHIVE_RESTORED OK from={} to={} schema={}",
                r.snapshot.display(),
                r.live.display(),
                r.schema_version
            )];
            for kept in &r.set_aside {
                lines.push(format!("  the previous file is kept as {}", kept.display()));
            }
            CommandOutput::new(0, lines)
        }
        Err(e) => CommandOutput::fail(74, format!("restore-backup --archive: {e}")),
    }
}
