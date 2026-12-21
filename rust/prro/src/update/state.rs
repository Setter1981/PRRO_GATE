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
//!
//! **FROZEN CROSS-VERSION CONTRACT (from U1 on; `tests` pin it with a golden file).** The file
//! is written by one version and read by another: after a crash in the middle of a rollback
//! the OLD program finishes from a file the NEW one wrote. So:
//! * every field and every phase name below keeps its name and meaning in every later
//!   version; a later version may only ADD fields (an older reader ignores them — a file with
//!   a NEWER `schema_version` is read as far as this version knows it) and may add phases
//!   only for steps BEFORE `swapping` (which no older program ever has to finish);
//! * a phase this program does not know, a `schema_version` of 0, or a file that is not
//!   JSON stops the start — fail closed, the operator decides; the phases a previous program
//!   needs to finish a rollback (`rolling_back`, `rolled_back`, `awaiting_confirmation`,
//!   `rollback_refused`) are all known to every version from U1 on.
//!
//! **Added after U1:** `failed_package` ([`FailedPackage`]) — the package that failed its
//! pre-flight or was rolled back, so the check does not take it again by itself. Written only
//! when there is one (a file without it reads as "none", and a file of U1's shape is written
//! back key for key); every field of it is optional on reading and `why` is open text, so no
//! content of it can make the state file unreadable. A U1 reader ignores the whole key.
//!
//! **Added after `failed_package`:** `rollback_retries` — a count, written only when a rollback
//! was left unfinished on a failure that may pass by itself (absent reads as none, and a file
//! without it is written back key for key). An older reader ignores the key; an older program
//! that rewrites the file drops it — the count is information only, nothing decides by it.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The state file's own schema (the version this program writes; it reads any later one as
/// far as it knows it — module docs).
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
    /// (d) The renames are under way; whether the new program is in place is read from the
    /// program itself: its SHA-256 against `package_sha256`.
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
    /// A rollback found documents in the live ledger the pre-update backup does not hold
    /// and REFUSED to restore it. No program starts until the operator decides.
    RollbackRefused,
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
            Phase::RollbackRefused => "rollback_refused",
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
    /// The package's SHA-256 (hex): an interrupted swap is decided by comparing the program
    /// in place with it. (Absent in no file written by U1; optional for robustness.)
    #[serde(default)]
    pub package_sha256: Option<String>,
    /// The release's `issued_at`: a later manifest issued before it is refused (replay).
    #[serde(default)]
    pub issued_at: Option<String>,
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
    /// ADDED after U1 (module docs): the package this gateway does not install again by
    /// itself. Set when a package fails its pre-flight or is rolled back; cleared when an
    /// install begins REPLACING the program — the swap — (a release with another package, or
    /// this one asked for once more by the operator); an install postponed or ended before the
    /// swap keeps it. Not written when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_package: Option<FailedPackage>,
    /// ADDED after `failed_package` (module docs): how many starts ended with a rollback not
    /// finished on a failure that may pass by itself — a file operation of putting the previous
    /// program back or of restoring a database (`apply::FailureKind::MayPass`) — each for the
    /// service manager to start the program again. Information only (the log, the
    /// `UPDATE_ROLLED_BACK` row): nothing decides by it — the service manager's restart schedule
    /// is the bound. `attempts` keeps its meaning (the starts of the new program while it awaits
    /// confirmation): a start that goes on with a rollback is not counted there. Not written
    /// when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_retries: Option<u32>,
}

/// Why a package is remembered as failed ([`FailedPackage::why`]). Open text, never a closed
/// list: a word a later version adds must not make this version's state file unreadable.
pub mod failure {
    /// The new program failed its pre-flight; nothing was swapped.
    pub const PREFLIGHT_FAILED: &str = "preflight_failed";
    /// The new program was swapped in, did not confirm, and was rolled back.
    pub const ROLLED_BACK: &str = "rolled_back";
}

/// A package that failed (state field `failed_package`). Every field defaults when missing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailedPackage {
    /// The package's SHA-256 (hex, as `package_sha256`): what the check compares.
    pub package_sha256: String,
    /// The release it was.
    pub version: String,
    /// [`failure`]: `preflight_failed` or `rolled_back`.
    pub why: String,
    /// What happened, in words (the reason recorded then).
    pub detail: String,
    /// When (UTC, RFC 3339).
    pub at: String,
}

impl FailedPackage {
    /// `why` in words, for the operator.
    pub fn why_in_words(&self) -> String {
        match self.why.as_str() {
            failure::PREFLIGHT_FAILED => "failed its pre-flight".to_string(),
            failure::ROLLED_BACK => "was rolled back after it did not come up".to_string(),
            other => format!("failed ({other})"),
        }
    }

    /// One line: which release, which package, what happened and when.
    pub fn summary(&self) -> String {
        format!(
            "{} (package SHA-256 {}…) {} at {}",
            self.version,
            self.package_sha256
                .get(..12)
                .unwrap_or(&self.package_sha256),
            self.why_in_words(),
            self.at
        )
    }
}

/// While an update is in one of these phases, a COMMAND that would change the databases is
/// refused (review R2-1): the program in place may still be rolled back, and a rollback puts
/// the pre-update databases back — whatever the command changed (a chain seed moved by an
/// offline-code request, a register taken online, a held document resolved, an operator added)
/// would be silently undone, behind what the tax service already holds.
pub fn refuses_writing_commands(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::Swapping | Phase::AwaitingConfirmation | Phase::RollingBack | Phase::RollbackRefused
    )
}

/// The update gate of the commands that take the database to change it — checked where they
/// take the process lock (`runtime::singleton::acquire` / `acquire_for_settings`), for the
/// program running the command. `Err` — the plain refusal to print. An unreadable state file
/// refuses too (fail closed).
pub fn writing_commands_gate() -> Result<(), String> {
    match std::env::current_exe() {
        Ok(exe) => gate_for(&exe),
        Err(_) => Ok(()),
    }
}

/// [`writing_commands_gate`] for the program at `exe`.
pub fn gate_for(exe: &Path) -> Result<(), String> {
    let path = state_file_for(exe);
    match load(&path) {
        Ok(None) => Ok(()),
        Ok(Some(st)) if refuses_writing_commands(st.phase) => Err(format!(
            "an update of this program is not finished (state `{}`, {} -> {}): commands that \
             change the database are refused until it is — a rollback would undo what they \
             change. See `prro admin update status`; {}",
            st.phase.as_str(),
            st.from_version,
            st.to_version,
            if st.phase == Phase::RollbackRefused {
                "the operator decides with `prro admin update resolve` \
                 (docs/operations/self-update.md)"
            } else {
                "start the service: the new program confirms itself or is rolled back \
                 (docs/operations/self-update.md)"
            }
        )),
        Ok(Some(_)) => Ok(()),
        Err(e) => Err(format!(
            "the update state file {} cannot be read ({e}); commands that change the database \
             are refused until it is fixed — see docs/operations/self-update.md",
            path.display()
        )),
    }
}

/// The state file of the program at `exe`.
pub fn state_file_for(exe: &Path) -> PathBuf {
    with_suffix(exe, ".update-state.json")
}

// `with_suffix` and `sync_dir_of`: in the shared release-trust crate (slice K1, the download
// uses them), re-exported here at their old paths.
pub use prro_release_trust::{sync_dir_of, with_suffix};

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
    // A NEWER schema is read as far as this version knows it (later versions only add
    // fields — module docs); 0 is no schema at all.
    if state.schema_version == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}: state schema 0", path.display()),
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
            package_sha256: Some("ab".repeat(32)),
            issued_at: Some("2026-12-11T18:00:00Z".into()),
            backup_main: Some("/s/m.db".into()),
            backup_secure: Some("/s/s.db".into()),
            db_path: "/d/m.db".into(),
            secure_db_path: "/d/s.db".into(),
            attempts: 0,
            db_restored: false,
            last_result: None,
            updated_at: String::new(),
            failed_package: None,
            rollback_retries: None,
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
        s["schema_version"] = serde_json::json!(0);
        std::fs::write(&path, s.to_string()).unwrap();
        assert!(load(&path).is_err());
        // A phase this version does not know: fail closed.
        let mut s = serde_json::to_value(sample()).unwrap();
        s["phase"] = serde_json::json!("a_phase_from_the_future");
        std::fs::write(&path, s.to_string()).unwrap();
        assert!(load(&path).is_err());
    }

    /// A state file that is there but cannot be read (here: a folder in its place) is an
    /// error — never "no update was started here" — and the commands that change the
    /// database are refused over it (fail closed).
    #[test]
    fn a_state_file_that_cannot_be_read_is_an_error_not_an_absence() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("prro");
        std::fs::create_dir(state_file_for(&exe)).unwrap();
        assert!(load(&state_file_for(&exe)).is_err());
        assert!(gate_for(&exe).is_err());
    }

    /// The file a NEWER version writes (a higher schema, fields this one does not know) is
    /// read as far as this version knows it — so an old program can finish a rollback the
    /// new one started.
    #[test]
    fn a_newer_schema_with_more_fields_is_read_as_far_as_known() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_file_for(&dir.path().join("prro"));
        let mut s = serde_json::to_value(sample()).unwrap();
        s["schema_version"] = serde_json::json!(7);
        s["phase"] = serde_json::json!("rolling_back");
        s["a_field_of_version_7"] = serde_json::json!({"x": 1});
        std::fs::write(&path, s.to_string()).unwrap();
        let st = load(&path).unwrap().unwrap();
        assert_eq!(st.phase, Phase::RollingBack);
        assert_eq!(st.backup_main, Some("/s/m.db".into()));
    }

    /// GOLDEN FILE — the U1 state file, frozen (module docs). Changing a field name, a phase
    /// name or a field's meaning breaks the version that must read it; this must not change.
    const GOLDEN_U1: &str = r#"{
  "schema_version": 1,
  "phase": "awaiting_confirmation",
  "from_version": "0.1.0",
  "to_version": "0.2.0",
  "urgency": "urgent",
  "package": "/s/prro-0.2.0.pkg",
  "package_sha256": "abababababababababababababababababababababababababababababababab",
  "issued_at": "2026-12-11T18:00:00Z",
  "backup_main": "/s/pre-update/main.db",
  "backup_secure": "/s/pre-update/secure.db",
  "db_path": "/d/main.db",
  "secure_db_path": "/d/secure.db",
  "attempts": 2,
  "db_restored": false,
  "last_result": "0.2.0 is in place; it confirms at its start",
  "updated_at": "2026-12-11T18:05:00+00:00"
}"#;

    #[test]
    fn the_state_file_contract_is_frozen() {
        let st: UpdateState = serde_json::from_str(GOLDEN_U1).unwrap();
        assert_eq!(st.phase, Phase::AwaitingConfirmation);
        assert_eq!(st.attempts, 2);
        assert_eq!(st.backup_secure, Some("/s/pre-update/secure.db".into()));
        // What this version writes is exactly the golden file, key for key.
        assert_eq!(
            serde_json::to_value(&st).unwrap(),
            serde_json::from_str::<serde_json::Value>(GOLDEN_U1).unwrap()
        );
        // Every phase name, frozen.
        let names = [
            (Phase::Quiescing, "quiescing"),
            (Phase::BackedUp, "backed_up"),
            (Phase::PreflightPassed, "preflight_passed"),
            (Phase::Swapping, "swapping"),
            (Phase::AwaitingConfirmation, "awaiting_confirmation"),
            (Phase::Confirmed, "confirmed"),
            (Phase::RollingBack, "rolling_back"),
            (Phase::RolledBack, "rolled_back"),
            (Phase::NotInstalled, "not_installed"),
            (Phase::RollbackRefused, "rollback_refused"),
        ];
        for (phase, name) in names {
            assert_eq!(
                serde_json::to_value(phase).unwrap(),
                serde_json::json!(name)
            );
            assert_eq!(phase.as_str(), name);
        }
        // A U1 file carries no failed package, and gets none written into it.
        assert_eq!(st.failed_package, None);
    }

    /// GOLDEN FILE — a state file with the field added after U1, `failed_package`, frozen
    /// like the U1 one: its name, its fields' names and meaning, and the two words of `why`.
    const GOLDEN_FAILED_PACKAGE: &str = r#"{
  "schema_version": 1,
  "phase": "not_installed",
  "from_version": "0.1.0",
  "to_version": "0.2.0",
  "urgency": "urgent",
  "package": "/s/prro-0.2.0.pkg",
  "package_sha256": "abababababababababababababababababababababababababababababababab",
  "issued_at": "2026-12-11T18:00:00Z",
  "backup_main": "/s/pre-update/main.db",
  "backup_secure": "/s/pre-update/secure.db",
  "db_path": "/d/main.db",
  "secure_db_path": "/d/secure.db",
  "attempts": 0,
  "db_restored": false,
  "last_result": "the new program's pre-flight failed: exit 3",
  "updated_at": "2026-12-11T18:05:00+00:00",
  "failed_package": {
    "package_sha256": "abababababababababababababababababababababababababababababababab",
    "version": "0.2.0",
    "why": "preflight_failed",
    "detail": "the new program's pre-flight failed: exit 3",
    "at": "2026-12-11T18:05:00+00:00"
  }
}"#;

    /// The U1 reader, as it shipped (commit 9414cec2: the same fields, and no
    /// `deny_unknown_fields`) — the program a rollback may have to finish with.
    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct ReaderOfU1 {
        schema_version: u32,
        phase: Phase,
        from_version: String,
        to_version: String,
        urgency: String,
        package: Option<PathBuf>,
        #[serde(default)]
        package_sha256: Option<String>,
        #[serde(default)]
        issued_at: Option<String>,
        backup_main: Option<PathBuf>,
        backup_secure: Option<PathBuf>,
        db_path: PathBuf,
        secure_db_path: PathBuf,
        attempts: u32,
        db_restored: bool,
        last_result: Option<String>,
        updated_at: String,
    }

    /// The field added after U1 keeps the contract: this version reads it and writes it back
    /// key for key; the U1 reader reads the same file (it ignores the key); a later version's
    /// additions INSIDE it (a field, a new word for `why`) or a part of it missing never make
    /// the file unreadable; and `why`'s two words are frozen.
    #[test]
    fn the_failed_package_field_keeps_the_contract() {
        let st: UpdateState = serde_json::from_str(GOLDEN_FAILED_PACKAGE).unwrap();
        let failed = st.failed_package.clone().expect("the failed package");
        assert_eq!(failed.package_sha256, "ab".repeat(32));
        assert_eq!(failed.version, "0.2.0");
        assert_eq!(failed.why, failure::PREFLIGHT_FAILED);
        assert_eq!(failed.at, "2026-12-11T18:05:00+00:00");
        assert_eq!(
            serde_json::to_value(&st).unwrap(),
            serde_json::from_str::<serde_json::Value>(GOLDEN_FAILED_PACKAGE).unwrap()
        );
        assert_eq!(failure::PREFLIGHT_FAILED, "preflight_failed");
        assert_eq!(failure::ROLLED_BACK, "rolled_back");

        let old: ReaderOfU1 = serde_json::from_str(GOLDEN_FAILED_PACKAGE).unwrap();
        assert_eq!(old.phase, Phase::NotInstalled);
        assert_eq!(old.backup_main, Some("/s/pre-update/main.db".into()));

        let dir = tempfile::tempdir().unwrap();
        let path = state_file_for(&dir.path().join("prro"));
        let mut later = serde_json::from_str::<serde_json::Value>(GOLDEN_FAILED_PACKAGE).unwrap();
        later["failed_package"]["a_later_field"] = serde_json::json!([1, 2]);
        later["failed_package"]["why"] = serde_json::json!("a_reason_from_the_future");
        std::fs::write(&path, later.to_string()).unwrap();
        let read = load(&path).unwrap().unwrap().failed_package.unwrap();
        assert_eq!(read.why, "a_reason_from_the_future");
        assert_eq!(read.package_sha256, "ab".repeat(32));
        std::fs::write(
            &path,
            serde_json::json!({
                "schema_version": 1, "phase": "rolled_back", "from_version": "0.1.0",
                "to_version": "0.2.0", "urgency": "urgent", "package": null,
                "backup_main": null, "backup_secure": null, "db_path": "/d/m.db",
                "secure_db_path": "/d/s.db", "attempts": 4, "db_restored": true,
                "last_result": null, "updated_at": "",
                "failed_package": {"package_sha256": "cd"},
            })
            .to_string(),
        )
        .unwrap();
        let partial = load(&path).unwrap().unwrap().failed_package.unwrap();
        assert_eq!(partial.package_sha256, "cd");
        assert_eq!(partial.why, "");
        // An explicit `null` is no failed package, and is not written back.
        let mut none = serde_json::from_str::<serde_json::Value>(GOLDEN_U1).unwrap();
        none["failed_package"] = serde_json::Value::Null;
        let st: UpdateState = serde_json::from_value(none).unwrap();
        assert_eq!(st.failed_package, None);
        assert_eq!(
            serde_json::to_value(&st).unwrap(),
            serde_json::from_str::<serde_json::Value>(GOLDEN_U1).unwrap()
        );
    }

    /// The field added after `failed_package`, `rollback_retries`, keeps the contract both ways:
    /// this version reads it and writes it back key for key; the U1 reader (no
    /// `deny_unknown_fields`) reads the same file; a file without it reads as none and is
    /// written back without it (the golden files above stay what they are).
    #[test]
    fn the_rollback_retries_field_keeps_the_contract() {
        let mut with = serde_json::from_str::<serde_json::Value>(GOLDEN_FAILED_PACKAGE).unwrap();
        with["phase"] = serde_json::json!("rolling_back");
        with["db_restored"] = serde_json::json!(true);
        with["rollback_retries"] = serde_json::json!(2);
        let st: UpdateState = serde_json::from_value(with.clone()).unwrap();
        assert_eq!(st.rollback_retries, Some(2));
        assert_eq!(st.phase, Phase::RollingBack);
        assert_eq!(serde_json::to_value(&st).unwrap(), with);

        let old: ReaderOfU1 = serde_json::from_value(with).unwrap();
        assert_eq!(old.phase, Phase::RollingBack);
        assert!(old.db_restored);

        for golden in [GOLDEN_U1, GOLDEN_FAILED_PACKAGE] {
            let st: UpdateState = serde_json::from_str(golden).unwrap();
            assert_eq!(st.rollback_retries, None);
            assert_eq!(
                serde_json::to_value(&st).unwrap(),
                serde_json::from_str::<serde_json::Value>(golden).unwrap()
            );
        }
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
            Phase::RollbackRefused,
        ] {
            assert!(!p.is_terminal());
        }
    }
}
