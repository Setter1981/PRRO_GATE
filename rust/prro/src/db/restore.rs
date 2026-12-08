//! Restoring the gateway's databases from snapshots made by [`super::backup`].
//!
//! The runbook's manual procedure (stop the service, check the snapshot, set the live files
//! aside, copy the snapshot in) as one operation that cannot be half-done by hand:
//!
//! * a snapshot is put in place only after it has been checked — it opens, its integrity
//!   check says `ok`, it is a gateway database of the right kind (the main one is not put
//!   where the secure one goes), and its schema is not NEWER than this program knows (an
//!   older one is fine: it is migrated forward when the service starts);
//! * **nothing is deleted** — the live file and its `-wal` / `-shm` companions are renamed
//!   beside themselves (`….before-restore-<stamp>`), so the step can be undone by hand;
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
    fn known_schema_version(self) -> i64 {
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
/// The live file and its `-wal` / `-shm` companions are renamed to
/// `<name>.before-restore-<stamp>`; nothing is deleted. The caller holds the process lock.
pub async fn restore_one(
    snapshot: &Path,
    live: &Path,
    kind: DatabaseKind,
    stamp: &str,
) -> Result<Restored, RestoreError> {
    let schema_version = check_snapshot(snapshot, kind).await?;
    if let (Ok(a), Ok(b)) = (snapshot.canonicalize(), live.canonicalize()) {
        if a == b {
            return Err(RestoreError::SnapshotIsTheLiveFile(live.to_path_buf()));
        }
    }

    let mut set_aside = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let current = with_suffix(live, suffix);
        if current.exists() {
            let kept = with_suffix(live, &format!("{suffix}.before-restore-{stamp}"));
            std::fs::rename(&current, &kept).map_err(|source| RestoreError::Io {
                what: "setting aside",
                path: current.clone(),
                source,
            })?;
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
    std::fs::copy(snapshot, live).map_err(|source| RestoreError::Io {
        what: "copying the snapshot to",
        path: live.to_path_buf(),
        source,
    })?;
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}
