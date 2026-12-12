//! The serving process — what `prro serve` does in a console and what the Windows service
//! does under the service manager — with the self-update around it. (In the library, not in
//! `main`, so tests drive it in-process with their own program path and release key.)
//!
//! * The main process lock is taken FIRST, before the update state is read or changed, and is
//!   handed to the core's start ([`crate::App::boot_locked`]): a second instance, or any
//!   command that holds the database for a moment, never touches the update state and is
//!   never a reason to roll back (review B2). A start that awaits the confirmation of an
//!   update waits for the lock patiently; a busy lock ends the start with nothing changed.
//! * Before anything binds or migrates: the update's start-up side
//!   ([`super::apply::on_start`]) — repair an interrupted swap, count a new program's
//!   attempt, or roll back.
//! * A new program confirms inside the supervisor, before the boot reconciliation and the
//!   first request ([`super::controller::UpdateController::confirm_if_pending`], fail
//!   closed); a start that ends before that rolls it back — under the lock.
//! * An install asked for by the update loop or the operator stops the service through its
//!   ordinary graceful stop (invariant #9), then installs ([`super::apply::install`]); if
//!   nothing was swapped the service starts again on this program.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::apply::{self, InstallOptions, InstallOutcome, Layout, StartAction};
use super::controller::UpdateController;
use super::Trust;
use crate::config::AppConfig;
use crate::runtime::singleton::PidLock;
use crate::App;

/// What the caller does when [`serve_gateway`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterServe {
    /// Stopped as asked.
    Stopped,
    /// Another program is now in place (an update was swapped in, or rolled back at start):
    /// hand over to it ([`super::restart`]).
    HandOver {
        mode: super::restart::RestartMode,
        program: PathBuf,
    },
}

/// A serving failure: the exit code and what to tell the operator.
pub type ServeFailure = (i32, String);

/// Exit code of a start that found the database held by another process (EX_TEMPFAIL).
pub const EXIT_DATABASE_BUSY: i32 = 75;

/// How the serving process runs.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// The program the service starts (what an update replaces).
    pub exe: PathBuf,
    /// The release keys, the running version and target.
    pub trust: Trust,
    /// How long a start that awaits an update's confirmation waits for the process lock.
    pub start_lock_wait: Duration,
}

impl ServeOptions {
    /// The running program: its path and the release keys compiled into it.
    pub fn production(exe: PathBuf) -> Self {
        Self {
            exe,
            trust: Trust::production(),
            start_lock_wait: apply::LOCK_WAIT,
        }
    }
}

/// Resolves once the watch says "stop".
async fn stop_seen(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn busy(db: &Path, e: &anyhow::Error) -> ServeFailure {
    (
        EXIT_DATABASE_BUSY,
        format!(
            "boot failed: the database {} is held by another process ({e:#}); nothing was \
             changed",
            db.display()
        ),
    )
}

/// Roll a new program back after a start that did not confirm — under the lock.
async fn roll_back_failed_start(
    layout: &Layout,
    lock: &PidLock,
    why: &str,
) -> Result<(), ServeFailure> {
    let state = super::state::load(&layout.state_file())
        .map_err(|e| (70, format!("update state file: {e}")))?
        .ok_or_else(|| {
            (
                70,
                "update state file vanished during the start".to_string(),
            )
        })?;
    apply::rollback(layout, state, why, lock)
        .await
        .map_err(|e| (70, format!("ROLLBACK FAILED: {e}")))
}

/// Serve until `stop` resolves (module docs).
pub async fn serve_gateway<S>(
    config_path: &Path,
    stop: S,
    options: ServeOptions,
) -> Result<AfterServe, ServeFailure>
where
    S: std::future::Future<Output = ()> + Send + 'static,
{
    let cfg = (|| -> Result<AppConfig, crate::BootError> {
        let text = std::fs::read_to_string(config_path)?;
        AppConfig::from_toml(&text).map_err(|e| crate::BootError::ConfigParse(e.to_string()))
    })()
    .map_err(|e| (e.exit_code(), e.to_string()))?;
    let layout = Layout::for_program(&cfg, options.exe.clone());
    let db = cfg.database.db_path.clone();
    let hand_over = AfterServe::HandOver {
        mode: cfg.updates.restart,
        program: layout.exe.clone(),
    };
    if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            (
                70,
                format!("creating db parent dir {}: {e}", parent.display()),
            )
        })?;
    }

    // The process lock BEFORE the update state is read (review B2). A start awaiting an
    // update's confirmation waits for it (a command may hold it for a moment); any other start
    // fails at once, as it always did.
    let awaiting = apply::awaiting_confirmation(&layout);
    let lock = if awaiting {
        apply::lock_patiently(&db, options.start_lock_wait)
            .await
            .map_err(|e| busy(&db, &e))?
    } else {
        // As `App::boot` always answered a busy lock (exit code and text unchanged).
        crate::runtime::singleton::acquire(&db).map_err(|e| {
            let boot = crate::BootError::Internal(format!("singleton lock: {e}"));
            (boot.exit_code(), format!("boot failed: {boot}"))
        })?
    };
    // Self-update (f)(g): BEFORE anything binds or any migration runs.
    let start = apply::on_start(&layout, &lock).await.map_err(|e| (70, e))?;
    if start == StartAction::RolledBack {
        return Ok(hand_over);
    }
    let mut confirm_pending = start == StartAction::ConfirmAfterBoot;
    let mut lock = Some(lock);

    // The stop, seen by every serving round (an install that changed nothing serves again).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop.await;
        let _ = stop_tx.send(true);
    });

    loop {
        // After an install that changed nothing the lock is taken again — patiently: a write
        // path the grace cut short may still hold the stopped app for a moment.
        let held = match lock.take() {
            Some(held) => held,
            None => apply::lock_patiently(&db, options.start_lock_wait)
                .await
                .map_err(|e| busy(&db, &e))?,
        };
        let app = match App::boot_locked(cfg.clone(), held).await {
            Ok(app) => app,
            Err(e) if confirm_pending => {
                // The lock went with the failed start: take it again. Busy — somebody else
                // has the database: stop, change nothing; the next start counts again.
                let again = crate::runtime::singleton::acquire(&db).map_err(|e| busy(&db, &e))?;
                roll_back_failed_start(
                    &layout,
                    &again,
                    &format!("the new program did not start: {e}"),
                )
                .await?;
                return Ok(hand_over);
            }
            Err(e) => return Err((e.exit_code(), format!("boot failed: {e}"))),
        };
        let controller = UpdateController::new(
            cfg.updates.clone(),
            layout.clone(),
            options.trust.clone(),
            config_path.to_path_buf(),
        );
        controller.set_confirm_pending(confirm_pending);
        app.attach_updates(controller.clone());
        let result = if app.config().supervisor.enabled {
            // RS-1 M3 — runtime supervisor (composition root + boot
            // recovery + drain/probe loops).  Gated by config; default
            // off → the M1-idle branch below, byte-identical to before.
            tracing::info!(
                version = env!("CARGO_PKG_VERSION"),
                "prro starting (M3 — supervisor enabled)"
            );
            let mut rx = stop_rx.clone();
            let asked = controller.clone();
            let shutdown = async move {
                tokio::select! {
                    () = stop_seen(&mut rx) => {}
                    () = asked.install_requested() => {}
                }
            };
            crate::runtime::supervisor::run(app, shutdown).await
        } else {
            tracing::info!(
                version = env!("CARGO_PKG_VERSION"),
                "prro listening (M1 — idle; supervisor disabled)"
            );
            // Nothing is served: a pending update is confirmed at once.
            let confirmed = controller.confirm_if_pending(app.db()).await;
            if confirmed.is_ok() {
                stop_seen(&mut stop_rx.clone()).await;
            }
            app.db().close().await;
            app.db_secure().close().await;
            drop(app);
            confirmed
        };
        // A new program that stopped before it confirmed is rolled back — under the lock.
        if confirm_pending && apply::awaiting_confirmation(&layout) {
            let why = match &result {
                Err(e) => format!("the new program stopped before it confirmed: {e:#}"),
                Ok(()) => "the new program stopped before it confirmed".to_string(),
            };
            let again = apply::lock_patiently(&db, options.start_lock_wait)
                .await
                .map_err(|e| busy(&db, &e))?;
            roll_back_failed_start(&layout, &again, &why).await?;
            return Ok(hand_over);
        }
        confirm_pending = false;
        result.map_err(|e| (1, format!("{e:#}")))?;
        if *stop_rx.borrow() {
            return Ok(AfterServe::Stopped);
        }
        let Some(staged) = controller.take_install_request() else {
            return Ok(AfterServe::Stopped);
        };
        drop(controller);
        let install_options = InstallOptions {
            config_path: config_path.to_path_buf(),
            preflight_timeout: Duration::from_secs(cfg.updates.preflight_timeout_secs),
            from_version: options.trust.running(),
            interrupt_after: None,
        };
        match apply::install(&layout, &staged, &install_options).await {
            InstallOutcome::Swapped => return Ok(hand_over),
            InstallOutcome::NotInstalled(reason) => {
                tracing::warn!(target: "prro::update", %reason, "the update was not installed; serving again on this program");
            }
            InstallOutcome::Interrupted(step) => {
                return Err((70, format!("install interrupted after {step:?}")));
            }
        }
        if *stop_rx.borrow() {
            return Ok(AfterServe::Stopped);
        }
    }
}
