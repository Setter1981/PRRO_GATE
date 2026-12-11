//! The update's state file, next to the binary: `<program>.update-state.json`.
//!
//! Written ATOMICALLY at every step of an install and of a start-up after one (a temporary
//! file, `fsync`, rename over the old one, `fsync` of the folder on Unix), so a power loss at
//! any moment leaves either the previous state or the next — never half a file. The program
//! that starts next reads it BEFORE anything binds or any migration runs
//! ([`super::apply::on_start`]).
//!
//! An unreadable state file stops the start (fail closed): without it the program cannot
//! know whether it is a new version still to be confirmed or rolled back.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The state file's own schema.
pub const STATE_SCHEMA_VERSION: u32 = 1;

/// Where an install is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// (a) The service stopped taking requests and the ledger was found quiet. Nothing has
    /// been changed yet.
    Quiescing,
    /// (b) The pre-update backups of both databases are taken.
    BackedUp,
    /// (c) The new program passed its pre-flight against a copy of the backup.
    PreflightPassed,
    /// (d) The renames are under way; which of them was done is read from the files
    /// (`<program>.new` still there — not swapped; gone and `<program>.previous` there —
    /// swapped).
    Swapping,
    /// (d) The new program is in place; at its start it counts the attempt, migrates, checks
    /// and confirms — or the old program and database are put back.
    AwaitingConfirmation,
    /// (f) The new program came up and confirmed before it served anything. Terminal: from
    /// here on nothing restores the old database.
    Confirmed,
    /// (f) Rolling back (`db_restored` says whether the databases are back already).
    RollingBack,
    /// (f) The old program and the pre-update databases are back. Terminal.
    RolledBack,
    /// Nothing was swapped; the old program serves on (`last_result` says why). Terminal.
    NotInstalled,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Quiescing => "quiescing",
            Phase::BackedUp => "backed_up",
            Phase::PreflightPassed => "preflight_passed",
            Phase::Swapping => "swapping",
            Phase::AwaitingConfirmation => "awaiting_confirmation",
            Phase::Confirmed => "confirmed",
            Phase::RollingBack => "rolling_back",
            Phase::RolledBack => "rolled_back",
            Phase::NotInstalled => "not_installed",
        }
    }

    /// Nothing more to do at a start.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Phase::Confirmed | Phase::RolledBack | Phase::NotInstalled
        )
    }
}

/// The state file's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    pub schema_version: u32,
    pub phase: Phase,
    pub from_version: String,
    pub to_version: String,
    pub urgency: String,
    /// The verified package in the staging directory.
    pub package: Option<PathBuf>,
    /// The pre-update backups (what a rollback restores).
    pub backup_main: Option<PathBuf>,
    pub backup_secure: Option<PathBuf>,
    /// Where they are restored to.
    pub db_path: PathBuf,
    pub secure_db_path: PathBuf,
    /// Starts of the new program while it awaits confirmation.
    pub attempts: u32,
    /// A rollback has put the databases back already.
    pub db_restored: bool,
    /// The last thing that happened, in words.
    pub last_result: Option<String>,
    /// When this state was written (UTC, RFC 3339).
    pub updated_at: String,
}

/// The state file of the program at `exe`.
pub fn state_file_for(exe: &Path) -> PathBuf {
    with_suffix(exe, ".update-state.json")
}

/// `path` with `suffix` appended to its file name.
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Read the state file. `Ok(None)` — there is none (no update was ever started here).
pub fn load(path: &Path) -> std::io::Result<Option<UpdateState>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let state: UpdateState = serde_json::from_slice(&bytes).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}: {e}", path.display()),
        )
    })?;
    if state.schema_version != STATE_SCHEMA_VERSION {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{}: state schema {} is not {STATE_SCHEMA_VERSION}",
                path.display(),
                state.schema_version
            ),
        ));
    }
    Ok(Some(state))
}

/// Write the state file atomically (module docs). `updated_at` is set here.
pub fn store(path: &Path, state: &UpdateState) -> std::io::Result<()> {
    let mut state = state.clone();
    state.updated_at = chrono::Utc::now().to_rfc3339();
    let body = serde_json::to_vec_pretty(&state).map_err(std::io::Error::other)?;
    let tmp = with_suffix(path, ".tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    sync_dir_of(path);
    Ok(())
}

/// Make a rename in `path`'s folder durable (Unix; a no-op elsewhere, where the rename is
/// already journaled by NTFS).
pub fn sync_dir_of(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> UpdateState {
        UpdateState {
            schema_version: STATE_SCHEMA_VERSION,
            phase: Phase::BackedUp,
            from_version: "0.1.0".into(),
            to_version: "0.2.0".into(),
            urgency: "urgent".into(),
            package: Some("/s/p".into()),
            backup_main: Some("/s/m.db".into()),
            backup_secure: Some("/s/s.db".into()),
            db_path: "/d/m.db".into(),
            secure_db_path: "/d/s.db".into(),
            attempts: 0,
            db_restored: false,
            last_result: None,
            updated_at: String::new(),
        }
    }

    #[test]
    fn written_atomically_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file_for(&dir.path().join("prro"));
        assert_eq!(load(&path).unwrap(), None);
        store(&path, &sample()).unwrap();
        let back = load(&path).unwrap().unwrap();
        assert_eq!(back.phase, Phase::BackedUp);
        assert!(!back.updated_at.is_empty());
        assert!(
            !with_suffix(&path, ".tmp").exists(),
            "no temporary file left"
        );
        let mut next = back.clone();
        next.phase = Phase::Swapping;
        store(&path, &next).unwrap();
        assert_eq!(load(&path).unwrap().unwrap().phase, Phase::Swapping);
    }

    #[test]
    fn an_unreadable_state_file_is_an_error_not_an_absence() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file_for(&dir.path().join("prro"));
        std::fs::write(&path, b"{ half a fi").unwrap();
        assert!(load(&path).is_err());
        let mut s = serde_json::to_value(sample()).unwrap();
        s["schema_version"] = serde_json::json!(99);
        std::fs::write(&path, s.to_string()).unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn terminal_phases() {
        for p in [Phase::Confirmed, Phase::RolledBack, Phase::NotInstalled] {
            assert!(p.is_terminal());
        }
        for p in [
            Phase::Quiescing,
            Phase::BackedUp,
            Phase::PreflightPassed,
            Phase::Swapping,
            Phase::AwaitingConfirmation,
            Phase::RollingBack,
        ] {
            assert!(!p.is_terminal());
        }
    }
}
