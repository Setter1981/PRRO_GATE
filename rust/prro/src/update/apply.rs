//! Installing a staged package, and the start-up that follows it.
//!
//! **The install** ([`install`]) runs after the service has stopped serving — the
//! supervisor's own graceful stop (invariant #9: the ingress stopped taking requests, every
//! write path and loop was joined under the shutdown grace). Each step is written to the
//! state file BEFORE it is taken and audited:
//!
//! * (a) take the process lock (nobody else on the databases) and look again: the same
//!   [`decide`] over the ledger — a document resting in a pre-sign state or SENDING, an
//!   active delivery reservation, a re-issue between its abort and its offline receipt, or (for
//!   a normal release) a shift not closed, and nothing is installed;
//! * (b) back up both databases (`db::backup::snapshot`: `VACUUM INTO`, verified);
//! * (c) **pre-flight**: the NEW program runs `update-preflight` as a child against COPIES of
//!   the backups, bounded by a timeout ([`run_preflight_child`]). It cannot start, it times
//!   out, it fails, or it reports another version → the package is discarded, the state says
//!   why and remembers the package (`failed_package`: the check does not take it again by
//!   itself), and the caller serves again on the old program. Nothing was swapped;
//! * (d) swap: the new program is copied beside the current one as `<program>.new`, then the
//!   current one is kept as `<program>.previous` (Unix: a hard link, the rename over it is
//!   atomic; Windows: a rename — a running program can be renamed, not overwritten) and
//!   `<program>.new` is renamed into its place. State: `awaiting_confirmation`.
//!
//! **The start** ([`on_start`]), BEFORE anything binds or any migration runs:
//! an interrupted install before the swap is closed as `not_installed`; an interrupted swap
//! is decided from the files (`.new` still there — not swapped; gone — swapped); a program
//! awaiting confirmation counts the attempt and, over [`MAX_START_ATTEMPTS`], rolls back.
//! After the core has started (migrations, integrity), [`confirm`] writes `confirmed` —
//! before the first request is served or the boot reconciliation runs. A start that fails
//! before that rolls back ([`rollback`]): the pre-update backups are put back as the
//! databases (the live files are set aside, never deleted), the previous program back by
//! rename, state `rolled_back` (the package remembered as failed), a CRITICAL audit row.
//! Nothing after `confirmed` ever restores the old database.
//!
//! Where an update has just become terminal (not installed, confirmed, rolled back) the
//! pre-update backups beyond the newest [`KEEP_PRE_UPDATE_BACKUPS`] of each database are
//! removed — never one the state file names ([`prune_pre_update_backups`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use super::decision::{decide, read_ledger, Snapshot};
use super::manifest::{verify_package, Release, Version};
use super::preflight::Verdict;
use super::state::{
    self, failure, with_suffix, FailedPackage, Phase, UpdateState, STATE_SCHEMA_VERSION,
};
use super::{audit, events};
use crate::db::models::enums::Severity;

/// Starts of a new program that may fail to confirm before it is rolled back.
pub const MAX_START_ATTEMPTS: u32 = 3;
/// Pre-update backups kept of each database (one of each per install): the newest — and, at
/// any age, the ones the state file names ([`prune_pre_update_backups`]).
pub const KEEP_PRE_UPDATE_BACKUPS: usize = 3;
/// How long the install waits for the stopped service to let go of the database.
pub const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Where everything is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The program the service starts (`prro.exe`).
    pub exe: PathBuf,
    pub staging_dir: PathBuf,
    pub db_path: PathBuf,
    pub secure_db_path: PathBuf,
}

impl Layout {
    /// The running program's layout under `cfg`.
    pub fn for_running_program(cfg: &crate::config::AppConfig) -> std::io::Result<Self> {
        Ok(Self::for_program(cfg, std::env::current_exe()?))
    }

    /// The layout of the program at `exe` under `cfg`.
    pub fn for_program(cfg: &crate::config::AppConfig, exe: PathBuf) -> Self {
        Self {
            exe,
            staging_dir: cfg.updates.staging_dir_for(&cfg.database.db_path),
            db_path: cfg.database.db_path.clone(),
            secure_db_path: cfg.database.secure_db_path.clone(),
        }
    }

    pub fn state_file(&self) -> PathBuf {
        state::state_file_for(&self.exe)
    }
    /// The program before the last swap.
    pub fn previous(&self) -> PathBuf {
        with_suffix(&self.exe, ".previous")
    }
    /// The new program on its way into place — and where its pre-flight runs from. It keeps
    /// the program's extension (`prro.new.exe` beside `prro.exe`), so it is executed as what
    /// it is on Windows too.
    pub fn incoming(&self) -> PathBuf {
        match (self.exe.file_stem(), self.exe.extension()) {
            (Some(stem), Some(ext)) => {
                let mut name = stem.to_os_string();
                name.push(".new.");
                name.push(ext);
                self.exe.with_file_name(name)
            }
            _ => with_suffix(&self.exe, ".new"),
        }
    }
    /// A new program that was rolled back.
    pub fn failed(&self) -> PathBuf {
        with_suffix(&self.exe, ".failed")
    }
    /// Where the pre-update backups are kept.
    pub fn backups_dir(&self) -> PathBuf {
        self.staging_dir.join("pre-update")
    }
}

/// A verified package waiting in the staging directory, and what its manifest's second
/// signature showed when it was staged — the operator's and the loop's `install` ask
/// [`super::second_signature::may_install`] of it before anything is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub release: Release,
    pub package: PathBuf,
    pub second_signature: super::second_signature::SecondSignature,
}

/// A step boundary of the install (the test seam [`InstallOptions::interrupt_after`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Quiesced,
    BackedUp,
    PreflightPassed,
    /// Between the two renames of the swap.
    MovedCurrent,
    Swapped,
}

/// How to install.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// The config the service runs with (the pre-flight reads it as the new version would).
    pub config_path: PathBuf,
    pub preflight_timeout: Duration,
    /// The running version.
    pub from_version: Version,
    /// TEST SEAM: return right after this step, leaving the files and the state file
    /// exactly as a power loss there would. Production passes `None`.
    pub interrupt_after: Option<Step>,
}

/// How an install ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The new program is in place: hand over to it.
    Swapped,
    /// Nothing was swapped; serve again on this program. The reason, in words.
    NotInstalled(String),
    /// Stopped by the test seam.
    Interrupted(Step),
}

fn base_state(layout: &Layout, staged: &Staged, from: Version) -> UpdateState {
    UpdateState {
        schema_version: STATE_SCHEMA_VERSION,
        phase: Phase::Quiescing,
        from_version: from.to_string(),
        to_version: staged.release.version.to_string(),
        urgency: staged.release.urgency.as_str().to_string(),
        package: Some(staged.package.clone()),
        package_sha256: Some(super::manifest::to_hex(&staged.release.package_sha256)),
        issued_at: Some(staged.release.issued_at.clone()),
        backup_main: None,
        backup_secure: None,
        db_path: layout.db_path.clone(),
        secure_db_path: layout.secure_db_path.clone(),
        attempts: 0,
        db_restored: false,
        last_result: None,
        updated_at: String::new(),
        // A failed package stays remembered until an install begins REPLACING the program (the
        // swap clears it): an install the rules postpone, or one that ends before the swap, has
        // not given it its one more attempt (review 2026-12-20) — the ordinary check still does
        // not take it by itself. Should the attempt fail, it is remembered again.
        failed_package: state::load(&layout.state_file())
            .ok()
            .flatten()
            .and_then(|s| s.failed_package),
        rollback_retries: None,
    }
}

/// Take the process lock, waiting up to `wait` for its holder to let go.
pub async fn lock_patiently(
    db_path: &Path,
    wait: Duration,
) -> anyhow::Result<crate::runtime::singleton::PidLock> {
    let deadline = Instant::now() + wait;
    loop {
        match crate::runtime::singleton::acquire_without_update_gate(db_path) {
            Ok(lock) => return Ok(lock),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

/// Install `staged` (module docs). The service must have stopped serving.
pub async fn install(layout: &Layout, staged: &Staged, opts: &InstallOptions) -> InstallOutcome {
    let lock = match lock_patiently(&layout.db_path, LOCK_WAIT).await {
        Ok(lock) => lock,
        Err(e) => {
            return InstallOutcome::NotInstalled(format!(
                "the database is still in use ({e:#}); nothing was changed"
            ))
        }
    };
    let pools = async {
        let main = crate::db::open_pool_no_migrate(&layout.db_path).await?;
        let secure = crate::db::open_secure_pool_no_migrate(&layout.secure_db_path).await?;
        anyhow::Ok((main, secure))
    };
    let (main, secure) = match pools.await {
        Ok(p) => p,
        Err(e) => {
            return InstallOutcome::NotInstalled(format!(
                "the databases could not be opened ({e:#}); nothing was changed"
            ))
        }
    };
    let outcome = install_locked(layout, staged, opts, &main, &secure).await;
    main.close().await;
    secure.close().await;
    drop(lock);
    outcome
}

fn store_or_log(layout: &Layout, st: &UpdateState) {
    if let Err(e) = state::store(&layout.state_file(), st) {
        tracing::error!(
            target: "prro::update",
            phase = st.phase.as_str(),
            error = %e,
            "could not write the update state file"
        );
    }
}

/// Close an install that changed nothing: state `not_installed`, audit, and the reason.
async fn not_installed(
    layout: &Layout,
    main: &SqlitePool,
    mut st: UpdateState,
    event: &str,
    severity: Severity,
    reason: String,
) -> InstallOutcome {
    tracing::info!(target: "prro::update", %reason, "update not installed");
    st.phase = Phase::NotInstalled;
    st.last_result = Some(reason.clone());
    store_or_log(layout, &st);
    audit(
        main,
        event,
        severity,
        &serde_json::json!({ "to_version": st.to_version, "reason": reason }),
    )
    .await;
    prune_pre_update_backups(layout);
    InstallOutcome::NotInstalled(reason)
}

/// Remove the pre-update backups beyond the newest [`KEEP_PRE_UPDATE_BACKUPS`] of each
/// database (`<staging>/pre-update/pre-update-<version>-{main,secure}-<stamp>-<hex>.db`, one of
/// each per install) — never one the state file names, whatever its age (the set a rollback
/// restores), and none at all while the state file cannot be read. Called where an update has
/// just become terminal (not installed, confirmed, rolled back), never on a document's path.
/// Best-effort: a failure is logged and changes nothing else. How many files were removed (0
/// when the prune failed).
pub fn prune_pre_update_backups(layout: &Layout) -> usize {
    let pruned = prune_backups_in(layout);
    match pruned {
        Ok(removed) => {
            tracing::info!(target: "prro::update", removed, "old pre-update backups pruned");
            removed
        }
        Err(e) => {
            tracing::warn!(target: "prro::update", error = %e, "old pre-update backups were not pruned");
            0
        }
    }
}

fn prune_backups_in(layout: &Layout) -> Result<usize, String> {
    let st = match state::load(&layout.state_file()) {
        Ok(st) => st,
        // What it names is not known: nothing is removed.
        Err(e) => return Err(format!("the state file: {e}")),
    };
    let named: Vec<std::ffi::OsString> = st
        .iter()
        .flat_map(|s| [&s.backup_main, &s.backup_secure])
        .flatten()
        .filter_map(|p| p.file_name().map(ToOwned::to_owned))
        .collect();
    let dir = layout.backups_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    // Per database: (stamp, name), to be sorted newest first.
    let mut main = Vec::new();
    let mut secure = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .file_name();
        match name.to_str().and_then(pre_update_backup) {
            Some(("main", stamp)) => main.push((stamp, name)),
            Some((_, stamp)) => secure.push((stamp, name)),
            None => {}
        }
    }
    let mut removed = 0;
    let mut failed = Vec::new();
    for mut backups in [main, secure] {
        // Newest first.
        backups.sort();
        backups.reverse();
        for (_, name) in backups.into_iter().skip(KEEP_PRE_UPDATE_BACKUPS) {
            if named.contains(&name) {
                continue;
            }
            match std::fs::remove_file(dir.join(&name)) {
                Ok(()) => removed += 1,
                Err(e) => failed.push(format!("{}: {e}", name.to_string_lossy())),
            }
        }
    }
    if failed.is_empty() {
        Ok(removed)
    } else {
        Err(failed.join("; "))
    }
}

/// A pre-update backup's name, as `install` gives it through `db::backup::snapshot`:
/// `pre-update-<version>-<main|secure>-YYYYMMDD-HHMMSS-<8 hex>.db` → the database and the
/// stamp (`YYYYMMDDHHMMSS`, ordered as text; two backups of one second are ordered by name —
/// installs are minutes apart). `None` for any other name: a file that is not an install's
/// backup is never touched.
fn pre_update_backup(name: &str) -> Option<(&'static str, String)> {
    let rest = name.strip_prefix("pre-update-")?.strip_suffix(".db")?;
    let mut parts = rest.rsplitn(4, '-');
    let (hex, time, date) = (parts.next()?, parts.next()?, parts.next()?);
    let (version, kind) = parts.next()?.rsplit_once('-')?;
    let kind = match kind {
        "main" => "main",
        "secure" => "secure",
        _ => return None,
    };
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let hex_ok = hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    (!version.is_empty() && digits(date, 8) && digits(time, 6) && hex_ok)
        .then(|| (kind, format!("{date}{time}")))
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// The free space an install asks for before its backups: each database twice (its backup
/// and the pre-flight's copy of it) and the margin.
fn backup_space_needed(layout: &Layout) -> u64 {
    2 * (file_size(&layout.db_path) + file_size(&layout.secure_db_path))
        + super::fetch::FREE_SPACE_MARGIN_BYTES
}

/// Remove a database copy and the files SQLite and the process lock leave beside it.
fn remove_db_copy(p: &Path) {
    for suffix in ["", "-wal", "-shm", ".pid", ".serve.lock", ".admin.lock"] {
        let _ = std::fs::remove_file(with_suffix(p, suffix));
    }
}

async fn install_locked(
    layout: &Layout,
    staged: &Staged,
    opts: &InstallOptions,
    main: &SqlitePool,
    secure: &SqlitePool,
) -> InstallOutcome {
    let release = &staged.release;
    let mut st = base_state(layout, staged, opts.from_version);

    // (a) Look again, under the lock: the same decision, over what the ledger holds — no write
    // path or operator action of this process is running any more (the lock is held only once
    // the stopped service let go of the database).
    let ledger = match read_ledger(main).await {
        Ok(r) => r,
        Err(e) => {
            return not_installed(
                layout,
                main,
                st,
                events::ABORTED,
                Severity::Warning,
                format!("the ledger could not be read ({e})"),
            )
            .await
        }
    };
    let snapshot = Snapshot::of(0, 0, ledger);
    if let Some(reason) = decide(release.urgency, &snapshot).reason() {
        return not_installed(layout, main, st, events::ABORTED, Severity::Info, reason).await;
    }
    store_or_log(layout, &st);
    audit(
        main,
        events::INSTALL_STARTED,
        Severity::Info,
        &serde_json::json!({
            "from_version": st.from_version, "to_version": st.to_version,
            "urgency": st.urgency, "shifts_open": snapshot.unclosed_shifts.len(),
        }),
    )
    .await;
    if opts.interrupt_after == Some(Step::Quiesced) {
        return InstallOutcome::Interrupted(Step::Quiesced);
    }

    // The package is still the one that was verified.
    if let Err(refusal) = verify_package(&staged.package, release) {
        let _ = std::fs::remove_file(&staged.package);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("the staged package changed since it was verified: {refusal}"),
        )
        .await;
    }

    // (b) Backups — with room for them and for the pre-flight's copies.
    let backups = layout.backups_dir();
    if let Err(e) = std::fs::create_dir_all(&backups) {
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("{}: {e}", backups.display()),
        )
        .await;
    }
    let needed = backup_space_needed(layout);
    match super::fetch::available_space(&backups) {
        Ok(available) if available >= needed => {}
        Ok(available) => {
            return not_installed(
                layout,
                main,
                st,
                events::ABORTED,
                Severity::Warning,
                format!("not enough free space for the backups: {needed} bytes needed, {available} available"),
            )
            .await
        }
        Err(e) => {
            return not_installed(
                layout,
                main,
                st,
                events::ABORTED,
                Severity::Warning,
                format!("free space of {}: {e}", backups.display()),
            )
            .await
        }
    }
    let label = |kind: &str| format!("pre-update-{}-{kind}", release.version);
    let main_backup =
        match crate::db::backup::snapshot(main, &layout.db_path, &backups, &label("main")).await {
            Ok(r) => r.path,
            Err(e) => {
                return not_installed(
                    layout,
                    main,
                    st,
                    events::ABORTED,
                    Severity::Error,
                    format!("backup of the main database failed: {e:#}"),
                )
                .await
            }
        };
    let secure_backup = match crate::db::backup::snapshot(
        secure,
        &layout.secure_db_path,
        &backups,
        &label("secure"),
    )
    .await
    {
        Ok(r) => r.path,
        Err(e) => {
            return not_installed(
                layout,
                main,
                st,
                events::ABORTED,
                Severity::Error,
                format!("backup of the secure database failed: {e:#}"),
            )
            .await
        }
    };
    st.phase = Phase::BackedUp;
    st.backup_main = Some(main_backup.clone());
    st.backup_secure = Some(secure_backup.clone());
    store_or_log(layout, &st);
    audit(
        main,
        events::BACKED_UP,
        Severity::Info,
        &serde_json::json!({ "main": main_backup, "secure": secure_backup }),
    )
    .await;
    if opts.interrupt_after == Some(Step::BackedUp) {
        return InstallOutcome::Interrupted(Step::BackedUp);
    }

    // (c) The new program is placed beside the current one (`.new`), ITS hash is checked,
    // and IT is pre-flighted — the very file that is renamed into place, from the place it
    // will run in (review S5: never a file that was verified and then copied again).
    let incoming = layout.incoming();
    let _ = std::fs::remove_file(&incoming);
    let placed = std::fs::copy(&staged.package, &incoming).and_then(|_| {
        // Opened for WRITING: on Windows a flush through a read-only handle is refused
        // ("Access is denied", os error 5) — with `File::open` no update could ever be
        // installed there (found by the first run of scripts/windows/update-smoke.ps1).
        std::fs::OpenOptions::new()
            .write(true)
            .open(&incoming)?
            .sync_all()?;
        make_executable(&incoming);
        Ok(())
    });
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&incoming);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("placing the new program beside the current one: {e}"),
        )
        .await;
    }
    if let Err(refusal) = verify_package(&incoming, release) {
        let _ = std::fs::remove_file(&incoming);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("the new program placed beside the current one is not the package: {refusal}"),
        )
        .await;
    }
    let copy_main = layout.staging_dir.join("preflight-main.db");
    let copy_secure = layout.staging_dir.join("preflight-secure.db");
    remove_db_copy(&copy_main);
    remove_db_copy(&copy_secure);
    let copied = std::fs::copy(&main_backup, &copy_main)
        .and_then(|_| std::fs::copy(&secure_backup, &copy_secure));
    if let Err(e) = copied {
        // Not the package's failure (review 2026-12-20): nothing was pre-flighted, so the
        // package is kept and not remembered as failed — the next check tries again.
        remove_db_copy(&copy_main);
        remove_db_copy(&copy_secure);
        let _ = std::fs::remove_file(&incoming);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("copying the backups for the pre-flight: {e}"),
        )
        .await;
    }
    let verdict = {
        let (program, config) = (incoming.clone(), opts.config_path.clone());
        let (db, sdb) = (copy_main.clone(), copy_secure.clone());
        let (timeout, version) = (opts.preflight_timeout, release.version);
        tokio::task::spawn_blocking(move || {
            run_preflight_child(&program, &config, &db, &sdb, timeout, version)
        })
        .await
        .unwrap_or_else(|e| Err(format!("the pre-flight stopped: {e}")))
    };
    remove_db_copy(&copy_main);
    remove_db_copy(&copy_secure);
    match verdict {
        Err(reason) => {
            // Discard the package and remember it (`failed_package`): the check does not take
            // this package again by itself — not downloaded, not installed. A release with
            // another package is taken as usual; this one again only when the operator asks
            // for one more attempt (`check --retry-failed`).
            let _ = std::fs::remove_file(&staged.package);
            let _ = std::fs::remove_file(&incoming);
            let reason = format!("the new program's pre-flight failed: {reason}");
            st.failed_package = Some(FailedPackage {
                package_sha256: super::manifest::to_hex(&release.package_sha256),
                version: st.to_version.clone(),
                why: failure::PREFLIGHT_FAILED.to_string(),
                detail: reason.clone(),
                at: chrono::Utc::now().to_rfc3339(),
            });
            return not_installed(
                layout,
                main,
                st,
                events::PREFLIGHT_FAILED,
                Severity::Error,
                reason,
            )
            .await;
        }
        Ok(v) => {
            st.phase = Phase::PreflightPassed;
            store_or_log(layout, &st);
            audit(
                main,
                events::PREFLIGHT_PASSED,
                Severity::Info,
                &serde_json::to_value(&v).unwrap_or_default(),
            )
            .await;
        }
    }
    if opts.interrupt_after == Some(Step::PreflightPassed) {
        return InstallOutcome::Interrupted(Step::PreflightPassed);
    }

    // (d) The swap. From here on a state write that fails stops the install BEFORE the next
    // file operation (review S1): the files never get ahead of the state file.
    st.phase = Phase::Swapping;
    // The program begins to be replaced: a failed package is forgotten — this is its one more
    // attempt, or another package's install (a rollback remembers it again).
    st.failed_package = None;
    if let Err(e) = state::store(&layout.state_file(), &st) {
        let _ = std::fs::remove_file(&incoming);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("the state file could not be written before the swap: {e}"),
        )
        .await;
    }
    if let Err(e) = keep_current_as_previous(layout) {
        undo_keep_previous(layout);
        let _ = std::fs::remove_file(&incoming);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("keeping the current program as .previous: {e}"),
        )
        .await;
    }
    if opts.interrupt_after == Some(Step::MovedCurrent) {
        return InstallOutcome::Interrupted(Step::MovedCurrent);
    }
    if let Err(e) = rename_patiently(&incoming, &layout.exe) {
        // Put the current program back where it was (Windows renamed it away).
        undo_keep_previous(layout);
        let _ = std::fs::remove_file(&incoming);
        return not_installed(
            layout,
            main,
            st,
            events::ABORTED,
            Severity::Error,
            format!("renaming the new program into place: {e}"),
        )
        .await;
    }
    state::sync_dir_of(&layout.exe);
    st.phase = Phase::AwaitingConfirmation;
    st.attempts = 0;
    st.last_result = Some(format!(
        "{} is in place; it confirms at its start",
        st.to_version
    ));
    store_or_log(layout, &st);
    audit(
        main,
        events::SWAPPED,
        Severity::Warning,
        &serde_json::json!({ "from_version": st.from_version, "to_version": st.to_version }),
    )
    .await;
    if opts.interrupt_after == Some(Step::Swapped) {
        return InstallOutcome::Interrupted(Step::Swapped);
    }
    InstallOutcome::Swapped
}

#[cfg(unix)]
fn make_executable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755));
}
#[cfg(not(unix))]
fn make_executable(_: &Path) {}

/// How many times [`rename_patiently`] tries a rename while the file is held, and the pause
/// between two tries: some 5 s in all (19 pauses of 250 ms). On Windows a program just written
/// or just started is routinely held for a moment by another process without delete sharing —
/// the antivirus looking at it, a process that ended milliseconds ago still being torn down —
/// and a rename of it fails with an error that passes by itself; one attempt left a rollback
/// half done and the gateway down (`PRRO_GATE-rib`). Long enough for such a hold to pass,
/// short enough that a file held for good fails as it did, only a few seconds later.
const RENAME_ATTEMPTS: u32 = 20;
const RENAME_PAUSE: Duration = Duration::from_millis(250);

/// The Windows error codes of a file another process holds for a moment: 32 (sharing
/// violation), 33 (lock violation), 5 (access denied — what a rename over a just-released
/// program image often returns). A pure list, compiled and tested on every system.
fn is_held_file_code(code: i32) -> bool {
    matches!(code, 32 | 33 | 5)
}

/// Is `e` a file held for a moment, on a system where files are held that way (`windows`)?
/// Elsewhere nothing is ever "held" (the same numbers are other errors there), so
/// [`rename_patiently`] is exactly one rename.
fn is_held_file(windows: bool, e: &std::io::Error) -> bool {
    windows && e.raw_os_error().is_some_and(is_held_file_code)
}

/// `std::fs::rename`, tried again while the file is held for a moment (Windows; up to
/// [`RENAME_ATTEMPTS`] tries, [`RENAME_PAUSE`] apart); any other error is returned at once, and
/// when the tries run out the last error is returned unchanged. Blocking: it runs in the
/// install (after the service stopped serving) and in the start's rollback (before anything
/// binds), never while a request is served.
fn rename_patiently(from: &Path, to: &Path) -> std::io::Result<()> {
    rename_patiently_with(
        from,
        to,
        || std::fs::rename(from, to),
        |e| is_held_file(cfg!(windows), e),
        std::thread::sleep,
    )
}

/// [`rename_patiently`] with the rename, the "held" predicate and the pause given (so the
/// tests drive it on any system). `from` and `to` name the files in the log.
fn rename_patiently_with(
    from: &Path,
    to: &Path,
    mut rename: impl FnMut() -> std::io::Result<()>,
    is_held: impl Fn(&std::io::Error) -> bool,
    mut pause: impl FnMut(Duration),
) -> std::io::Result<()> {
    let mut attempt = 1;
    loop {
        match rename() {
            Ok(()) => return Ok(()),
            Err(e) if attempt < RENAME_ATTEMPTS && is_held(&e) => {
                tracing::info!(
                    target: "prro::update",
                    from = %from.display(),
                    to = %to.display(),
                    attempt,
                    error = %e,
                    "the file is held by another process; the rename is tried again"
                );
                pause(RENAME_PAUSE);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Keep the current program as `.previous` — Unix: a hard link (the rename that follows
/// replaces the current name atomically, so the program's name never disappears);
/// elsewhere: a rename (Windows cannot overwrite a running program, only rename it).
fn keep_current_as_previous(layout: &Layout) -> std::io::Result<()> {
    let previous = layout.previous();
    match std::fs::remove_file(&previous) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    #[cfg(unix)]
    {
        if std::fs::hard_link(&layout.exe, &previous).is_err() {
            std::fs::copy(&layout.exe, &previous)?;
            std::fs::File::open(&previous)?.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    rename_patiently(&layout.exe, &previous)?;
    state::sync_dir_of(&previous);
    Ok(())
}

/// Undo [`keep_current_as_previous`]: Windows renames the program back if its name is free;
/// Unix removes the hard link (review S1 — a `.previous` left behind must never later be
/// taken for the trace of a swap).
fn undo_keep_previous(layout: &Layout) {
    #[cfg(not(unix))]
    if !layout.exe.exists() {
        let _ = rename_patiently(&layout.previous(), &layout.exe);
    }
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(layout.previous());
    }
}

/// Run `program update-preflight …` and judge it (module docs of [`super::preflight`]).
/// Blocking.
pub fn run_preflight_child(
    program: &Path,
    config: &Path,
    db: &Path,
    secure_db: &Path,
    timeout: Duration,
    expected: Version,
) -> Result<Verdict, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .arg("update-preflight")
        .arg("--config")
        .arg(config)
        .arg("--db")
        .arg(db)
        .arg("--secure-db")
        .arg(secure_db)
        // Only what it needs from this process's environment (review N2).
        .env_clear()
        .envs(
            // What the runtime itself may need (Windows: system folder, temporary folder
            // for SQLite's temp files, the profile folders; Unix: TMPDIR, HOME). The
            // pre-flight itself reads no variable but RUST_LOG.
            [
                "SystemRoot",
                "SYSTEMROOT",
                "windir",
                "TEMP",
                "TMP",
                "TMPDIR",
                "PATH",
                "USERPROFILE",
                "APPDATA",
                "LOCALAPPDATA",
                "HOME",
            ]
            .iter()
            .filter_map(|k| std::env::var_os(k).map(|v| (*k, v))),
        )
        .env("RUST_LOG", "error")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("the new program could not be started: {e}"))?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("no stdout from the new program".into());
    };
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.take(1024 * 1024).read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                // The reader is left to end on its own: a grandchild may hold the pipe.
                return Err(format!(
                    "the new program did not finish within {} s",
                    timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                return Err(format!("waiting for the new program: {e}"));
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    let verdict = Verdict::parse_from(&out);
    if !status.success() {
        let why = verdict
            .and_then(|v| v.error.map(|e| format!(" at {}: {e}", v.stage)))
            .unwrap_or_default();
        return Err(format!(
            "the new program's pre-flight exited with {status}{why}"
        ));
    }
    let verdict = verdict.ok_or("the new program printed no pre-flight verdict")?;
    if verdict.contract != super::preflight::CONTRACT_VERSION {
        return Err(format!(
            "the verdict is of pre-flight contract {}, this program reads {}",
            verdict.contract,
            super::preflight::CONTRACT_VERSION
        ));
    }
    if !verdict.ok {
        return Err(format!(
            "the verdict is not ok (stage {}): {}",
            verdict.stage,
            verdict.error.clone().unwrap_or_default()
        ));
    }
    if verdict.version != expected.to_string() {
        return Err(format!(
            "the new program says it is {}, the manifest says {expected}",
            verdict.version
        ));
    }
    Ok(verdict)
}

// ───────────────────────────── the start ─────────────────────────────

/// What a start must do, decided before anything binds or migrates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAction {
    /// No update pending: start as always.
    Proceed,
    /// This is a new program awaiting confirmation: start, and [`confirm`] before serving;
    /// a failure before that rolls back.
    ConfirmAfterBoot,
    /// The previous program and databases were put back: hand over to the program now in
    /// place (do not serve from this process).
    RolledBack,
}

/// Why a start's update side ([`on_start`], [`rollback`]) does not let the program start: the
/// words for the operator (unchanged), and of which [`FailureKind`] it is — the two end the
/// start differently (`update::serve::start_failed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailure {
    pub kind: FailureKind,
    pub message: String,
}

/// The two kinds of [`StartFailure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// A rollback stopped on a FILE OPERATION of its own that failed with an I/O error —
    /// putting the previous program back, or restoring a database (setting the live file aside,
    /// copying the backup into place). Such a failure may pass by itself: on Windows a file
    /// another process holds longer than the rename waits (the antivirus, a process still being
    /// torn down). The start ends "start me again" (exit 75) and the next start goes on from
    /// where the rollback stopped — after checking everything again first (the databases there,
    /// the program in place, the fiscal facts), so a retry that cannot go on stops as
    /// [`FailureKind::NeedsAPerson`]. No bound of its own: the service manager's restart
    /// schedule is the bound (`prro service install`: after 60 s, 60 s, then every 300 s — the
    /// last action repeats; the count resets after a day without a failure). Each such end is
    /// counted in the state file (`rollback_retries`).
    MayPass,
    /// Everything else: a refusal (`rollback_refused`, a program in place that cannot be told
    /// from the new one or put back), a database that is not there, a state file that cannot
    /// be read or written, a backup that cannot be restored as it is. Somebody has to look:
    /// exit 70, the service reports "stopped" and stays stopped. The default — every `String`
    /// error becomes one ([`From`]): when in doubt, a person.
    NeedsAPerson,
}

impl From<String> for StartFailure {
    fn from(message: String) -> Self {
        Self {
            kind: FailureKind::NeedsAPerson,
            message,
        }
    }
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A file operation of the rollback failed ([`FailureKind::MayPass`]): counted in the state
/// file (`rollback_retries`; the state is otherwise left as it is — the next start goes on from
/// it), logged, and the failure that ends the start for the service manager to start it again.
fn rollback_unfinished(layout: &Layout, st: &mut UpdateState, message: String) -> StartFailure {
    let retries = st.rollback_retries.unwrap_or(0).saturating_add(1);
    st.rollback_retries = Some(retries);
    store_or_log(layout, st);
    tracing::error!(
        target: "prro::update",
        error = %message,
        unfinished = retries,
        "the rollback did not finish; the gateway ends for the service manager to start it again (exit 75), and the next start goes on from where the rollback stopped"
    );
    StartFailure {
        kind: FailureKind::MayPass,
        message,
    }
}

/// The restore of one database failed: a file operation (an I/O error — setting the live file
/// aside, copying the backup into place) may pass by itself; a backup that cannot be restored
/// as it is (missing, not intact, of another kind or of a newer program, unreadable, a
/// set-aside name already taken) needs a person, and so does anything else.
fn restore_failed(
    layout: &Layout,
    st: &mut UpdateState,
    what: &str,
    e: crate::db::restore::RestoreError,
) -> StartFailure {
    let message = format!("rollback: restoring the {what} database: {e}");
    match e {
        crate::db::restore::RestoreError::Io { .. } => rollback_unfinished(layout, st, message),
        _ => message.into(),
    }
}

fn unreadable(path: &Path, e: impl std::fmt::Display) -> String {
    format!(
        "the update state file {} is unreadable ({e}); the program does not start without \
         knowing whether an update awaits confirmation — see docs/operations/self-update.md",
        path.display()
    )
}

/// The start-up side (module docs). `Err` — do not start (a state file that cannot be read,
/// or a rollback that could not put the databases back); its [`FailureKind`] says whether a
/// later start may get past it by itself.
///
/// `held` is the proof that the caller holds the main process lock (review B2): the state is
/// read and changed only by the one process that owns the databases, never by a second
/// instance that happens to start beside it.
pub async fn on_start(
    layout: &Layout,
    held: &crate::runtime::singleton::PidLock,
) -> Result<StartAction, StartFailure> {
    let path = layout.state_file();
    let Some(mut st) = state::load(&path).map_err(|e| unreadable(&path, e))? else {
        return Ok(StartAction::Proceed);
    };
    // An update or a rollback that did not finish never goes on over a missing or new
    // database: the core's start would create an EMPTY ledger where a failed restore set the
    // live one aside (review 2026-12-20).
    if !st.phase.is_terminal() {
        databases_present(&layout.db_path, &layout.secure_db_path)?;
    }
    match st.phase {
        Phase::Confirmed | Phase::RolledBack | Phase::NotInstalled => Ok(StartAction::Proceed),
        Phase::RollbackRefused => Err(format!(
            "an update rollback was REFUSED ({}); the program does not start until the \
             operator decides — see docs/operations/self-update.md, \"rollback refused\"",
            st.last_result.clone().unwrap_or_default()
        )
        .into()),
        Phase::Quiescing | Phase::BackedUp | Phase::PreflightPassed => {
            let _ = std::fs::remove_file(layout.incoming());
            st.last_result = Some(format!(
                "interrupted at {} before the swap; {} serves on",
                st.phase.as_str(),
                st.from_version
            ));
            st.phase = Phase::NotInstalled;
            state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
            Ok(StartAction::Proceed)
        }
        Phase::Swapping => {
            // Which program is in place is read from the program itself — its SHA-256
            // against the package's (review S1) — not from which files exist.
            let current = super::manifest::sha256_file(&layout.exe)
                .map(|h| super::manifest::to_hex(&h))
                .map_err(|e| format!("{}: {e}", layout.exe.display()))?;
            // Without the package's hash nothing can be decided: fail closed.
            let Some(package_sha256) = st.package_sha256.clone() else {
                return Err(
                    unreadable(&path, "a `swapping` state without `package_sha256`").into(),
                );
            };
            let swapped = package_sha256 == current;
            let _ = std::fs::remove_file(layout.incoming());
            if swapped {
                st.phase = Phase::AwaitingConfirmation;
                st.attempts = 0;
                st.last_result = Some(format!(
                    "the swap was interrupted after {} was in place; it confirms at this start",
                    st.to_version
                ));
                awaiting(layout, st, held).await
            } else {
                // The new program never reached its place: the current one is the old one.
                // A `.previous` made for this swap (a hard link on Unix) is not a trace of it.
                #[cfg(unix)]
                {
                    let _ = std::fs::remove_file(layout.previous());
                }
                st.phase = Phase::NotInstalled;
                st.last_result = Some(format!(
                    "the swap was interrupted before {} was in place; {} serves on",
                    st.to_version, st.from_version
                ));
                state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
                Ok(StartAction::Proceed)
            }
        }
        Phase::AwaitingConfirmation => awaiting(layout, st, held).await,
        Phase::RollingBack => {
            let reason = st
                .last_result
                .clone()
                .unwrap_or_else(|| "an interrupted rollback".into());
            rollback(layout, st, &reason, held).await?;
            Ok(StartAction::RolledBack)
        }
    }
}

async fn awaiting(
    layout: &Layout,
    mut st: UpdateState,
    held: &crate::runtime::singleton::PidLock,
) -> Result<StartAction, StartFailure> {
    st.attempts += 1;
    if st.attempts > MAX_START_ATTEMPTS {
        let reason = format!(
            "{} did not come up in {MAX_START_ATTEMPTS} starts",
            st.to_version
        );
        rollback(layout, st, &reason, held).await?;
        return Ok(StartAction::RolledBack);
    }
    let path = layout.state_file();
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    // The first start after every update is the ordinary one; at a later attempt a start of the
    // new program did not come up.
    if st.attempts == 1 {
        tracing::info!(
            target: "prro::update",
            to_version = %st.to_version,
            attempt = st.attempts,
            "this start confirms the update — or rolls it back"
        );
    } else {
        tracing::warn!(
            target: "prro::update",
            to_version = %st.to_version,
            attempt = st.attempts,
            "this start confirms the update — or rolls it back"
        );
    }
    Ok(StartAction::ConfirmAfterBoot)
}

/// After an update or a rollback that did not finish, the program never starts on a missing
/// or new database (review 2026-12-20): the core's start creates one where none is (an EMPTY
/// ledger), and a failed restore leaves the live database set aside as
/// `<db>.before-restore-<stamp>` (never deleted by the program). A file of no bytes counts
/// as missing — the core's start takes it for a new database too. `Err` names the database
/// and what is set aside beside it; nothing was changed.
pub fn databases_present(main: &Path, secure: &Path) -> Result<(), String> {
    for (what, db) in [("main", main), ("secure", secure)] {
        let there = std::fs::metadata(db).is_ok_and(|m| m.is_file() && m.len() > 0);
        if there {
            continue;
        }
        let kept = set_aside_beside(db);
        let kept = if kept.is_empty() {
            "nothing is set aside beside it".to_string()
        } else {
            format!(
                "set aside beside it (never deleted): {}",
                kept.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        return Err(format!(
            "the {what} database {} is not there (or is empty) while an update is not \
             finished: the program does not start on a missing or new database — nothing was \
             changed; {kept}. Put the right database back as {} (with its -wal / -shm, if \
             any) and start again — see docs/operations/self-update.md",
            db.display(),
            db.display()
        ));
    }
    Ok(())
}

/// The files a restore set aside in place of `db` (`<db>.before-restore-<stamp>` and their
/// `-wal` / `-shm`), sorted.
fn set_aside_beside(db: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (db.parent(), db.file_name()) else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let prefix = format!("{}.before-restore-", name.to_string_lossy());
    let mut kept: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .collect();
    kept.sort();
    kept
}

/// Is a new program awaiting confirmation here?
pub fn awaiting_confirmation(layout: &Layout) -> bool {
    matches!(
        state::load(&layout.state_file()),
        Ok(Some(UpdateState {
            phase: Phase::AwaitingConfirmation,
            ..
        }))
    )
}

/// The new program came up: `confirmed` (terminal — no rollback from here on). Called after
/// the core started and BEFORE the first request is served. `Ok(false)` — nothing awaited
/// confirmation.
pub async fn confirm(layout: &Layout, pool: &SqlitePool) -> Result<bool, String> {
    let path = layout.state_file();
    let Some(mut st) = state::load(&path).map_err(|e| unreadable(&path, e))? else {
        return Ok(false);
    };
    if st.phase != Phase::AwaitingConfirmation {
        return Ok(false);
    }
    st.phase = Phase::Confirmed;
    st.last_result = Some(format!(
        "{} confirmed at start {}",
        st.to_version, st.attempts
    ));
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    audit(
        pool,
        events::CONFIRMED,
        Severity::Info,
        &serde_json::json!({
            "from_version": st.from_version, "to_version": st.to_version, "attempts": st.attempts,
        }),
    )
    .await;
    tracing::info!(target: "prro::update", to_version = %st.to_version, "update confirmed");
    prune_pre_update_backups(layout);
    Ok(true)
}

/// Put the previous program and the pre-update databases back (module docs). Refuses once
/// the update is `confirmed`. Idempotent: an interrupted rollback is finished by the next
/// start.
///
/// The caller holds the main process lock (`_held`) — taken BEFORE `rolling_back` is
/// written (review B2). And a LAST LINE OF DEFENCE: if the live ledger holds any document the
/// pre-update backup does not (more documents of a register, or a later number), the rollback
/// is REFUSED — state `rollback_refused`, a CRITICAL audit row, and the program does not start
/// until the operator decides. Restoring the backup over issued documents would break the
/// chain with the tax service. A live ledger whose facts cannot be read at all — a start that
/// failed on a damaged database — is NOT rolled back either: a fact that cannot be compared
/// refuses the rollback the same way (`rollback_refused`).
///
/// A file operation of its own that fails (putting the previous program back, restoring a
/// database — an I/O error) is [`FailureKind::MayPass`]: the next start goes on from the state
/// file. Every other `Err` is [`FailureKind::NeedsAPerson`].
pub async fn rollback(
    layout: &Layout,
    mut st: UpdateState,
    reason: &str,
    _held: &crate::runtime::singleton::PidLock,
) -> Result<(), StartFailure> {
    if st.phase == Phase::Confirmed {
        return Err(format!(
            "{} is confirmed: it may have served requests, so the old database is not \
             restored",
            st.to_version
        )
        .into());
    }
    let path = layout.state_file();
    tracing::error!(target: "prro::update", %reason, "rolling the update back");
    st.phase = Phase::RollingBack;
    st.last_result = Some(reason.to_string());
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    // Without `.previous` the rollback finishes only if the old program is in place already
    // (put back by an interrupted rollback, or by hand) — never with the NEW program left over
    // the old database and called rolled back (review 2026-12-20). Before the databases.
    if !layout.previous().exists() {
        old_program_in_place(layout, &st)?;
    }
    if !st.db_restored {
        let (Some(main_backup), Some(secure_backup)) =
            (st.backup_main.clone(), st.backup_secure.clone())
        else {
            return Err("the rollback has no pre-update backup to restore"
                .to_string()
                .into());
        };
        // Review R2-1 (b): every fiscal fact a rollback must never lose is compared; a fact
        // that cannot be read on the live side REFUSES too.
        let compared = facts_not_in_backup(
            (&st.db_path, &main_backup),
            (&st.secure_db_path, &secure_backup),
        )
        .await
        .map_err(|e| format!("a fact cannot be compared: {e}"));
        let differs = match compared {
            Ok(None) => None,
            Ok(Some(newer)) => Some(newer),
            Err(e) => Some(e),
        };
        if let Some(newer) = differs {
            {
                let refusal = format!(
                    "the live databases hold what the pre-update backup does not ({newer}); \
                     restoring it could undo what the tax service already holds — the rollback \
                     is refused"
                );
                st.phase = Phase::RollbackRefused;
                st.last_result = Some(format!("{reason}; {refusal}"));
                state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
                if let Ok(pool) = crate::db::open_pool_no_migrate(&st.db_path).await {
                    audit(
                        &pool,
                        events::ROLLBACK_REFUSED,
                        Severity::Critical,
                        &serde_json::json!({
                            "from_version": st.from_version, "to_version": st.to_version,
                            "reason": reason, "newer_documents": newer,
                        }),
                    )
                    .await;
                    pool.close().await;
                }
                tracing::error!(target: "prro::update", %refusal, "ROLLBACK REFUSED");
                return Err(refusal.into());
            }
        }
        // Unique within the second (review N4): two rollbacks in one second never collide.
        let stamp = format!(
            "{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            &uuid::Uuid::now_v7().simple().to_string()[24..]
        );
        use crate::db::restore::{restore_one, DatabaseKind};
        let restored = restore_one(&main_backup, &st.db_path, DatabaseKind::Main, &stamp).await;
        if let Err(e) = restored {
            return Err(restore_failed(layout, &mut st, "main", e));
        }
        let restored = restore_one(
            &secure_backup,
            &st.secure_db_path,
            DatabaseKind::Secure,
            &stamp,
        )
        .await;
        if let Err(e) = restored {
            return Err(restore_failed(layout, &mut st, "secure", e));
        }
        st.db_restored = true;
        state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    }
    if layout.previous().exists() {
        if let Err(e) = put_previous_back(layout) {
            let message = format!("rollback: the previous program: {e}");
            return Err(rollback_unfinished(layout, &mut st, message));
        }
    }
    st.phase = Phase::RolledBack;
    st.last_result = Some(format!("rolled back to {}: {reason}", st.from_version));
    // Remember the package: the program put back does not take it again by itself. (There
    // is none to remember without its hash — absent in no file U1 wrote.)
    st.failed_package = st
        .package_sha256
        .clone()
        .map(|package_sha256| FailedPackage {
            package_sha256,
            version: st.to_version.clone(),
            why: failure::ROLLED_BACK.to_string(),
            detail: reason.to_string(),
            at: chrono::Utc::now().to_rfc3339(),
        });
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    if let Ok(pool) = crate::db::open_pool_no_migrate(&st.db_path).await {
        audit(
            &pool,
            events::ROLLED_BACK,
            Severity::Critical,
            &serde_json::json!({
                "from_version": st.from_version, "to_version": st.to_version,
                "attempts": st.attempts, "reason": reason,
                // One row however many starts it took (`null` — at the first).
                "rollback_retries": st.rollback_retries,
            }),
        )
        .await;
        pool.close().await;
    }
    prune_pre_update_backups(layout);
    Ok(())
}

/// The operator's way out of `rollback_refused` (and of an exhausted confirmation) — review
/// R2-2. There is no "restore anyway" in this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// Try the program in place again: `awaiting_confirmation`, attempts reset.
    Retry,
    /// Declare the program in place good: `confirmed`.
    Confirm,
}

impl Resolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Retry => "retry",
            Resolution::Confirm => "confirm",
        }
    }
}

/// `prro admin update resolve --retry | --confirm`, under the process lock (`_held`). Refused
/// outside `rollback_refused` (and, for `--retry`, an `awaiting_confirmation` whose attempts
/// are used up). Audited CRITICAL.
pub async fn resolve(
    layout: &Layout,
    _held: &crate::runtime::singleton::PidLock,
    how: Resolution,
) -> Result<String, String> {
    let path = layout.state_file();
    let Some(mut st) = state::load(&path).map_err(|e| unreadable(&path, e))? else {
        return Err("there is no update state here: nothing to resolve".into());
    };
    let allowed = match how {
        Resolution::Retry => {
            st.phase == Phase::RollbackRefused
                || (st.phase == Phase::AwaitingConfirmation && st.attempts >= MAX_START_ATTEMPTS)
        }
        Resolution::Confirm => st.phase == Phase::RollbackRefused,
    };
    if !allowed {
        return Err(format!(
            "`resolve --{}` applies to a refused rollback{} only; the update state is `{}` \
             (attempts {}) — nothing was changed",
            how.as_str(),
            if how == Resolution::Retry {
                " or a confirmation whose attempts are used up"
            } else {
                ""
            },
            st.phase.as_str(),
            st.attempts
        ));
    }
    // Either way the next start runs on the databases there are: never a missing or new one.
    databases_present(&layout.db_path, &layout.secure_db_path)?;
    let from = st.phase;
    match how {
        Resolution::Retry => {
            st.phase = Phase::AwaitingConfirmation;
            st.attempts = 0;
            st.last_result = Some(format!("the operator asked to try {} again", st.to_version));
        }
        Resolution::Confirm => {
            st.phase = Phase::Confirmed;
            st.last_result = Some(format!(
                "the operator declared {} in place good",
                st.to_version
            ));
        }
    }
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    if let Ok(pool) = crate::db::open_pool_no_migrate(&st.db_path).await {
        audit(
            &pool,
            events::RESOLVED,
            Severity::Critical,
            &serde_json::json!({
                "resolution": how.as_str(), "from_phase": from.as_str(),
                "to_phase": st.phase.as_str(), "from_version": st.from_version,
                "to_version": st.to_version,
            }),
        )
        .await;
        pool.close().await;
    }
    Ok(format!(
        "UPDATE_RESOLVED {} {} -> {} ({})",
        how.as_str(),
        from.as_str(),
        st.phase.as_str(),
        st.to_version
    ))
}

/// The fiscal facts of the MAIN database a rollback must never lose (review R2-1 b): one
/// TEXT line per row, through columns that exist in every version from U1 on (the live side
/// was migrated by the new program — facts are compared, not schemas).
pub const MAIN_FACTS: &[(&str, &str)] = &[
    // Every column through `ifnull`: one NULL would make the whole line NULL and hide the
    // rest of the row.
    (
        "documents (number, state, tax-service number)",
        "SELECT ifnull(fiscal_number, '') || '|' || ifnull(lnd, '') || '|' || \
         ifnull(state, '') || '|' || ifnull(server_fiscal_no, '') FROM fiscal_documents \
         ORDER BY fiscal_number, lnd",
    ),
    (
        "registers' chain seed and mode",
        "SELECT ifnull(fiscal_number, '') || '|' || ifnull(mode, '') || '|' || \
         hex(last_known_unsigned_xml_sha256) FROM node_state ORDER BY fiscal_number",
    ),
    (
        "chain seed transitions",
        "SELECT COUNT(*) || '|' || COALESCE(MAX(rowid), 0) FROM chain_seed_transitions",
    ),
    (
        "offline codes (all, consumed)",
        "SELECT ifnull(fiscal_number, '') || '|' || COUNT(*) || '|' || COUNT(consumed_at) \
         FROM offline_codes GROUP BY fiscal_number ORDER BY fiscal_number",
    ),
    (
        "shifts",
        "SELECT hex(shift_id) || '|' || ifnull(fiscal_number, '') || '|' || \
         ifnull(serial, '') || '|' || ifnull(state, '') FROM shifts ORDER BY 1",
    ),
    (
        "offline sessions",
        "SELECT hex(offline_session_id) || '|' || ifnull(fiscal_number, '') || '|' || \
         ifnull(state, '') FROM offline_sessions ORDER BY 1",
    ),
];

/// The facts of the SECURE database: the operators (cashiers and their keys).
pub const SECURE_FACTS: &[(&str, &str)] = &[(
    "operators",
    "SELECT ifnull(id, '') || '|' || ifnull(operator_id, '') || '|' || \
     ifnull(fiscal_number, '') || '|' || ifnull(is_active, '') || '|' || ifnull(key_path, '') \
     FROM operators ORDER BY id",
)];

async fn read_facts(pool: &SqlitePool, facts: &[(&str, &str)]) -> Result<Vec<Vec<String>>, String> {
    let mut all = Vec::with_capacity(facts.len());
    for (name, sql) in facts {
        // A NULL line (should never happen with `ifnull`) is still a line, never a silent
        // equality.
        let rows: Vec<Option<String>> = sqlx::query_scalar(sql)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("{name}: {e}"))?;
        all.push(
            rows.into_iter()
                .map(|r| r.unwrap_or_else(|| "<NULL>".into()))
                .collect(),
        );
    }
    Ok(all)
}

async fn open_read_only(p: &Path) -> sqlx::Result<SqlitePool> {
    let url = format!("sqlite:{}?mode=ro", p.display());
    let options = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&url)?;
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
}

/// Compare one database's facts, live against backup: `Ok(Some(the facts that differ))`.
async fn compare_facts(
    what: &str,
    live: &Path,
    backup: &Path,
    facts: &[(&str, &str)],
) -> Result<Option<String>, String> {
    // The live database may be in WAL mode without its companions: opened as the gateway
    // opens it (no migration), and only read.
    let live_pool = crate::db::open_pool_no_migrate(live)
        .await
        .map_err(|e| format!("live {what} database: {e:#}"))?;
    let live_facts = read_facts(&live_pool, facts).await;
    live_pool.close().await;
    let live_facts = live_facts.map_err(|e| format!("live {what} database: {e}"))?;
    let backup_pool = open_read_only(backup)
        .await
        .map_err(|e| format!("{what} backup: {e}"))?;
    let backup_facts = read_facts(&backup_pool, facts).await;
    backup_pool.close().await;
    let backup_facts = backup_facts.map_err(|e| format!("{what} backup: {e}"))?;
    let differ: Vec<&str> = facts
        .iter()
        .zip(live_facts.iter().zip(backup_facts.iter()))
        .filter(|(_, (l, b))| l != b)
        .map(|((name, _), _)| *name)
        .collect();
    Ok((!differ.is_empty()).then(|| format!("{what}: {}", differ.join(", "))))
}

/// Do the live databases hold fiscal facts the pre-update backups do not (or differ in
/// them)? `Ok(Some(which))` — yes; `Err` — a fact could not be read (the caller refuses).
pub async fn facts_not_in_backup(
    main: (&Path, &Path),
    secure: (&Path, &Path),
) -> Result<Option<String>, String> {
    let main_diff = compare_facts("main", main.0, main.1, MAIN_FACTS).await?;
    let secure_diff = compare_facts("secure", secure.0, secure.1, SECURE_FACTS).await?;
    let all: Vec<String> = main_diff.into_iter().chain(secure_diff).collect();
    Ok((!all.is_empty()).then(|| all.join("; ")))
}

/// A rollback with no `.previous` to put back: `Ok` — the program in place is not the
/// package (the old one is back already); `Err` — it is the new one, or cannot be told from
/// it: what the operator must do. Nothing is changed here.
fn old_program_in_place(layout: &Layout, st: &UpdateState) -> Result<(), String> {
    let current = super::manifest::sha256_file(&layout.exe).map(|h| super::manifest::to_hex(&h));
    let in_place = match (&current, &st.package_sha256) {
        (Ok(current), Some(package)) if current != package => return Ok(()),
        (Ok(_), Some(_)) => format!("is the new {} (the package)", st.to_version),
        (Ok(_), None) => {
            "cannot be told from the new one (no package hash in the state file)".into()
        }
        (Err(e), _) => format!("cannot be read ({e})"),
    };
    Err(format!(
        "rollback: the previous program {} is not there and the program in place {} {in_place}: \
         {} cannot be put back, so the rollback does not finish ({}). Put the program {} at {} \
         and start again — the rollback finishes from where it is (docs/operations/self-update.md)",
        layout.previous().display(),
        layout.exe.display(),
        st.from_version,
        if st.db_restored {
            "the databases are restored from the pre-update backup already"
        } else {
            "the databases are not touched"
        },
        st.from_version,
        layout.previous().display(),
    ))
}

fn put_previous_back(layout: &Layout) -> std::io::Result<()> {
    let failed = layout.failed();
    let _ = std::fs::remove_file(&failed);
    #[cfg(unix)]
    {
        let _ = std::fs::hard_link(&layout.exe, &failed);
        rename_patiently(&layout.previous(), &layout.exe)?;
    }
    #[cfg(not(unix))]
    put_back_by_renames(&layout.exe, &layout.previous(), &failed, rename_patiently)?;
    state::sync_dir_of(&layout.exe);
    Ok(())
}

/// Windows' way of putting the previous program back (a running program can be renamed, not
/// overwritten): the program in place is moved aside to `failed`, then `previous` is renamed
/// to its name. When that second rename fails (after its retries), the program just moved
/// aside is put back under the name — a start that ends "start me again"
/// ([`FailureKind::MayPass`]) must leave a program to be started — and the second rename's own
/// error is returned unchanged. The files are then as before the rollback moved anything: the
/// new program under the name, `previous` there, no `failed`; the next start's rollback goes
/// on from there. Compiled everywhere, the rename given, so the tests drive it on any system.
#[cfg_attr(unix, allow(dead_code))]
fn put_back_by_renames(
    exe: &Path,
    previous: &Path,
    failed: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let moved_aside = exe.exists();
    if moved_aside {
        rename(exe, failed)?;
    }
    let Err(e) = rename(previous, exe) else {
        return Ok(());
    };
    if moved_aside {
        if let Err(back) = rename(failed, exe) {
            tracing::error!(
                target: "prro::update",
                program = %exe.display(),
                set_aside = %failed.display(),
                error = %back,
                "the program set aside could not be put back under its name: nothing can be started until a program is renamed to it"
            );
        }
    }
    Err(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(dir: &Path, exe: &str) -> Layout {
        Layout {
            exe: dir.join(exe),
            staging_dir: dir.join("updates"),
            db_path: dir.join("main.db"),
            secure_db_path: dir.join("secure.db"),
        }
    }

    /// The new program keeps the program's extension (Windows runs `prro.new.exe` as what it
    /// is); a program without one gets `.new`.
    #[test]
    fn the_incoming_program_keeps_the_extension() {
        let dir = Path::new("/srv/prro/bin");
        assert_eq!(layout(dir, "prro.exe").incoming(), dir.join("prro.new.exe"));
        assert_eq!(layout(dir, "prro").incoming(), dir.join("prro.new"));
    }

    /// An install asks room for each database twice (its backup and the pre-flight's copy)
    /// plus 64 MiB, exactly; a database not there yet counts as empty.
    #[test]
    fn an_install_asks_room_for_each_database_twice_and_the_margin() {
        const MIB64: u64 = 64 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path(), "prro");
        std::fs::write(&l.db_path, vec![0u8; 3000]).unwrap();
        std::fs::write(&l.secure_db_path, vec![0u8; 500]).unwrap();
        assert_eq!(backup_space_needed(&l), 2 * 3500 + MIB64);
        std::fs::remove_file(&l.secure_db_path).unwrap();
        assert_eq!(backup_space_needed(&l), 2 * 3000 + MIB64);
    }

    /// One install's backups, as `install` names them, taken at `stamp`
    /// (`YYYYMMDD-HHMMSS`).
    fn backup_set(l: &Layout, version: &str, stamp: &str) -> (PathBuf, PathBuf) {
        let dir = l.backups_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let one = |kind: &str| {
            let p = dir.join(format!("pre-update-{version}-{kind}-{stamp}-0a1b2c3d.db"));
            std::fs::write(&p, kind).unwrap();
            p
        };
        (one("main"), one("secure"))
    }

    /// The names left in the backups' folder, sorted.
    fn left(l: &Layout) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(l.backups_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn state_naming(l: &Layout, phase: Phase, set: Option<&(PathBuf, PathBuf)>) {
        state::store(
            &l.state_file(),
            &UpdateState {
                schema_version: STATE_SCHEMA_VERSION,
                phase,
                from_version: "0.1.0".into(),
                to_version: "0.2.0".into(),
                urgency: "urgent".into(),
                package: None,
                package_sha256: Some("ab".repeat(32)),
                issued_at: None,
                backup_main: set.map(|s| s.0.clone()),
                backup_secure: set.map(|s| s.1.clone()),
                db_path: l.db_path.clone(),
                secure_db_path: l.secure_db_path.clone(),
                attempts: 1,
                db_restored: false,
                last_result: None,
                updated_at: String::new(),
                failed_package: None,
                rollback_retries: None,
            },
        )
        .unwrap();
    }

    fn name(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    /// Of each database the newest three backups stay and the older ones go — exactly at the
    /// boundary: three are all kept, a fourth makes the oldest go. Files that are not an
    /// install's backup by their name are never touched.
    #[test]
    fn the_newest_three_backups_of_each_database_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path(), "prro");
        let foreign = [
            "pre-update-0.2.0-main.db",
            "pre-update-0.2.0-other-20261201-000000-0a1b2c3d.db",
            "pre-update--main-20261201-000000-0a1b2c3d.db",
            "pre-update-0.2.0-main-2026120-000000-0a1b2c3d.db",
            "pre-update-0.2.0-main-20261201-00000x-0a1b2c3d.db",
            "pre-update-0.2.0-main-20261201-000000-0a1b2c3g.db",
            "pre-update-0.2.0-main-20261201-000000-0a1b2c3d.db.tmp",
            "notes.txt",
        ];
        let sets: Vec<_> = [
            ("0.2.0", "20261201-000000"),
            ("0.2.1", "20261202-000000"),
            ("0.2.1", "20261202-000001"),
        ]
        .iter()
        .map(|(v, s)| backup_set(&l, v, s))
        .collect();
        for f in foreign {
            std::fs::write(l.backups_dir().join(f), "not ours").unwrap();
        }
        let all = left(&l);
        assert_eq!(prune_pre_update_backups(&l), 0);
        assert_eq!(left(&l), all, "three of each: nothing goes");

        let fourth = backup_set(&l, "0.3.0", "20261203-000000");
        assert_eq!(prune_pre_update_backups(&l), 2, "the oldest of each");
        let now = left(&l);
        assert!(!now.contains(&name(&sets[0].0)), "{now:?}");
        assert!(!now.contains(&name(&sets[0].1)), "{now:?}");
        for kept in [&sets[1], &sets[2], &fourth] {
            assert!(
                now.contains(&name(&kept.0)) && now.contains(&name(&kept.1)),
                "{now:?}"
            );
        }
        for f in foreign {
            assert!(now.contains(&f.to_string()), "{f} was touched: {now:?}");
        }
        assert_eq!(now.len(), 6 + foreign.len(), "{now:?}");
    }

    /// The set the state file names — the one a rollback would restore — is never removed,
    /// however old it is, in a phase that is not finished or in one that is; the newest three
    /// beside it stay too.
    #[test]
    fn a_backup_the_state_file_names_is_never_removed() {
        for phase in [
            Phase::AwaitingConfirmation,
            Phase::RollingBack,
            Phase::RollbackRefused,
            Phase::RolledBack,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let l = layout(dir.path(), "prro");
            let oldest = backup_set(&l, "0.1.9", "20250101-000000");
            let rest: Vec<_> = (1..=5)
                .map(|i| backup_set(&l, "0.2.0", &format!("2026120{i}-000000")))
                .collect();
            state_naming(&l, phase, Some(&oldest));
            assert_eq!(prune_pre_update_backups(&l), 4, "{phase:?}");
            let now = left(&l);
            assert!(now.contains(&name(&oldest.0)), "{phase:?}: {now:?}");
            assert!(now.contains(&name(&oldest.1)), "{phase:?}: {now:?}");
            for gone in &rest[..2] {
                assert!(!now.contains(&name(&gone.0)), "{phase:?}: {now:?}");
            }
            assert_eq!(now.len(), 8, "{phase:?}: {now:?}");
        }
    }

    /// A state file that cannot be read: nothing is pruned (what it names is not known).
    #[test]
    fn nothing_is_pruned_while_the_state_file_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path(), "prro");
        for i in 1..=5 {
            backup_set(&l, "0.2.0", &format!("2026120{i}-000000"));
        }
        std::fs::write(l.state_file(), b"{ half a fi").unwrap();
        let all = left(&l);
        assert_eq!(prune_pre_update_backups(&l), 0);
        assert_eq!(left(&l), all);
    }

    /// The backups' folder not there is nothing to prune (`Ok(0)`, not an error); a folder
    /// that cannot be listed for another reason (a file in its place) is an error that names
    /// it, and nothing is removed. No state file — `state::load` says "none" — so the folder
    /// alone decides.
    #[test]
    fn a_missing_backups_folder_is_nothing_to_prune_an_unlistable_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path(), "prro");
        assert_eq!(state::load(&l.state_file()).unwrap(), None);
        assert!(!l.backups_dir().exists());
        assert_eq!(prune_backups_in(&l), Ok(0));

        std::fs::create_dir_all(&l.staging_dir).unwrap();
        let in_place = b"a file where the folder would be";
        std::fs::write(l.backups_dir(), in_place).unwrap();
        let e = prune_backups_in(&l).unwrap_err();
        assert!(e.contains(&l.backups_dir().display().to_string()), "{e}");
        assert_eq!(std::fs::read(l.backups_dir()).unwrap(), in_place);
        assert_eq!(std::fs::read_dir(&l.staging_dir).unwrap().count(), 1);
    }

    /// A prune that fails (here: the backups' folder is a file) is logged and changes no
    /// outcome: the confirmation stands.
    #[tokio::test]
    async fn a_prune_that_fails_changes_no_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path(), "prro");
        std::fs::create_dir_all(&l.staging_dir).unwrap();
        std::fs::write(l.backups_dir(), b"a file where the folder would be").unwrap();
        state_naming(&l, Phase::AwaitingConfirmation, None);
        assert_eq!(prune_pre_update_backups(&l), 0);
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        assert_eq!(confirm(&l, &pool).await, Ok(true));
        assert_eq!(
            state::load(&l.state_file()).unwrap().unwrap().phase,
            Phase::Confirmed
        );
    }

    /// The refusal over a missing or empty database names exactly what a restore set aside
    /// beside it — sorted, with its companions, never another database's or another file — or
    /// says that nothing is; a database there with bytes in it passes.
    #[test]
    fn a_missing_database_is_refused_naming_what_is_set_aside_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let named = |n: &str| dir.path().join(n).display().to_string();
        let (main, secure) = (dir.path().join("main.db"), dir.path().join("secure.db"));
        std::fs::write(&secure, b"x").unwrap();
        let e = databases_present(&main, &secure).unwrap_err();
        assert!(
            e.contains(&format!("the main database {}", main.display()))
                && e.contains("nothing is set aside beside it"),
            "{e}"
        );
        for n in [
            "main.db.before-restore-2",
            "main.db.before-restore-1",
            "main.db.before-restore-1-wal",
            "secure.db.before-restore-1",
            "other.db",
        ] {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        std::fs::write(&main, b"").unwrap();
        let e = databases_present(&main, &secure).unwrap_err();
        let at = |n: &str| {
            e.find(&named(n))
                .unwrap_or_else(|| panic!("{n} not in {e}"))
        };
        assert!(at("main.db.before-restore-1") < at("main.db.before-restore-1-wal"));
        assert!(at("main.db.before-restore-1-wal") < at("main.db.before-restore-2"));
        assert!(
            !e.contains("secure.db.before-restore") && !e.contains("other.db"),
            "{e}"
        );
        std::fs::write(&main, b"x").unwrap();
        assert_eq!(databases_present(&main, &secure), Ok(()));
        std::fs::remove_file(&secure).unwrap();
        let e = databases_present(&main, &secure).unwrap_err();
        assert!(
            e.contains("the secure database") && e.contains(&named("secure.db.before-restore-1")),
            "{e}"
        );
    }

    /// A confirmed update prunes: of five sets the newest three stay.
    #[tokio::test]
    async fn a_confirmed_update_prunes_its_old_backups() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path(), "prro");
        let sets: Vec<_> = (1..=5)
            .map(|i| backup_set(&l, "0.2.0", &format!("2026120{i}-000000")))
            .collect();
        state_naming(&l, Phase::AwaitingConfirmation, Some(&sets[4]));
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        assert_eq!(confirm(&l, &pool).await, Ok(true));
        assert_eq!(left(&l).len(), 6, "{:?}", left(&l));
    }

    /// The error the rename tests call "held" (their own predicate, [`held_in_test`]), naming
    /// the try that got it.
    fn held(attempt: u32) -> std::io::Error {
        std::io::Error::other(format!("held at try {attempt}"))
    }

    fn held_in_test(e: &std::io::Error) -> bool {
        e.to_string().starts_with("held at try ")
    }

    /// Held twice, then free: done at the third try, after two pauses.
    #[test]
    fn a_rename_held_for_a_moment_is_tried_again_until_it_passes() {
        let (mut calls, mut pauses) = (0u32, Vec::new());
        let done = rename_patiently_with(
            Path::new("prro.exe"),
            Path::new("prro.exe.failed"),
            || {
                calls += 1;
                if calls <= 2 {
                    Err(held(calls))
                } else {
                    Ok(())
                }
            },
            held_in_test,
            |d| pauses.push(d),
        );
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(calls, 3);
        assert_eq!(pauses, vec![RENAME_PAUSE; 2]);
    }

    /// Held for good: exactly [`RENAME_ATTEMPTS`] tries, and the LAST error comes back
    /// unchanged — after some 5 s of pauses in all. The fake PANICS past its own bound: a core
    /// that would never stop trying — whatever the error — ends the test at once, instead of
    /// filling the memory with recorded pauses (which killed the mutation check's machine).
    #[test]
    fn a_rename_held_for_good_fails_with_its_last_error_after_the_bounded_tries() {
        let bound = RENAME_ATTEMPTS + 5;
        let (mut calls, mut pauses) = (0u32, Vec::new());
        let e = rename_patiently_with(
            Path::new("prro.exe.previous"),
            Path::new("prro.exe"),
            || {
                calls += 1;
                assert!(calls <= bound, "the rename is tried without end");
                Err(held(calls))
            },
            held_in_test,
            |d| pauses.push(d),
        )
        .unwrap_err();
        assert_eq!(e.to_string(), format!("held at try {RENAME_ATTEMPTS}"));
        assert_eq!(calls, RENAME_ATTEMPTS);
        assert_eq!(pauses, vec![RENAME_PAUSE; RENAME_ATTEMPTS as usize - 1]);
        let waited: Duration = pauses.iter().sum();
        assert!(
            waited > Duration::from_secs(4) && waited <= Duration::from_secs(5),
            "{waited:?}"
        );
    }

    /// Any other error — not there, a code that means nothing here — is returned at once: one
    /// try, no pause. Through the predicate the real rename uses, as on Windows and as on this
    /// system.
    #[test]
    fn a_rename_that_fails_otherwise_fails_at_once() {
        type MakeError = fn() -> std::io::Error;
        let others: [(&str, MakeError); 3] = [
            ("not found", || std::io::ErrorKind::NotFound.into()),
            ("a made-up code", || {
                std::io::Error::from_raw_os_error(98_765)
            }),
            ("no code", || std::io::Error::other("refused")),
        ];
        for windows in [true, false, cfg!(windows)] {
            for (what, error) in others {
                let (mut calls, mut pauses) = (0u32, 0u32);
                let e = rename_patiently_with(
                    Path::new("prro.new.exe"),
                    Path::new("prro.exe"),
                    || {
                        calls += 1;
                        // A core that tries again whatever the error must end the test at once.
                        assert!(calls <= RENAME_ATTEMPTS + 5, "tried without end: {what}");
                        Err(error())
                    },
                    |e| is_held_file(windows, e),
                    |_| pauses += 1,
                )
                .unwrap_err();
                assert_eq!(
                    e.to_string(),
                    error().to_string(),
                    "{what}, windows {windows}"
                );
                assert_eq!((calls, pauses), (1, 0), "{what}, windows {windows}");
            }
        }
    }

    /// A rename that passes at its first try: one try, no pause.
    #[test]
    fn a_rename_that_passes_at_once_is_done_at_once() {
        let (mut calls, mut pauses) = (0u32, 0u32);
        let done = rename_patiently_with(
            Path::new("prro.new.exe"),
            Path::new("prro.exe"),
            || {
                calls += 1;
                Ok(())
            },
            held_in_test,
            |_| pauses += 1,
        );
        assert!(done.is_ok(), "{done:?}");
        assert_eq!((calls, pauses), (1, 0));
    }

    /// Held are exactly the Windows codes 32, 33 and 5 — and only on Windows: on another
    /// system the same numbers are other errors, and nothing is held.
    #[test]
    fn only_the_windows_held_file_codes_are_held_and_only_on_windows() {
        for code in [32, 33, 5] {
            assert!(is_held_file_code(code), "{code}");
            let e = std::io::Error::from_raw_os_error(code);
            assert!(is_held_file(true, &e), "{code}");
            assert!(!is_held_file(false, &e), "{code}");
        }
        for code in [0, 2, 4, 6, 13, 31, 34, 98_765, -1] {
            assert!(!is_held_file_code(code), "{code}");
            assert!(
                !is_held_file(true, &std::io::Error::from_raw_os_error(code)),
                "{code}"
            );
        }
        assert!(!is_held_file(true, &std::io::Error::other("no code")));
    }

    /// The real helper on this system: an ordinary rename moves the file; a rename of a file
    /// that is not there fails at once (no waiting out the tries) and leaves the target as it
    /// is.
    #[test]
    fn the_real_rename_moves_a_file_and_fails_at_once_on_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("prro.exe.previous");
        let to = dir.path().join("prro.exe");
        std::fs::write(&from, b"the old program").unwrap();
        rename_patiently(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"the old program");

        let started = Instant::now();
        let e = rename_patiently(&from, &to).unwrap_err();
        let took = started.elapsed();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        assert!(took < Duration::from_secs(1), "{took:?}");
        assert_eq!(std::fs::read(&to).unwrap(), b"the old program");
    }

    /// The three files as a rollback on Windows finds them: the new program under the name,
    /// the old one as `.previous`, no `.failed`.
    fn rollback_files(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let exe = dir.join("prro.exe");
        let previous = dir.join("prro.exe.previous");
        let failed = dir.join("prro.exe.failed");
        std::fs::write(&exe, b"new").unwrap();
        std::fs::write(&previous, b"old").unwrap();
        (exe, previous, failed)
    }

    fn content(p: &Path) -> Option<Vec<u8>> {
        std::fs::read(p).ok()
    }

    /// [`put_back_by_renames`] with a real rename that fails — moving nothing — at the calls
    /// named (counted from 1), each with its own error: the result and the renames asked for.
    fn put_back_failing_at(
        (exe, previous, failed): &(PathBuf, PathBuf, PathBuf),
        fail_at: &[u32],
    ) -> (std::io::Result<()>, u32) {
        let mut calls = 0;
        let r = put_back_by_renames(exe, previous, failed, |from, to| {
            calls += 1;
            if fail_at.contains(&calls) {
                Err(std::io::Error::other(format!("rename {calls} refused")))
            } else {
                std::fs::rename(from, to)
            }
        });
        (r, calls)
    }

    /// Both renames pass: the new program is kept as `.failed`, the old one is under the name.
    #[test]
    fn the_previous_program_is_put_back_and_the_new_one_kept_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let files = rollback_files(dir.path());
        let (r, calls) = put_back_failing_at(&files, &[]);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(calls, 2);
        let (exe, previous, failed) = &files;
        assert_eq!(content(exe).as_deref(), Some(&b"old"[..]));
        assert_eq!(content(failed).as_deref(), Some(&b"new"[..]));
        assert!(!previous.exists());
    }

    /// The second rename fails (after its retries): the new program is put back under the
    /// name — never an empty name for a start that must come again — `.previous` is untouched,
    /// no `.failed` is left, and the second rename's own error is returned.
    #[test]
    fn a_second_rename_that_fails_puts_the_new_program_back_under_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let files = rollback_files(dir.path());
        let (r, calls) = put_back_failing_at(&files, &[2]);
        assert_eq!(r.unwrap_err().to_string(), "rename 2 refused");
        assert_eq!(calls, 3, "the put-back is the third rename");
        let (exe, previous, failed) = &files;
        assert_eq!(content(exe).as_deref(), Some(&b"new"[..]));
        assert_eq!(content(previous).as_deref(), Some(&b"old"[..]));
        assert!(!failed.exists());
    }

    /// The put-back fails too: the error returned is still the second rename's, not the
    /// put-back's (the start stays "start me again" with its words).
    #[test]
    fn when_the_put_back_fails_too_the_second_renames_error_is_returned() {
        let dir = tempfile::tempdir().unwrap();
        let files = rollback_files(dir.path());
        let (r, calls) = put_back_failing_at(&files, &[2, 3]);
        assert_eq!(r.unwrap_err().to_string(), "rename 2 refused");
        assert_eq!(calls, 3);
        let (exe, previous, failed) = &files;
        assert!(!exe.exists());
        assert_eq!(content(failed).as_deref(), Some(&b"new"[..]));
        assert_eq!(content(previous).as_deref(), Some(&b"old"[..]));
    }

    /// The first rename fails: nothing is moved, and its error is returned.
    #[test]
    fn a_first_rename_that_fails_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let files = rollback_files(dir.path());
        let (r, calls) = put_back_failing_at(&files, &[1]);
        assert_eq!(r.unwrap_err().to_string(), "rename 1 refused");
        assert_eq!(calls, 1);
        let (exe, previous, failed) = &files;
        assert_eq!(content(exe).as_deref(), Some(&b"new"[..]));
        assert_eq!(content(previous).as_deref(), Some(&b"old"[..]));
        assert!(!failed.exists());
    }
}
