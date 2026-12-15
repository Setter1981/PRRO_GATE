//! Backups of the archive — the gateway's third database kind.
//!
//! The archive changes only when an import adds documents, and it can be gigabytes: it is NOT
//! copied every hour with the main and secure databases (the supervisor's backup loop does
//! not know it). Instead the import command snapshots it right after a run that changed it —
//! the same verified, owner-only `VACUUM INTO` copy the hourly backups make
//! (`db::backup::snapshot`), into the same `[backup] dir`, named `archive-<UTC time>-<8 hex>.db`
//! — and keeps the newest `[archive] keep_snapshots` of them (default 2), never deleting one by
//! age (the hourly pruning only touches its own `main-` / `secure-` names). A file imported
//! again takes one only when none is as new as the archive's last change (an earlier snapshot
//! failed).
//!
//! `prro admin restore-backup --archive <snapshot>` puts one back through the same checked
//! restore as the other two (`db::restore`, kind `Archive`): checked first, the live file set
//! aside beside itself, never deleted.

use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use crate::config::AppConfig;
use crate::db::backup::{latest_snapshot, prune, snapshot, SnapshotReport};

/// The snapshot files' label.
pub const SNAPSHOT_LABEL: &str = "archive";

/// Archive snapshots never expire by age: only the newest `keep_snapshots` are kept.
const NO_AGE_LIMIT_DAYS: u64 = 365 * 1000;

/// The default number of archive snapshots kept.
pub const DEFAULT_KEEP_SNAPSHOTS: usize = 2;

/// How many archive snapshots are kept (at least one).
pub fn keep_snapshots(cfg: &AppConfig) -> usize {
    cfg.archive
        .keep_snapshots
        .unwrap_or(DEFAULT_KEEP_SNAPSHOTS)
        .max(1)
}

/// What a snapshot pass did.
#[derive(Debug, Clone)]
pub enum SnapshotOutcome {
    /// A snapshot newer than the archive's last change exists already.
    UpToDate,
    Taken {
        report: SnapshotReport,
        pruned: usize,
    },
}

/// Snapshot the archive into `backup_dir` — always when `after_import` (a run just completed),
/// else only when no snapshot is as new as its last completed import — then keep the newest
/// `keep`.
pub async fn snapshot_archive(
    pool: &SqlitePool,
    archive_path: &Path,
    backup_dir: &Path,
    keep: usize,
    after_import: bool,
) -> anyhow::Result<SnapshotOutcome> {
    if !after_import {
        let last_change = super::store::last_change(pool).await?;
        let newest = latest_snapshot(backup_dir, SNAPSHOT_LABEL).map(|(stamp, _)| stamp);
        let changed_at = last_change
            .and_then(|t| chrono::NaiveDateTime::parse_from_str(&t, "%Y-%m-%dT%H:%M:%SZ").ok());
        match (newest, changed_at) {
            (Some(newest), Some(changed)) if newest >= changed => {
                return Ok(SnapshotOutcome::UpToDate)
            }
            (Some(_), None) => return Ok(SnapshotOutcome::UpToDate),
            _ => {}
        }
    }
    std::fs::create_dir_all(backup_dir)?;
    let report = snapshot(pool, archive_path, backup_dir, SNAPSHOT_LABEL).await?;
    let pruned = prune(backup_dir, SNAPSHOT_LABEL, keep.max(1), NO_AGE_LIMIT_DAYS)?.deleted;
    Ok(SnapshotOutcome::Taken { report, pruned })
}

/// `prro admin restore-backup --archive <snapshot>`: put an archive snapshot in place of the
/// configured archive. The caller holds the process lock. One INFO row in the main database's
/// audit log.
pub async fn restore(
    cfg: &AppConfig,
    main: &SqlitePool,
    snapshot_path: &Path,
    stamp: &str,
) -> Result<crate::db::restore::Restored, String> {
    use crate::db::restore::{restore_one, DatabaseKind};
    let live: PathBuf = super::store::archive_path(cfg);
    let restored = restore_one(snapshot_path, &live, DatabaseKind::Archive, stamp)
        .await
        .map_err(|e| e.to_string())?;
    let payload = serde_json::json!({
        "archive_snapshot": snapshot_path.display().to_string(),
        "set_aside": restored
            .set_aside
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>(),
        "schema": restored.schema_version,
    })
    .to_string();
    crate::db::repositories::audit_log::append(
        main,
        "archive",
        "database",
        "ADMIN_ARCHIVE_RESTORED",
        crate::db::models::enums::Severity::Info,
        None,
        Some(&payload),
    )
    .await
    .map_err(|e| format!("the archive was restored, but its audit row failed: {e}"))?;
    Ok(restored)
}
