//! The registration check's loop: which registers to ask the tax service about, and when. What the
//! answer means is `services::registration_check`.
//!
//! Every register of the registry in force is asked about once at the start and then every
//! `[registration] check_every_secs`; every [`WHILE_SUSPECTED`] while a suspicion stands; and at the
//! next pass after ANY call was answered "not registered" (`App::registration_wishes`). A
//! deregistered register is never asked about. Each through its own channel and key: the registry's
//! binding, so a test register and a production one each go to their own server.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::runtime::bindings::{BindingsRegistry, RegistryHandle};
use crate::runtime::key_loader::build_fn_sign;
use crate::services::deregistered::is_deregistered;
use crate::services::reconciliation::RuntimeView;
use crate::services::registration_check::{self, AskedBy, Verdict};
use crate::App;

/// How often the loop looks whether a register is due.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// How often a register is asked about while a suspicion stands; also the least time between two
/// questions brought forward by a wish — a register whose every call is answered `-13` does not
/// make the loop ask at every look.
pub const WHILE_SUSPECTED: Duration = Duration::from_secs(600);

/// When each register was last asked about, in this run. A restart loses it: the start asks about
/// every register.
#[derive(Debug, Default)]
pub struct Memory {
    asked: HashMap<String, Asked>,
}

#[derive(Debug, Clone, Copy)]
struct Asked {
    at: Instant,
    /// The last question a wish brought forward.
    out_of_turn_at: Option<Instant>,
}

impl Memory {
    /// Is `fiscal_number` due at `now`, and for whom?
    fn due(
        &self,
        fiscal_number: &str,
        suspected: bool,
        wished: bool,
        every: Duration,
        now: Instant,
    ) -> Option<AskedBy> {
        let Some(last) = self.asked.get(fiscal_number) else {
            return Some(AskedBy::Schedule);
        };
        let since = |at: Instant| now.saturating_duration_since(at);
        let every = if suspected {
            every.min(WHILE_SUSPECTED)
        } else {
            every
        };
        if since(last.at) >= every {
            return Some(AskedBy::Schedule);
        }
        // A suspicion has its own pace; a wish adds nothing to it.
        let quiet = last
            .out_of_turn_at
            .is_some_and(|at| since(at) < WHILE_SUSPECTED);
        (wished && !suspected && !quiet).then_some(AskedBy::OutOfTurn)
    }

    fn asked(&mut self, fiscal_number: &str, by: AskedBy, now: Instant) {
        let out_of_turn_at = match by {
            AskedBy::OutOfTurn => Some(now),
            AskedBy::Schedule | AskedBy::Operator | AskedBy::Deregistration => {
                self.asked.get(fiscal_number).and_then(|a| a.out_of_turn_at)
            }
        };
        self.asked.insert(
            fiscal_number.to_string(),
            Asked {
                at: now,
                out_of_turn_at,
            },
        );
    }
}

/// One look over `fn_ids`: every register that is due at `now` is asked about. One register's
/// trouble never keeps the next from its turn; a shutdown ends the pass between two awaits.
pub async fn pass(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    every: Duration,
    memory: &mut Memory,
    now: Instant,
    shutdown: &mut watch::Receiver<bool>,
) {
    for fn_id in fn_ids {
        if *shutdown.borrow() {
            return;
        }
        match is_deregistered(app.db(), fn_id).await {
            Ok(false) => {}
            Ok(true) => continue,
            Err(error) => {
                tracing::warn!(target: "prro::registration_check", fiscal_number = fn_id, %error, "registration check: the register's mode could not be read; register skipped");
                continue;
            }
        }
        let suspected = match registration_check::suspicion_stands(app.db(), fn_id).await {
            Ok(suspected) => suspected,
            Err(error) => {
                tracing::warn!(target: "prro::registration_check", fiscal_number = fn_id, %error, "registration check: the readings could not be read; register skipped");
                continue;
            }
        };
        let wished = app.registration_wishes().is_filed(fn_id);
        let Some(by) = memory.due(fn_id, suspected, wished, every, now) else {
            continue;
        };
        // A register whose key is not loaded cannot be asked about: it stays due.
        let Some(binding) = registry.get(fn_id) else {
            continue;
        };
        let fn_sign = match build_fn_sign(&binding.sign_ctx.session, fn_id) {
            Ok(blob) => blob,
            Err(error) => {
                tracing::info!(target: "prro::registration_check", fiscal_number = fn_id, ?error, "registration check: fn_sign build failed; register skipped");
                continue;
            }
        };
        let view = RuntimeView {
            dps: binding.dps.as_ref(),
            signing_ctx: &binding.sign_ctx,
            fn_sign: &fn_sign,
        };
        memory.asked(fn_id, by, now);
        let checked = tokio::select! {
            biased;
            () = raised(shutdown) => return,
            checked = registration_check::check(app, &view, fn_id, by, None) => checked,
        };
        match checked {
            Ok(Verdict::Registered { lifted_to: None }) => {
                tracing::debug!(target: "prro::registration_check", fiscal_number = fn_id, "registration check: registered");
            }
            Ok(verdict) => {
                tracing::info!(target: "prro::registration_check", fiscal_number = fn_id, ?verdict, "registration check");
            }
            Err(error) => {
                tracing::error!(target: "prro::registration_check", fiscal_number = fn_id, error = format!("{error:#}"), "registration check failed; the register is asked about again in its turn");
            }
        }
    }
}

/// Resolves once a shutdown is raised (or its sender is gone).
async fn raised(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// The loop as the service runs it. Returns `Ok(())` only, on a shutdown (F1).
pub(crate) fn spawn(
    app: App,
    live: RegistryHandle,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    let cfg = &app.config().registration;
    let (every_secs, clamped) = cfg.clamped_check_every_secs();
    if clamped {
        tracing::info!(
            target: "prro::registration_check",
            raw = cfg.check_every_secs,
            clamped = every_secs,
            "registration.check_every_secs out of bounds; clamped"
        );
    }
    let every = Duration::from_secs(every_secs);
    tokio::spawn(async move {
        let mut memory = Memory::default();
        let mut iv = tokio::time::interval(LOOK_EVERY);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = raised(&mut shutdown) => return Ok(()),
                _ = iv.tick() => {}
            }
            let registry = live.current();
            let fn_ids: Vec<String> = registry.fns().map(str::to_string).collect();
            pass(
                &app,
                &registry,
                &fn_ids,
                every,
                &mut memory,
                Instant::now(),
                &mut shutdown,
            )
            .await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FN: &str = "4000000001";
    const EVERY: Duration = Duration::from_secs(21_600);

    #[test]
    fn when_a_register_is_due() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut m = Memory::default();
        assert_eq!(
            m.due(FN, false, false, EVERY, start),
            Some(AskedBy::Schedule),
            "the start"
        );
        m.asked(FN, AskedBy::Schedule, start);
        assert_eq!(m.due(FN, false, false, EVERY, at(21_599)), None);
        assert_eq!(
            m.due(FN, false, false, EVERY, at(21_600)),
            Some(AskedBy::Schedule)
        );
        // A suspicion: every ten minutes, whatever the wishes say.
        assert_eq!(m.due(FN, true, true, EVERY, at(599)), None);
        assert_eq!(
            m.due(FN, true, true, EVERY, at(600)),
            Some(AskedBy::Schedule)
        );
        // A wish: at the next look, and then not again for ten minutes.
        assert_eq!(
            m.due(FN, false, true, EVERY, at(30)),
            Some(AskedBy::OutOfTurn)
        );
        m.asked(FN, AskedBy::OutOfTurn, at(30));
        assert_eq!(m.due(FN, false, true, EVERY, at(629)), None);
        assert_eq!(
            m.due(FN, false, true, EVERY, at(630)),
            Some(AskedBy::OutOfTurn)
        );
    }
}
