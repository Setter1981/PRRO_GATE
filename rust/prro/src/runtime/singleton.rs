//! Cross-platform exclusive process locks backed by OS file locks.
//!
//! **The main lock** (`<db>.pid`, [`acquire`]) — at most one prro process works on a given
//! database at a time: the service (`serve`), `migrate`, `doctor`, and every admin command
//! take it.
//!
//! **Two role locks** let a command that only writes SETTINGS (a cashier, a register) run
//! beside a running service instead of requiring it to be stopped
//! ([`acquire_for_settings`]):
//!
//! * `<db>.serve.lock` ([`acquire_serving`]) — held by the service for as long as it
//!   serves. The main lock alone cannot say WHO holds it; this one says "a service does";
//! * `<db>.admin.lock` — held by the one settings command that is running beside the
//!   service, so two of them never interleave.
//!
//! A lock here is an OS lock on an open file: it is released when the returned [`PidLock`]
//! is dropped and when its process ends, however it ends — a "stale" lock cannot exist, so
//! a busy lock always means a live holder.

use anyhow::{anyhow, Context};
use fs4::fs_std::FileExt;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAIN_SUFFIX: &str = ".pid";
const SERVING_SUFFIX: &str = ".serve.lock";
const SETTINGS_SUFFIX: &str = ".admin.lock";

#[derive(Debug)]
pub struct PidLock {
    /// Hold the file handle for the lock's lifetime.  Drop releases.
    _file: File,
    pub lock_path: PathBuf,
}

/// The lock file of `db_path` for one role.
fn lock_path(db_path: &Path, suffix: &str) -> PathBuf {
    // Append the suffix rather than replacing the extension via
    // `with_extension(..)` — otherwise `prro.sqlite3` and any sibling
    // `prro.<other-ext>` would collapse onto the same lock and
    // over-lock distinct databases that happen to share a file stem.
    let mut s: OsString = db_path.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

/// Try to take one lock. `Ok(None)` — it is held by a live process.
fn try_acquire(db_path: &Path, suffix: &str) -> anyhow::Result<Option<PidLock>> {
    let lock_path = lock_path(db_path, suffix);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating lock dir {}", parent.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening lock file {}", lock_path.display()))?;
    if file.try_lock_exclusive().is_err() {
        return Ok(None);
    }
    // Truncate stale PID from a prior run, then write ours.  Failure here
    // means the lock IS held but the PID file is unhelpful for diagnostics —
    // surface the error rather than silently leaving an empty/stale file.
    file.set_len(0)
        .with_context(|| format!("truncating lock file {}", lock_path.display()))?;
    let mut writer = &file;
    writer
        .write_all(std::process::id().to_string().as_bytes())
        .with_context(|| format!("writing PID to lock file {}", lock_path.display()))?;
    Ok(Some(PidLock {
        _file: file,
        lock_path,
    }))
}

/// Is a settings command running beside a service right now? Looks without leaving a file
/// behind: a lock file that was never created was never held.
fn settings_command_running(db_path: &Path) -> bool {
    let path = lock_path(db_path, SETTINGS_SUFFIX);
    match OpenOptions::new().read(true).write(true).open(&path) {
        // Taken and released at once: it was free.
        Ok(file) => file.try_lock_exclusive().is_err(),
        Err(_) => false,
    }
}

/// Take the main lock: this process is the only one working on the database — for a
/// COMMAND that may change it (`migrate`, every admin command, `App::boot`).
///
/// Refused while an update of this program is pending or being rolled back
/// ([`crate::update::state::writing_commands_gate`]): a rollback would silently undo what
/// the command changed (review R2-1). This is the ONE place every such command passes.
pub fn acquire(db_path: &Path) -> anyhow::Result<PidLock> {
    crate::update::state::writing_commands_gate().map_err(|why| anyhow!(why))?;
    acquire_without_update_gate(db_path)
}

/// [`acquire`] without the update gate — only for the serving process and the update's own
/// steps (`update::serve`, `update::apply`), for `doctor` (read-only diagnostics) and for
/// `admin update resolve`.
pub fn acquire_without_update_gate(db_path: &Path) -> anyhow::Result<PidLock> {
    let lock = try_acquire(db_path, MAIN_SUFFIX)?.ok_or_else(|| {
        anyhow!(
            "another prro process is already running (lock at {})",
            lock_path(db_path, MAIN_SUFFIX).display()
        )
    })?;
    // A settings command that ran beside a service may outlive it by a moment. Whoever
    // takes the database to itself next (a restore, a migration, a new service) waits for
    // that command to finish rather than work under it.
    if settings_command_running(db_path) {
        return Err(anyhow!(
            "a settings command is still running on this database (lock at {}) — try again \
             in a moment",
            lock_path(db_path, SETTINGS_SUFFIX).display()
        ));
    }
    Ok(lock)
}

/// The service's own mark, taken once it serves and held until it stops. Taken IN ADDITION
/// to the main lock: it is what tells a settings command that the holder of the main lock
/// is a service it may run beside.
pub fn acquire_serving(db_path: &Path) -> anyhow::Result<PidLock> {
    try_acquire(db_path, SERVING_SUFFIX)?.ok_or_else(|| {
        anyhow!(
            "another prro service is already serving this database (lock at {})",
            lock_path(db_path, SERVING_SUFFIX).display()
        )
    })
}

/// [`acquire_serving`], tried up to `attempts` times, `pause` apart. A settings command that
/// is looking at who holds the database takes the mark itself for an instant; that instant
/// must not refuse a service its start. The answer of the last attempt is the answer.
pub async fn acquire_serving_patiently(
    db_path: &Path,
    attempts: u32,
    pause: std::time::Duration,
) -> anyhow::Result<PidLock> {
    for _ in 1..attempts {
        if let Ok(mark) = acquire_serving(db_path) {
            return Ok(mark);
        }
        tokio::time::sleep(pause).await;
    }
    acquire_serving(db_path)
}

/// How a settings command got to run.
#[derive(Debug)]
pub enum SettingsLock {
    /// Nobody else is on the database: the command holds the main lock, as it always did.
    Alone(PidLock),
    /// A service is serving: the command runs beside it, holding the settings lock. It must
    /// not migrate the database and must write nothing but settings; the service picks
    /// the change up by itself.
    BesideService(PidLock),
}

/// Why a settings command may not run now.
#[derive(Debug, thiserror::Error)]
pub enum SettingsRefused {
    #[error(
        "another prro command is working on this database (lock at {0}) — wait for it to \
         finish"
    )]
    OtherCommand(PathBuf),
    #[error(
        "another settings command is running beside the service (lock at {0}) — wait for \
         it to finish"
    )]
    OtherSettingsCommand(PathBuf),
    #[error("lock file: {0}")]
    Io(String),
}

/// Take what a command that only writes settings needs: the database to itself when nobody
/// is on it, or a place beside a running service.
///
/// Beside anything else — a restore, a migration, a diagnosis, an admin command that needs
/// the database to itself — it is refused: only a SERVICE is known to cope with settings
/// changing under it.
pub fn acquire_for_settings(db_path: &Path) -> Result<SettingsLock, SettingsRefused> {
    // The same update gate as [`acquire`] (review R2-1).
    crate::update::state::writing_commands_gate().map_err(SettingsRefused::Io)?;
    let io = |e: anyhow::Error| SettingsRefused::Io(format!("{e:#}"));
    if let Some(main) = try_acquire(db_path, MAIN_SUFFIX).map_err(io)? {
        if settings_command_running(db_path) {
            return Err(SettingsRefused::OtherSettingsCommand(lock_path(
                db_path,
                SETTINGS_SUFFIX,
            )));
        }
        return Ok(SettingsLock::Alone(main));
    }
    // The main lock is held. By a service? Then its mark is held too; if we can take the
    // mark ourselves, the holder is something else. (The mark is dropped again at once.)
    if try_acquire(db_path, SERVING_SUFFIX).map_err(io)?.is_some() {
        return Err(SettingsRefused::OtherCommand(lock_path(
            db_path,
            MAIN_SUFFIX,
        )));
    }
    match try_acquire(db_path, SETTINGS_SUFFIX).map_err(io)? {
        Some(beside) => Ok(SettingsLock::BesideService(beside)),
        None => Err(SettingsRefused::OtherSettingsCommand(lock_path(
            db_path,
            SETTINGS_SUFFIX,
        ))),
    }
}

/// The settings lock, taken by the SERVICE itself for one settings change made on its admin
/// page: so that change and a settings command running beside the service
/// ([`acquire_for_settings`]) never interleave — whichever comes second is refused and can
/// be repeated in a moment. The service already holds the main lock and its serving mark;
/// this takes only `<db>.admin.lock`, and gives it back when the returned lock is dropped.
pub fn acquire_settings_in_service(db_path: &Path) -> Result<PidLock, SettingsRefused> {
    let io = |e: anyhow::Error| SettingsRefused::Io(format!("{e:#}"));
    try_acquire(db_path, SETTINGS_SUFFIX)
        .map_err(io)?
        .ok_or_else(|| SettingsRefused::OtherSettingsCommand(lock_path(db_path, SETTINGS_SUFFIX)))
}

/// Who holds the database, as a command that may hand its work to a running service sees it
/// ([`who_holds`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// Nobody: the command may take the database to itself.
    Nobody,
    /// A service is serving it (the main lock AND the service's mark are held).
    Service,
    /// Something else holds the main lock — another command, a migration, a service still
    /// starting or one without its supervisor.
    OtherCommand,
}

/// Look at who holds the database, without keeping anything: each lock taken to look is given
/// back at once. The answer can be stale by the time it is used — a command acting on `Nobody`
/// still takes the main lock itself (and is refused if someone came first); one acting on
/// `Service` still needs the service to answer.
pub fn who_holds(db_path: &Path) -> anyhow::Result<Holder> {
    if try_acquire(db_path, MAIN_SUFFIX)?.is_some() {
        return Ok(Holder::Nobody);
    }
    if try_acquire(db_path, SERVING_SUFFIX)?.is_some() {
        return Ok(Holder::OtherCommand);
    }
    Ok(Holder::Service)
}
