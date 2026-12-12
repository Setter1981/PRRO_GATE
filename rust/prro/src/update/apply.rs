//! Installing a staged package, and the start-up that follows it.
//!
//! **The install** ([`install`]) runs after the service has stopped serving — the
//! supervisor's own graceful stop (invariant #9: the ingress stopped taking requests, every
//! write path and loop was joined under the shutdown grace). Each step is written to the
//! state file BEFORE it is taken and audited:
//!
//! * (a) take the process lock (nobody else on the databases) and look again: the same
//!   [`decide`] over the ledger — a document resting in a pre-sign state or SENDING, or (for
//!   a normal release) a shift not closed, and nothing is installed;
//! * (b) back up both databases (`db::backup::snapshot`: `VACUUM INTO`, verified);
//! * (c) **pre-flight**: the NEW program runs `update-preflight` as a child against COPIES of
//!   the backups, bounded by a timeout ([`run_preflight_child`]). It cannot start, it times
//!   out, it fails, or it reports another version → the package is discarded, the state says
//!   why, and the caller serves again on the old program. Nothing was swapped;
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
//! rename, state `rolled_back`, a CRITICAL audit row. Nothing after `confirmed` ever restores
//! the old database.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use super::decision::{decide, read_ledger, Snapshot};
use super::manifest::{verify_package, Release, Version};
use super::preflight::Verdict;
use super::state::{self, with_suffix, Phase, UpdateState, STATE_SCHEMA_VERSION};
use super::{audit, events};
use crate::db::models::enums::Severity;

/// Starts of a new program that may fail to confirm before it is rolled back.
pub const MAX_START_ATTEMPTS: u32 = 3;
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

/// A verified package waiting in the staging directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub release: Release,
    pub package: PathBuf,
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
    }
}

/// Take the process lock, waiting up to `wait` for its holder to let go.
pub async fn lock_patiently(
    db_path: &Path,
    wait: Duration,
) -> anyhow::Result<crate::runtime::singleton::PidLock> {
    let deadline = Instant::now() + wait;
    loop {
        match crate::runtime::singleton::acquire(db_path) {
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
    tracing::warn!(target: "prro::update", %reason, "update not installed");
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
    InstallOutcome::NotInstalled(reason)
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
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

    // (a) Look again, under the lock: the same decision, over what the ledger holds.
    let (documents_in_flight, unclosed_shifts) = match read_ledger(main).await {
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
    let snapshot = Snapshot {
        write_paths_running: 0,
        documents_in_flight,
        operator_actions_running: 0,
        unclosed_shifts,
    };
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
    let needed = 2 * (file_size(&layout.db_path) + file_size(&layout.secure_db_path))
        + super::fetch::FREE_SPACE_MARGIN_BYTES;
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
        std::fs::File::open(&incoming)?.sync_all()?;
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
    let verdict = match copied {
        Err(e) => Err(format!("copying the backups for the pre-flight: {e}")),
        Ok(_) => {
            let (program, config) = (incoming.clone(), opts.config_path.clone());
            let (db, sdb) = (copy_main.clone(), copy_secure.clone());
            let (timeout, version) = (opts.preflight_timeout, release.version);
            tokio::task::spawn_blocking(move || {
                run_preflight_child(&program, &config, &db, &sdb, timeout, version)
            })
            .await
            .unwrap_or_else(|e| Err(format!("the pre-flight stopped: {e}")))
        }
    };
    remove_db_copy(&copy_main);
    remove_db_copy(&copy_secure);
    match verdict {
        Err(reason) => {
            // Discard the package: the next check downloads it again only if it changed.
            let _ = std::fs::remove_file(&staged.package);
            let _ = std::fs::remove_file(&incoming);
            return not_installed(
                layout,
                main,
                st,
                events::PREFLIGHT_FAILED,
                Severity::Error,
                format!("the new program's pre-flight failed: {reason}"),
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
    if let Err(e) = std::fs::rename(&incoming, &layout.exe) {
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
    std::fs::rename(&layout.exe, &previous)?;
    state::sync_dir_of(&previous);
    Ok(())
}

/// Undo [`keep_current_as_previous`]: Windows renames the program back if its name is free;
/// Unix removes the hard link (review S1 — a `.previous` left behind must never later be
/// taken for the trace of a swap).
fn undo_keep_previous(layout: &Layout) {
    #[cfg(not(unix))]
    if !layout.exe.exists() {
        let _ = std::fs::rename(layout.previous(), &layout.exe);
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
            ["SystemRoot", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR", "PATH"]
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

fn unreadable(path: &Path, e: impl std::fmt::Display) -> String {
    format!(
        "the update state file {} is unreadable ({e}); the program does not start without \
         knowing whether an update awaits confirmation — see docs/operations/self-update.md",
        path.display()
    )
}

/// The start-up side (module docs). `Err` — do not start (a state file that cannot be read,
/// or a rollback that could not put the databases back).
///
/// `held` is the proof that the caller holds the main process lock (review B2): the state is
/// read and changed only by the one process that owns the databases, never by a second
/// instance that happens to start beside it.
pub async fn on_start(
    layout: &Layout,
    held: &crate::runtime::singleton::PidLock,
) -> Result<StartAction, String> {
    let path = layout.state_file();
    let Some(mut st) = state::load(&path).map_err(|e| unreadable(&path, e))? else {
        return Ok(StartAction::Proceed);
    };
    match st.phase {
        Phase::Confirmed | Phase::RolledBack | Phase::NotInstalled => Ok(StartAction::Proceed),
        Phase::RollbackRefused => Err(format!(
            "an update rollback was REFUSED ({}); the program does not start until the \
             operator decides — see docs/operations/self-update.md, \"rollback refused\"",
            st.last_result.clone().unwrap_or_default()
        )),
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
            let swapped = st.package_sha256.as_deref() == Some(current.as_str());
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
) -> Result<StartAction, String> {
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
    tracing::warn!(
        target: "prro::update",
        to_version = %st.to_version,
        attempt = st.attempts,
        "this start confirms the update — or rolls it back"
    );
    Ok(StartAction::ConfirmAfterBoot)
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
/// chain with the tax service. (A live ledger that cannot be read at all — a start that failed
/// on a damaged database — is rolled back: it is set aside, never deleted.)
pub async fn rollback(
    layout: &Layout,
    mut st: UpdateState,
    reason: &str,
    _held: &crate::runtime::singleton::PidLock,
) -> Result<(), String> {
    if st.phase == Phase::Confirmed {
        return Err(format!(
            "{} is confirmed: it may have served requests, so the old database is not \
             restored",
            st.to_version
        ));
    }
    let path = layout.state_file();
    tracing::error!(target: "prro::update", %reason, "rolling the update back");
    st.phase = Phase::RollingBack;
    st.last_result = Some(reason.to_string());
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    if !st.db_restored {
        let (Some(main_backup), Some(secure_backup)) =
            (st.backup_main.clone(), st.backup_secure.clone())
        else {
            return Err("the rollback has no pre-update backup to restore".into());
        };
        match documents_not_in_backup(&st.db_path, &main_backup).await {
            Ok(Some(newer)) => {
                let refusal = format!(
                    "the live ledger holds documents the pre-update backup does not ({newer}); \
                     restoring it would lose them — the rollback is refused"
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
                return Err(refusal);
            }
            Ok(None) => {}
            Err(e) => tracing::error!(
                target: "prro::update",
                error = %e,
                "the live ledger cannot be read; it is set aside by the rollback, not deleted"
            ),
        }
        // Unique within the second (review N4): two rollbacks in one second never collide.
        let stamp = format!(
            "{}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            &uuid::Uuid::now_v7().simple().to_string()[24..]
        );
        use crate::db::restore::{restore_one, DatabaseKind};
        restore_one(&main_backup, &st.db_path, DatabaseKind::Main, &stamp)
            .await
            .map_err(|e| format!("rollback: restoring the main database: {e}"))?;
        restore_one(
            &secure_backup,
            &st.secure_db_path,
            DatabaseKind::Secure,
            &stamp,
        )
        .await
        .map_err(|e| format!("rollback: restoring the secure database: {e}"))?;
        st.db_restored = true;
        state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    }
    if layout.previous().exists() {
        put_previous_back(layout).map_err(|e| format!("rollback: the previous program: {e}"))?;
    }
    st.phase = Phase::RolledBack;
    st.last_result = Some(format!("rolled back to {}: {reason}", st.from_version));
    state::store(&path, &st).map_err(|e| unreadable(&path, e))?;
    if let Ok(pool) = crate::db::open_pool_no_migrate(&st.db_path).await {
        audit(
            &pool,
            events::ROLLED_BACK,
            Severity::Critical,
            &serde_json::json!({
                "from_version": st.from_version, "to_version": st.to_version,
                "attempts": st.attempts, "reason": reason,
            }),
        )
        .await;
        pool.close().await;
    }
    Ok(())
}

/// Per register: how many documents and the highest number.
async fn ledger_extent(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::BTreeMap<String, (i64, i64)>> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT fiscal_number, COUNT(*), COALESCE(MAX(lnd), 0) FROM fiscal_documents \
         GROUP BY fiscal_number",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(f, n, m)| (f, (n, m))).collect())
}

/// Does the live ledger hold documents the backup does not? `Ok(Some(description))` — yes.
pub async fn documents_not_in_backup(live: &Path, backup: &Path) -> Result<Option<String>, String> {
    let open_ro = |p: &Path| {
        let url = format!("sqlite:{}?mode=ro", p.display());
        async move {
            let options =
                <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&url)?;
            sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
        }
    };
    // The live database may be in WAL mode without its companions: opened as the gateway
    // opens it (no migration), and only read.
    let live_pool = crate::db::open_pool_no_migrate(live)
        .await
        .map_err(|e| format!("live ledger: {e:#}"))?;
    let live_extent = ledger_extent(&live_pool).await;
    live_pool.close().await;
    let live_extent = live_extent.map_err(|e| format!("live ledger: {e}"))?;
    let backup_pool = open_ro(backup).await.map_err(|e| format!("backup: {e}"))?;
    let backup_extent = ledger_extent(&backup_pool).await;
    backup_pool.close().await;
    let backup_extent = backup_extent.map_err(|e| format!("backup: {e}"))?;
    let newer: Vec<String> = live_extent
        .iter()
        .filter(|(f, (n, m))| match backup_extent.get(*f) {
            Some((bn, bm)) => n > bn || m > bm,
            None => *n > 0,
        })
        .map(|(f, (n, m))| {
            let (bn, bm) = backup_extent.get(f).copied().unwrap_or((0, 0));
            format!("{f}: {n} documents up to number {m}, the backup {bn} up to {bm}")
        })
        .collect();
    Ok((!newer.is_empty()).then(|| newer.join("; ")))
}

fn put_previous_back(layout: &Layout) -> std::io::Result<()> {
    let failed = layout.failed();
    let _ = std::fs::remove_file(&failed);
    #[cfg(unix)]
    {
        let _ = std::fs::hard_link(&layout.exe, &failed);
    }
    #[cfg(not(unix))]
    {
        if layout.exe.exists() {
            std::fs::rename(&layout.exe, &failed)?;
        }
    }
    std::fs::rename(layout.previous(), &layout.exe)?;
    state::sync_dir_of(&layout.exe);
    Ok(())
}
