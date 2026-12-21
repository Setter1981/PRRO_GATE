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

/// How the Windows service ends (`prro service run`, `main.rs`) after serving returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceEnd {
    /// Report "stopped" with this exit code: `0` — stopped as asked, or handed over to the
    /// helper that starts the service again; any other — a failure that needs somebody to look
    /// (the service stays stopped).
    Stopped(u32),
    /// End the process WITHOUT reporting "stopped": the service manager takes that as a
    /// failure, and the restart actions `prro service install` sets (after 60 s, 60 s, then
    /// 300 s) start the program in place again. The service manager never restarts a service
    /// that REPORTED "stopped", whatever its exit code (review 2026-12-20).
    RestartByServiceManager,
}

/// How the Windows service ends — decided apart from the service manager, so every platform
/// tests it. `start_helper` starts the helper that starts the service again
/// ([`start_service_again_later`] on Windows), for a hand-over.
///
/// * a hand-over — the helper; when it cannot be started, the service manager's restart;
/// * a start that found the database busy ([`super::serve::EXIT_DATABASE_BUSY`], 75: a
///   start awaiting the confirmation of an update, nothing changed — "start me again"), and a
///   start whose rollback stopped on something that may pass by itself
///   ([`super::serve::EXIT_ROLLBACK_UNFINISHED`], the same 75: the next start goes on from
///   where it stopped) — the service manager's restart: reported as "stopped" it would leave
///   the register down;
/// * any other failure — reported, the service stays stopped.
pub fn service_end(
    served: &Result<super::serve::AfterServe, super::serve::ServeFailure>,
    start_helper: impl FnOnce(&Path) -> std::io::Result<()>,
) -> ServiceEnd {
    match served {
        Ok(super::serve::AfterServe::Stopped) => ServiceEnd::Stopped(0),
        Ok(super::serve::AfterServe::HandOver { program, .. }) => match start_helper(program) {
            Ok(()) => {
                tracing::info!("another program is in place; the service starts again");
                ServiceEnd::Stopped(0)
            }
            Err(error) => {
                tracing::error!(%error, "could not start the helper that starts the service again; the service manager starts it again");
                ServiceEnd::RestartByServiceManager
            }
        },
        Err((code, message)) if *code == super::serve::EXIT_DATABASE_BUSY => {
            tracing::error!(error = %message, "the gateway did not start; the service manager starts it again");
            ServiceEnd::RestartByServiceManager
        }
        Err((code, message)) => {
            tracing::error!(error = %message, "the gateway stopped with an error");
            ServiceEnd::Stopped(u32::try_from(*code).unwrap_or(1).max(1))
        }
    }
}

#[cfg(test)]
mod service_end_tests {
    use super::*;
    use crate::update::serve::{AfterServe, EXIT_DATABASE_BUSY};

    fn hand_over() -> Result<AfterServe, crate::update::serve::ServeFailure> {
        Ok(AfterServe::HandOver {
            mode: RestartMode::Respawn,
            program: "prro.exe".into(),
        })
    }

    /// Every way serving ends, as the Windows service ends it: a stop as asked and a hand-over
    /// whose helper started report "stopped" (0); a hand-over whose helper could not be started
    /// and a start that found the database busy end WITHOUT reporting it (the service manager
    /// starts the service again); any other failure reports its code (at least 1) and stays.
    #[test]
    fn the_service_ends_so_that_a_start_meant_to_come_back_does() {
        let never = |_: &Path| -> std::io::Result<()> { panic!("no helper for this end") };
        assert_eq!(
            service_end(&Ok(AfterServe::Stopped), never),
            ServiceEnd::Stopped(0)
        );
        let mut asked = None;
        let end = service_end(&hand_over(), |p| {
            asked = Some(p.to_path_buf());
            Ok(())
        });
        assert_eq!(end, ServiceEnd::Stopped(0));
        assert_eq!(asked.as_deref(), Some(Path::new("prro.exe")));
        assert_eq!(
            service_end(&hand_over(), |_| Err(std::io::Error::other("refused"))),
            ServiceEnd::RestartByServiceManager
        );
        assert_eq!(
            service_end(&Err((EXIT_DATABASE_BUSY, "busy".into())), never),
            ServiceEnd::RestartByServiceManager
        );
        for (code, reported) in [(70, 70), (65, 65), (0, 1), (-3, 1)] {
            assert_eq!(
                service_end(&Err((code, "failed".into())), never),
                ServiceEnd::Stopped(reported),
                "{code}"
            );
        }
    }

    /// A start's update side that did not let it start ends by the failure's KIND
    /// (`update::serve::start_failed`): a rollback stopped on something that may pass ends
    /// WITHOUT reporting "stopped" (the service manager starts it again; `prro serve` exits 75);
    /// one that needs a person reports 70 and stays stopped. The words are passed on unchanged,
    /// and an error that is only words is a person's.
    #[test]
    fn a_rollback_that_may_pass_comes_back_and_one_that_needs_a_person_stays_stopped() {
        use crate::update::apply::{FailureKind, StartFailure};
        use crate::update::serve::start_failed;
        let never = |_: &Path| -> std::io::Result<()> { panic!("no helper for this end") };
        let words = "rollback: the previous program: held (os error 32)";
        let failed = |kind| {
            start_failed(StartFailure {
                kind,
                message: words.into(),
            })
        };
        assert_eq!(
            failed(FailureKind::MayPass),
            (EXIT_CODE_RESTART, words.to_string())
        );
        assert_eq!(
            service_end(&Err(failed(FailureKind::MayPass)), never),
            ServiceEnd::RestartByServiceManager
        );
        assert_eq!(failed(FailureKind::NeedsAPerson), (70, words.to_string()));
        assert_eq!(
            service_end(&Err(failed(FailureKind::NeedsAPerson)), never),
            ServiceEnd::Stopped(70)
        );
        let person = StartFailure::from(words.to_string());
        assert_eq!(person.kind, FailureKind::NeedsAPerson);
        assert_eq!(person.to_string(), words, "shown as its words");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    /// A program that records the arguments it was started with (NUL-separated) and the
    /// hand-over's lock-wait variable, then exits. Each file appears whole (renamed into
    /// place), the arguments last.
    fn recorder(dir: &Path) -> PathBuf {
        let d = dir.display();
        let program = dir.join("prro-new");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\0' \"$@\" > \"{d}/args.tmp\"\n\
                 printf '%s' \"${{{HANDOVER_LOCK_WAIT_ENV}-unset}}\" > \"{d}/env.tmp\"\n\
                 mv \"{d}/env.tmp\" \"{d}/env.out\"\n\
                 mv \"{d}/args.tmp\" \"{d}/args.out\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    /// The hand-over on a console start: the program now in place is REALLY started, with
    /// exactly this process's own arguments, told to wait for the database lock.
    #[test]
    fn respawn_starts_the_program_with_the_same_arguments() {
        assert!(
            std::env::var_os(HANDOVER_LOCK_WAIT_ENV).is_none(),
            "the variable must come from the hand-over, not from this process"
        );
        let dir = tempfile::tempdir().unwrap();
        let program = recorder(dir.path());
        respawn(&program).expect("started");
        let args_file = dir.path().join("args.out");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !args_file.exists() {
            assert!(Instant::now() < deadline, "the program was never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        let recorded = std::fs::read(&args_file).unwrap();
        let mut expected = Vec::new();
        for a in std::env::args_os().skip(1) {
            expected.extend_from_slice(a.as_encoded_bytes());
            expected.push(0);
        }
        assert!(!expected.is_empty(), "this test runs with arguments");
        assert_eq!(recorded, expected);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("env.out")).unwrap(),
            HANDOVER_LOCK_WAIT_SECS.to_string()
        );
    }

    /// A program that is not there, or cannot be run, is an error — never "started".
    #[test]
    fn respawn_reports_a_program_it_cannot_start() {
        let dir = tempfile::tempdir().unwrap();
        assert!(respawn(&dir.path().join("absent")).is_err());
        let not_executable = recorder(dir.path());
        std::fs::set_permissions(&not_executable, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(respawn(&not_executable).is_err());
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.path().join("args.out").exists(), "nothing ran");
    }
}
