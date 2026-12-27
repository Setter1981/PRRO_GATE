//! Keeping the cached cashier roles fresh: the pass over every register and its schedule.
//!
//! The supervisor's probe loop calls [`refresh_all`] when [`RefreshSchedule`] says it is
//! due: on the loop's first tick (not at boot — a tax service that cannot be reached must
//! not delay the start), then every [`REFRESH_EVERY`], and sooner ([`RETRY_AFTER`]) after a
//! pass in which some register got no answer.

use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::runtime::bindings::BindingsRegistry;
use crate::runtime::key_loader::build_fn_sign;
use crate::services::cashier_roles::refresh_for_register;
use crate::App;

/// How often the roles are re-read when the tax service answers.
pub const REFRESH_EVERY: Duration = Duration::from_secs(30 * 60);
/// How soon again after a pass in which some register got no answer.
pub const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// When the next pass is due.
#[derive(Debug, Clone, Copy)]
pub struct RefreshSchedule {
    due: Instant,
}

impl RefreshSchedule {
    /// Due at once.
    pub fn starting(now: Instant) -> Self {
        Self { due: now }
    }

    pub fn is_due(&self, now: Instant) -> bool {
        now >= self.due
    }

    /// A pass has just run.
    pub fn passed(&mut self, all_answered: bool, now: Instant) {
        self.due = now
            + if all_answered {
                REFRESH_EVERY
            } else {
                RETRY_AFTER
            };
    }
}

/// Re-read the cashiers' roles of every register in `fn_ids` from the tax service into the
/// cache. Best-effort and log-only: a register the service does not answer for keeps the
/// roles it had. Returns whether every register was answered; stops early (returning
/// `false`) once `stop` is raised.
pub async fn refresh_all(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    stop: &watch::Receiver<bool>,
) -> bool {
    let pool = app.db();
    let mut all_answered = true;
    for fn_id in fn_ids {
        if *stop.borrow() {
            return false;
        }
        let Some(binding) = registry.get(fn_id) else {
            continue;
        };
        // A register the tax service no longer holds is not asked about; it does not keep the
        // others' pass from being complete.
        match crate::services::deregistered::is_deregistered(pool, fn_id).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    target: "prro::runtime::cashier_roles",
                    fiscal_number = fn_id,
                    error = %e,
                    "cashier roles: the register's mode could not be read; register skipped"
                );
                all_answered = false;
                continue;
            }
        }
        let fn_sign = match build_fn_sign(&binding.sign_ctx.session, fn_id) {
            Ok(blob) => blob,
            Err(e) => {
                tracing::warn!(
                    target: "prro::runtime::cashier_roles",
                    fiscal_number = fn_id,
                    error = ?e,
                    "cashier roles: fn_sign build failed; register skipped"
                );
                all_answered = false;
                continue;
            }
        };
        match refresh_for_register(
            pool,
            &app.watch_registration(fn_id, binding.dps.as_ref()),
            &fn_sign,
            fn_id,
            &binding.loaded_operator_certs(),
            &chrono::Utc::now().to_rfc3339(),
        )
        .await
        {
            Ok(refreshed) => tracing::info!(
                target: "prro::runtime::cashier_roles",
                fiscal_number = fn_id,
                cashiers = refreshed.cashiers,
                seniors = refreshed.seniors,
                not_listed = refreshed.not_listed,
                "cashier roles refreshed from the tax service"
            ),
            Err(e) => {
                tracing::warn!(
                    target: "prro::runtime::cashier_roles",
                    fiscal_number = fn_id,
                    error = %e,
                    "cashier roles: no answer from the tax service; the cached roles stay"
                );
                all_answered = false;
            }
        }
    }
    all_answered
}
