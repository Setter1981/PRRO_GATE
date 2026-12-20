//! Restoring the gateway's databases from snapshots made by [`super::backup`].
//!
//! The runbook's manual procedure (stop the service, check the snapshot, set the live files
//! aside, copy the snapshot in) as one operation that cannot be half-done by hand:
//!
//! * a snapshot is put in place only after it has been checked — it opens, its integrity
//!   check says `ok`, it is a gateway database of the right kind (the main one is not put
//!   where the secure one goes), and its schema is not NEWER than this program knows (an
//!   older one is fine: it is migrated forward when the service starts);
//! * **nothing is deleted** — the live file is renamed beside itself to
//!   `<name>.before-restore-<stamp>` and its `-wal` / `-shm` companions go with it under
//!   THAT name (`<name>.before-restore-<stamp>-wal`), so what is set aside is a complete
//!   database that opens as it is. That matters: a gateway that was stopped, even
//!   gracefully, can leave its last committed writes in the `-wal` file only;
//! * the caller holds the process lock (`prro admin restore-backup`), so no service is
//!   working on the files.
//!
//! What this cannot know is whether the snapshot is BEHIND the tax service — that is the
//! boot tip-guard's job when the service starts again (`BACKUP_RESTORE_RUNBOOK.md` §2-3):
//! a register restored to an older state than the service holds comes up `BLOCKED`.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use thiserror::Error;

/// Which of the gateway's two databases a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseKind {
    Main,
    Secure,
}

impl DatabaseKind {
    /// A table only this kind of database has.
    fn marker_table(self) -> &'static str {
        match self {
            DatabaseKind::Main => "fiscal_documents",
            DatabaseKind::Secure => "operators",
        }
    }

    /// The newest schema version this program knows for this kind.
    pub fn known_schema_version(self) -> i64 {
        let migrator = match self {
            DatabaseKind::Main => sqlx::migrate!("./migrations"),
            DatabaseKind::Secure => sqlx::migrate!("./migrations_secure"),
        };
        migrator.iter().map(|m| m.version).max().unwrap_or(0)
    }

    fn name(self) -> &'static str {
        match self {
            DatabaseKind::Main => "main",
            DatabaseKind::Secure => "secure",
        }
    }
}

#[derive(Debug, Error)]
pub enum RestoreError {
    #[error("snapshot {0} does not exist")]
    SnapshotMissing(PathBuf),
    #[error("snapshot {0} is not an intact SQLite database (integrity check failed)")]
    SnapshotNotIntact(PathBuf),
    #[error("snapshot {path} is not a {kind} database of the gateway")]
    WrongDatabase { path: PathBuf, kind: &'static str },
    #[error(
        "snapshot {path} was made by a newer version of the gateway (schema {snapshot}, this \
         program knows {known}) — restore it with that version"
    )]
    SnapshotNewerThanThisProgram {
        path: PathBuf,
        snapshot: i64,
        known: i64,
    },
    #[error("snapshot and live database are the same file: {0}")]
    SnapshotIsTheLiveFile(PathBuf),
    #[error(
        "{0} already exists - nothing was changed (a file set aside earlier is never replaced)"
    )]
    SetAsideNameTaken(PathBuf),
    #[error("{what} {path}: {source}")]
    Io {
        what: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("reading snapshot {path}: {source}")]
    Read { path: PathBuf, source: sqlx::Error },
    #[error("restricting access to {path}: {detail}")]
    Permissions { path: PathBuf, detail: String },
}

/// One database put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub kind: DatabaseKind,
    pub snapshot: PathBuf,
    pub live: PathBuf,
    /// The snapshot's schema version.
    pub schema_version: i64,
    /// Where the live files that were there went (the database and any companions).
    pub set_aside: Vec<PathBuf>,
}

/// Check that `snapshot` can be restored as a `kind` database; returns its schema version.
pub async fn check_snapshot(snapshot: &Path, kind: DatabaseKind) -> Result<i64, RestoreError> {
    if !snapshot.is_file() {
        return Err(RestoreError::SnapshotMissing(snapshot.to_path_buf()));
    }
    let intact = super::backup::verify_snapshot(snapshot)
        .await
        .unwrap_or(false);
    if !intact {
        return Err(RestoreError::SnapshotNotIntact(snapshot.to_path_buf()));
    }
    let read = |source| RestoreError::Read {
        path: snapshot.to_path_buf(),
        source,
    };
    let url = format!("sqlite:{}?mode=ro", snapshot.display());
    let options = SqliteConnectOptions::from_str(&url).map_err(read)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(read)?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN (?, '_sqlx_migrations')",
    )
    .bind(kind.marker_table())
    .fetch_all(&pool)
    .await
    .map_err(read)?;
    let version: Option<i64> = if tables.len() == 2 {
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success = 1")
            .fetch_one(&pool)
            .await
            .map_err(read)?
    } else {
        None
    };
    pool.close().await;
    let Some(version) = version else {
        return Err(RestoreError::WrongDatabase {
            path: snapshot.to_path_buf(),
            kind: kind.name(),
        });
    };
    let known = kind.known_schema_version();
    if version > known {
        return Err(RestoreError::SnapshotNewerThanThisProgram {
            path: snapshot.to_path_buf(),
            snapshot: version,
            known,
        });
    }
    Ok(version)
}

/// Put `snapshot` in place of the live database `live` of the given kind.
///
/// The live file is renamed to `<name>.before-restore-<stamp>` and its `-wal` / `-shm`
/// companions to that name plus their suffix — together a database that opens as it is.
/// Nothing is deleted, and nothing set aside earlier is replaced. The caller holds the
/// process lock.
pub async fn restore_one(
    snapshot: &Path,
    live: &Path,
    kind: DatabaseKind,
    stamp: &str,
) -> Result<Restored, RestoreError> {
    // Before the live database is opened even for reading.
    if let (Ok(a), Ok(b)) = (snapshot.canonicalize(), live.canonicalize()) {
        if a == b {
            return Err(RestoreError::SnapshotIsTheLiveFile(live.to_path_buf()));
        }
    }
    let schema_version = check_snapshot(snapshot, kind).await?;

    let kept_database = with_suffix(live, &format!(".before-restore-{stamp}"));
    let moves: Vec<(PathBuf, PathBuf)> = ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| {
            (
                with_suffix(live, suffix),
                with_suffix(&kept_database, suffix),
            )
        })
        .collect();
    // All the names are free before anything moves.
    if let Some((_, taken)) = moves.iter().find(|(_, kept)| kept.exists()) {
        return Err(RestoreError::SetAsideNameTaken(taken.clone()));
    }
    let mut set_aside = Vec::new();
    for (current, kept) in moves {
        let moved = move_aside(&current, &kept).map_err(|source| RestoreError::Io {
            what: "setting aside",
            path: current.clone(),
            source,
        })?;
        if moved {
            set_aside.push(kept);
        }
    }
    if let Some(parent) = live.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|source| RestoreError::Io {
            what: "creating the folder of",
            path: live.to_path_buf(),
            source,
        })?;
    }
    // Copied under a temporary name and renamed into place: a copy that fails half-way (no
    // room) never leaves half a database under the live name — the name stays free, and a
    // start after an update that did not finish refuses over it, naming what was set aside
    // (`update::apply::databases_present`).
    let incoming = with_suffix(live, ".restoring");
    let copied = std::fs::copy(snapshot, &incoming).and_then(|_| std::fs::rename(&incoming, live));
    if let Err(source) = copied {
        let _ = std::fs::remove_file(&incoming);
        return Err(RestoreError::Io {
            what: "copying the snapshot to",
            path: live.to_path_buf(),
            source,
        });
    }
    super::set_owner_only_perms(live).map_err(|e| RestoreError::Permissions {
        path: live.to_path_buf(),
        detail: e.to_string(),
    })?;
    Ok(Restored {
        kind,
        snapshot: snapshot.to_path_buf(),
        live: live.to_path_buf(),
        schema_version,
        set_aside,
    })
}

/// Rename `current` to `kept`. `Ok(true)` — moved; `Ok(false)` — there was nothing under the
/// name `current`.
///
/// Not "look, then rename": a `-wal` / `-shm` companion can vanish between the look and the
/// rename. Closing a pool is not a barrier for the database's files — a connection that was
/// reading the live database a moment ago (the checks before a rollback) may still be closing
/// in the background, and SQLite removes the companions when the last connection goes (seen
/// 2026-12-20 on a loaded machine: the companion was there at the look and gone at the
/// rename). Then its content is already in the main file, which is set aside whole — nothing
/// is lost, and it is not a failure: a failure here would leave the live name empty with the
/// snapshot not yet copied. So the rename itself is the look: "no such file" for a `current`
/// that is indeed not there is "nothing to set aside"; any other failure is an error.
fn move_aside(current: &Path, kept: &Path) -> std::io::Result<bool> {
    match std::fs::rename(current, kept) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !current.exists() => Ok(false),
        Err(e) => Err(e),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::move_aside;

    /// A companion that is not there (never was, or SQLite removed it between the caller's
    /// look and the rename) is "nothing to set aside", not a failure.
    #[test]
    fn a_name_with_nothing_under_it_is_not_a_failure_to_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let (current, kept) = (dir.path().join("main.db-wal"), dir.path().join("kept-wal"));
        assert!(matches!(move_aside(&current, &kept), Ok(false)));
        assert!(!kept.exists(), "nothing appears under the set-aside name");
    }

    #[test]
    fn a_file_under_the_name_is_moved_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (current, kept) = (dir.path().join("main.db"), dir.path().join("kept"));
        std::fs::write(&current, b"ledger").unwrap();
        assert!(matches!(move_aside(&current, &kept), Ok(true)));
        assert!(!current.exists());
        assert_eq!(std::fs::read(&kept).unwrap(), b"ledger");
    }

    /// "No such file" is forgiven only when the file to move is really not there: a rename
    /// that fails for the place it goes to (no such folder) reports the same kind of error and
    /// stays a failure — the file was NOT set aside.
    #[test]
    fn a_file_that_is_there_and_could_not_be_moved_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("main.db");
        std::fs::write(&current, b"ledger").unwrap();
        let kept = dir.path().join("no-such-folder").join("kept");
        let err = move_aside(&current, &kept).expect_err("the rename cannot succeed");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(&current).unwrap(), b"ledger");
    }
}
