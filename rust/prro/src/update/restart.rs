//! Handing over to the program now in place (after a swap, or after a rollback at start).
//!
//! How the gateway is run decides how:
//!
//! * **`prro serve` in a console or a scheduled task** (`windows/setup/rehearsal.ps1`, a
//!   logon autostart) — [`RestartMode::Respawn`]: the program at the same path is started
//!   with the same arguments, and this process exits `0` once it has let go of everything
//!   (the database lock was released before the hand-over; the new process takes it).
//! * **a service manager that starts the program again by itself** (systemd
//!   `Restart=on-failure`, or `RestartForceExitStatus=75`) — [`RestartMode::Exit`]: exit with
//!   [`EXIT_CODE_RESTART`] (75, EX_TEMPFAIL), nothing spawned.
//! * **the Windows service** (`prro service run`) — the service manager does not start a
//!   service that STOPPED by itself (its restart actions are for crashes), so before the
//!   service reports "stopped" it starts a small detached helper, `prro service start-again
//!   --name <name>`, of the program now in place; the helper waits until the service is
//!   stopped and starts it (`runtime::service::windows::start_again`).

use std::path::Path;

pub use crate::config::RestartMode;

/// The exit code that asks a service manager to start the program again.
pub const EXIT_CODE_RESTART: i32 = 75;

/// Start `program` with this process's own arguments (stdio inherited). Blocking, quick.
pub fn respawn(program: &Path) -> std::io::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::Command::new(program)
        .args(args)
        // The new process may start before this one has exited and let go of the
        // database: it waits for the lock instead of refusing at once (review R2-4).
        .env(HANDOVER_LOCK_WAIT_ENV, HANDOVER_LOCK_WAIT_SECS.to_string())
        .spawn()?;
    Ok(())
}

/// Set on a process started by a hand-over: how long its start waits for the database lock.
pub const HANDOVER_LOCK_WAIT_ENV: &str = "PRRO_HANDOVER_LOCK_WAIT_SECS";
/// The predecessor exits right after the hand-over; a minute is plenty.
pub const HANDOVER_LOCK_WAIT_SECS: u64 = 60;

/// Hand over the console way ([`RestartMode`]): never returns.
pub fn hand_over_and_exit(mode: RestartMode, program: &Path) -> ! {
    match mode {
        RestartMode::Respawn => match respawn(program) {
            Ok(()) => {
                tracing::info!(target: "prro::update", program = %program.display(), "started the program now in place; exiting");
                std::process::exit(0)
            }
            Err(e) => {
                tracing::error!(target: "prro::update", error = %e, "could not start the program now in place; exiting for a restart");
                std::process::exit(EXIT_CODE_RESTART)
            }
        },
        RestartMode::Exit => {
            tracing::info!(target: "prro::update", "exiting for the service manager to start the program now in place");
            std::process::exit(EXIT_CODE_RESTART)
        }
    }
}

/// The Windows service's way: a detached `prro service start-again --name <name>` of the
/// program now in place, which starts the service once it has stopped.
#[cfg(windows)]
pub fn start_service_again_later(program: &Path, service_name: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    std::process::Command::new(program)
        .args(["service", "start-again", "--name", service_name])
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}
