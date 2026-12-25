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
//! * A release staged before this start is installed before the core serves, when the rules
//!   allow ([`super::controller::UpdateController::install_at_start`]) — at the first serving
//!   round of the process only.
//! * An install asked for by the update loop or the operator stops the service through its
//!   ordinary graceful stop (invariant #9), then installs ([`super::apply::install`]); if
//!   nothing was swapped the service starts again on this program.
//! * The cash-register program always gets an answer while this process lives: its listeners
//!   are bound once, right after the start-up side above, and kept across the serving rounds
//!   ([`ListenerFronts`]). Until a core serves, every route answers [`STARTING`]; when an
//!   install is asked for, the fronts answer [`UPDATING`] BEFORE the core's graceful stop begins
//!   (a request the core was already answering finishes — its stop waits for it), through the
//!   backup, the pre-flight and the swap, up to this process's end. An install that changed
//!   nothing: [`STARTING`] again, then the real routers of the next round.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::apply::{self, InstallOptions, InstallOutcome, Layout, StartAction};
use super::controller::UpdateController;
use super::Trust;
use crate::config::AppConfig;
use crate::runtime::ingress::dto::PendingRestart;
use crate::runtime::ingress::fronts::{FixedRefusal, ListenerFronts};
use crate::App;

/// What every route answers while this process starts — its listeners are bound and its core
/// does not serve yet (the databases being opened, the start-up recovery). The start takes
/// seconds: ask again in 5.
pub const STARTING: FixedRefusal = FixedRefusal {
    code: prro_ingress_contract::GATEWAY_STARTING,
    retry_after_secs: 5,
    message: "Програма запускається. Повторіть операцію за кілька секунд.",
};

/// What every route answers while an install runs: from before the core's stop through the
/// backup, the pre-flight and the swap to this process's end (then the new program's
/// [`STARTING`]). An install on a pilot-sized ledger takes some ten to forty seconds — the
/// stop, a `VACUUM INTO` of both databases, the new program's pre-flight on copies, the swap and
/// the new start; 30 s asks again within that span, and the cashier's text says "a minute".
pub const UPDATING: FixedRefusal = FixedRefusal {
    code: prro_ingress_contract::GATEWAY_UPDATING,
    retry_after_secs: 30,
    message: "Програма оновлюється. Повторіть операцію за хвилину.",
};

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

/// Exit code of a start whose rollback stopped on something that may pass by itself
/// ([`apply::FailureKind::MayPass`]): "start me again", the code a hand-over already exits with
/// for a service manager.
pub const EXIT_ROLLBACK_UNFINISHED: i32 = super::restart::EXIT_CODE_RESTART;

/// How a start ends whose update side did not let it start, by the failure's kind: a rollback
/// stopped on something that may pass — [`EXIT_ROLLBACK_UNFINISHED`] (75): the Windows service
/// ends WITHOUT reporting "stopped", so the service manager's restart actions start it again
/// ([`super::restart::service_end`]); `prro serve` exits 75 — a systemd unit with
/// `Restart=on-failure` starts it again, a plain console or a scheduled task does not. Anything
/// else — 70: the Windows service reports "stopped" and stays stopped. The words stay what
/// they are.
pub fn start_failed(failure: apply::StartFailure) -> ServeFailure {
    match failure.kind {
        apply::FailureKind::MayPass => (EXIT_ROLLBACK_UNFINISHED, failure.message),
        apply::FailureKind::NeedsAPerson => (70, failure.message),
    }
}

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
            trust: production_trust(),
            start_lock_wait: apply::LOCK_WAIT,
        }
    }
}

/// The release keys compiled in. TEST SEAM (`test-support` builds only — a compile error in
/// an optimised build, `lib.rs`): `PRRO_TEST_RELEASE_PUBLIC_KEY` (64 hex) adds a key, so a
/// test can drive the real binary's update loop. The second signature's rehearsal root
/// (`PRRO_TEST_RELEASE_ROOT`, the shared crate's seam — the release tool's test build reads the
/// same one) rides with either: [`Trust::production`] took it.
fn production_trust() -> Trust {
    #[cfg(feature = "test-support")]
    if let Some(key) = std::env::var("PRRO_TEST_RELEASE_PUBLIC_KEY")
        .ok()
        .and_then(|h| super::manifest::from_hex::<32>(h.trim()))
    {
        let t = Trust::production();
        return Trust::for_test(vec![key], t.running(), t.target()).with_root(t.root().clone());
    }
    Trust::production()
}

/// TEST SEAM (`test-support` builds only — a compile error in an optimised build, `lib.rs`;
/// for the Windows smoke's rollback, `scripts/windows/update-smoke.ps1`): while the file that
/// `PRRO_TEST_START_FAILS_FLAG` names exists, a start that awaits the confirmation of an
/// update fails after its attempt is counted and before the core starts — as a start that
/// cannot boot does (one attempt; the start past the cap rolls back). Read once, at the start.
#[cfg(feature = "test-support")]
fn test_start_fails() -> bool {
    std::env::var_os("PRRO_TEST_START_FAILS_FLAG").is_some_and(|f| Path::new(&f).exists())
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
    // A config that cannot be read or parsed is a failed boot like any other: the same words
    // as before this module existed (`boot failed: …` — the Windows smoke test and support
    // read the service log for them).
    .map_err(|e| (e.exit_code(), format!("boot failed: {e}")))?;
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
    // A process started by a hand-over waits for its predecessor to let go (review R2-4).
    let handover_wait = std::env::var(super::restart::HANDOVER_LOCK_WAIT_ENV)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs);
    let awaiting = apply::awaiting_confirmation(&layout);
    let lock = if awaiting || handover_wait.is_some() {
        let wait = handover_wait
            .unwrap_or_default()
            .max(options.start_lock_wait);
        apply::lock_patiently(&db, wait)
            .await
            .map_err(|e| busy(&db, &e))?
    } else {
        // As `App::boot` always answered a busy lock (exit code and text unchanged).
        crate::runtime::singleton::acquire_without_update_gate(&db).map_err(|e| {
            let boot = crate::BootError::Internal(format!("singleton lock: {e}"));
            (boot.exit_code(), format!("boot failed: {boot}"))
        })?
    };
    // Self-update (f)(g): BEFORE anything binds or any migration runs.
    let start = apply::on_start(&layout, &lock)
        .await
        .map_err(start_failed)?;
    if start == StartAction::RolledBack {
        return Ok(hand_over);
    }
    let mut confirm_pending = start == StartAction::ConfirmAfterBoot;
    #[cfg(feature = "test-support")]
    if confirm_pending && test_start_fails() {
        tracing::error!(target: "prro::update", "test seam: this start fails before it confirms; it is tried again");
        return Ok(hand_over);
    }
    let mut lock = Some(lock);

    // The stop, seen by every serving round (an install that changed nothing serves again).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop.await;
        let _ = stop_tx.send(true);
    });

    // What the status route shows of a release waiting for its moment (published by each
    // round's update controller, read by the fronts at every status request).
    let (notes_tx, notes_rx) = tokio::sync::watch::channel(None::<PendingRestart>);
    let notes_tx = Arc::new(notes_tx);
    // The listeners, bound once and kept across the rounds (module docs). Only where a core will
    // serve them (the supervisor on) — the M1-idle start binds nothing, as before. Best effort:
    // listeners that cannot be bound here are left to the supervisor, which binds them as it
    // always did and fails the start the same way (never a reason to roll a new program back
    // before it even started).
    let fronts = if cfg.supervisor.enabled {
        match ListenerFronts::bind(&cfg.listeners, Some(STARTING), Some(notes_rx)).await {
            Ok(fronts) => {
                fronts.open();
                Some(Arc::new(fronts))
            }
            Err(e) => {
                tracing::warn!(target: "prro::update", error = %format!("{e:#}"), "the listeners were not bound before the start; the supervisor binds them");
                None
            }
        }
    } else {
        None
    };

    let mut first_round = true;
    loop {
        // After an install that changed nothing the lock is taken again — patiently: a write
        // path the grace cut short may still hold the stopped app for a moment.
        let held = match lock.take() {
            Some(held) => held,
            None => match apply::lock_patiently(&db, options.start_lock_wait).await {
                Ok(held) => held,
                // Still held — by this very process (a task the grace cut short keeps the
                // stopped app): a fresh process of the SAME program takes over; this one's
                // exit releases whatever the stray task held (review R2-4).
                Err(e) => {
                    tracing::warn!(target: "prro::update", error = %e, "the database is still held after an install that changed nothing; handing over to a fresh process");
                    return Ok(hand_over);
                }
            },
        };
        let app = match App::boot_locked(cfg.clone(), held).await {
            Ok(app) => app,
            // A pending start that fails is ONE attempt (already counted by `on_start`): hand
            // over to try again; the start past the cap rolls back (review R2-5). A transient
            // error (an antivirus holding the file during `quick_check`) never rolls back a
            // good update at once.
            Err(e) if confirm_pending => {
                tracing::error!(target: "prro::update", error = %e, "the new program did not start; it is tried again");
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
        // A release staged before this start may be installed before the core serves — at
        // the FIRST round only: an install at the start that changed nothing is not tried again
        // by this process (one attempt per start, never a loop).
        controller.allow_install_at_start(first_round);
        first_round = false;
        notes_tx.send_replace(None);
        controller.publish_pending_restart_to(Arc::clone(&notes_tx));
        app.attach_updates(controller.clone());
        if let Some(fronts) = &fronts {
            app.attach_listener_fronts(Arc::clone(fronts));
            // The listeners made on the settings page are in the database, so they join the
            // others only now — before the core's own start, which may wait for the tax service.
            crate::runtime::page_listeners::bind_before_the_core(&app, fronts).await;
        }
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
            let round_fronts = fronts.clone();
            let shutdown = async move {
                tokio::select! {
                    // A stop: the listeners stop serving with the core, under its one grace.
                    () = stop_seen(&mut rx) => {
                        if let Some(fronts) = &round_fronts {
                            fronts.stop_servers();
                        }
                    }
                    // An install: every route answers UPDATING from here on — BEFORE the core
                    // is stopped; what the core was already answering finishes first (its stop
                    // waits for it: `ListenerFronts::quiesced`).
                    () = asked.install_requested() => {
                        if let Some(fronts) = &round_fronts {
                            fronts.refuse(UPDATING);
                        }
                    }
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
        // A new program that stopped before it confirmed: one failed attempt — tried again by
        // a fresh start, rolled back by the start past the cap (review R2-5). A stop asked for
        // meanwhile is a stop.
        if confirm_pending && apply::awaiting_confirmation(&layout) {
            if *stop_rx.borrow() {
                return Ok(AfterServe::Stopped);
            }
            if let Err(e) = &result {
                tracing::error!(target: "prro::update", error = %format!("{e:#}"), "the new program stopped before it confirmed; it is tried again");
            }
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
                // This program starts its core again: STARTING until it serves.
                if let Some(fronts) = &fronts {
                    fronts.refuse(STARTING);
                }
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

#[cfg(test)]
mod tests {
    /// A shipped build cannot make a start fail by the test seam: the seam's read of its
    /// variable and its one call sit inside `test-support` gates, and that feature is a
    /// compile error in an optimised build (`lib.rs`, pinned beside the rehearsal root's seam
    /// in `second_signature`). A source pin: no test of a debug build can watch the compile
    /// error fire.
    #[test]
    fn the_shipped_build_cannot_fail_a_start_by_the_test_seam() {
        let file = include_str!("serve.rs");
        // The program's code: everything before this test module.
        let serve = &file[..file.find("#[cfg(test)]\nmod tests").expect("this module")];
        let read = "std::env::var_os(\"PRRO_TEST_START_FAILS_FLAG\")";
        assert_eq!(serve.matches(read).count(), 1, "the variable is read once");
        for needle in [read, "if confirm_pending && test_start_fails() {"] {
            let at = serve
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} is gone"));
            let gate = serve[..at]
                .rfind("#[cfg(feature = \"test-support\")]")
                .unwrap_or_else(|| panic!("{needle} is not gated"));
            assert!(
                !serve[gate..at].contains("\n}\n"),
                "{needle}: outside the gate"
            );
        }
        assert_eq!(
            serve.matches("test_start_fails()").count(),
            2,
            "defined once, called once"
        );
    }
}
