//! RS-1 Piece 5 — the runtime supervisor / composition root.
//!
//! `Cmd::Serve` calls [`run`] ONLY when `config.supervisor.enabled` (default
//! false — the M1-idle rollback seam).  The supervisor:
//!   1. validates the DPS endpoint (fail-closed) + opens the live channel;
//!   2. builds the per-FN [`BindingsRegistry`] (operator EDS keys);
//!   3. (5c) runs boot crash-recovery once under the global reconcile mutex;
//!   4. (5d) spawns the drain + return-online tick loops, each rebuilding
//!      `fn_sign` FRESH per tick (signingTime freshness — see
//!      [`crate::runtime::key_loader::build_fn_sign`]);
//!   5. (RS-2 piece-5b-ii) runs the ingress startup preflight + binds one axum
//!      HTTP server per `RestHttp` listener ([`bind_rest_ingress`]), supervised
//!      alongside the loops;
//!   6. (5e) on the shutdown signal, flips a watch + joins all tasks before
//!      dropping the [`App`] (graceful-shutdown invariant #9).
//!
//! It runs the ingress servers (RS-2) but NOT the live write-path worker — that
//! is RS-3 (pre-RS-3 the ingress seam is `UnimplementedWritePath` → every
//! receipt 501s).  With `enabled = false` the binary stays byte-identical
//! M1-idle.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::app::App;
use crate::config::ListenerKind;
use crate::db::models::enums::{Protocol, Severity};
use crate::db::models::ids::DriverId;
use crate::db::repositories::audit_log;
use crate::runtime::bindings::{
    registry_channel, BindingsRegistry, OperatorBindings, RegistryHandle, RegistryPublisher,
};
use crate::runtime::ingress::fronts::ListenerFronts;
use crate::runtime::ingress::inline_binding::production_write_path_live;
use crate::runtime::ingress::preflight::preflight_d1_slots;
use crate::runtime::ingress::seam::WritePathEntry;
use crate::runtime::ingress::server::{self, IngressState};
use crate::runtime::key_loader::{build_fn_sign, JksOperatorKeyLoader};
use crate::runtime::page_listeners::PageListeners;
use crate::runtime::registry_reload::{self, Reloader};
use crate::services::offline_sync::auto_entry::{DpsReachability, TcpReachability};
use crate::services::offline_sync::auto_replenish;
use crate::services::offline_sync::drain_interrupt::Cause as DrainInterruptCause;
use crate::services::offline_sync::offline_hold;
use crate::services::offline_sync::return_online_probe::TickOutcome;
use crate::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;
use crate::transports::dps::grpc::GrpcDpsChannel;

/// Production entry — build the live deps, then run the supervised loops.
/// Called from `Cmd::Serve` when `app.config().supervisor.enabled` is true.
///
/// `shutdown` is awaited by the supervisor; when it resolves the loops are
/// flipped off and joined before this returns (`Cmd::Serve` passes the
/// SIGINT/SIGTERM future).  Connect failure is a HARD boot failure (operator
/// decision: an enabled supervisor must reach DPS; this is the online wire
/// path, not an offline fallback).
pub async fn run<F>(app: App, shutdown: F) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    let cfg = app.config().supervisor.clone();

    // Fail-closed: an enabled supervisor MUST have an explicit DPS endpoint.
    let endpoint = match cfg.require_dps_endpoint()? {
        Some(ep) => ep,
        // Defensive — `Cmd::Serve` only calls `run` when enabled, but never
        // panic on a production path.
        None => anyhow::bail!("supervisor::run called with supervisor.enabled = false"),
    };

    // The service's mark, held until this function returns: what tells a settings command
    // (a cashier, a register added without stopping the service) that the process holding
    // the database is a service it may run beside (`runtime::singleton`). Taken BEFORE the
    // registers are read, so the set read below is the one the service starts with: a
    // register a settings command adds from here on is not in it.
    let _serving = crate::runtime::singleton::acquire_serving_patiently(
        &app.config().database.db_path,
        20,
        Duration::from_millis(100),
    )
    .await?;
    // What the registry is about to be built from — taken before the start set is read, so
    // a register added after it is seen by the watcher as not applied yet.
    let built_from = registry_reload::fingerprint(&app).await.ok();

    // The registers the service starts with — read ONCE. They, and only they, are served at
    // once: their listeners are Ready, the boot reconciliation covers them. A register added
    // after this read is brought up by the registry watch loop (`runtime::registry_reload`).
    // Test or production, register by register: a production register talks to the main
    // endpoint, a test one to a test address (`environment_guard::route`). Decided before
    // any channel is opened — a mismatch never gets as far as a connection.
    let registers = crate::db::repositories::fiscal_number_config::list_all(app.db()).await?;
    let routing = match super::environment_guard::route(
        registers
            .iter()
            .map(|register| (register.fiscal_number.clone(), register.fiscal_mode)),
        &endpoint,
        cfg.dps_test_endpoint().as_deref(),
    ) {
        Ok(routing) => routing,
        Err(mismatch) => {
            tracing::info!(
                target: "prro::runtime::supervisor",
                endpoint = %endpoint,
                error = %mismatch,
                "supervisor: a register and its DPS address are not of one kind — not starting"
            );
            let payload = serde_json::json!({
                "endpoint": endpoint,
                "error": mismatch.to_string(),
            })
            .to_string();
            // Best-effort: the refusal stands whether or not its audit row could be written.
            if let Err(e) = audit_log::append(
                app.db(),
                "supervisor",
                "boot",
                "SUPERVISOR_ENVIRONMENT_MISMATCH",
                Severity::Critical,
                None,
                Some(&payload),
            )
            .await
            {
                tracing::warn!(
                    target: "prro::runtime::supervisor",
                    error = %e,
                    "supervisor: could not record the environment mismatch"
                );
            }
            return Err(mismatch.into());
        }
    };
    tracing::info!(
        target: "prro::runtime::supervisor",
        endpoint = %endpoint,
        test_route = ?routing.test_route,
        registers = registers.len(),
        "supervisor: every register has a DPS address of its kind"
    );

    let (timeout_secs, was_clamped) = cfg.dps.clamped_request_timeout_seconds();
    if was_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = cfg.dps.request_timeout_seconds,
            clamped = timeout_secs,
            "supervisor.dps.request_timeout_seconds out of bounds; clamped"
        );
    }

    // Deployment-invariant advice: a DPS request timeout longer than the
    // shutdown grace means an in-flight drain DPS call can be cut at shutdown
    // before its own deadline (crash-safe — the per-doc drain is idempotent —
    // but it defeats the graceful-drain intent, #9).  Flag it; don't fail.
    let (grace_secs, _) = cfg.clamped_shutdown_grace_seconds();
    if timeout_secs > grace_secs {
        tracing::info!(
            target: "prro::runtime::supervisor",
            dps_request_timeout_secs = timeout_secs,
            shutdown_grace_secs = grace_secs,
            "DPS request timeout exceeds the shutdown grace — set \
             supervisor.shutdown_grace_seconds >= supervisor.dps.request_timeout_seconds \
             so an in-flight drain call can finish within grace"
        );
    }

    let timeout = Duration::from_secs(timeout_secs);
    let dps = open_dps_channel(&app, &endpoint, timeout).await?;
    // The TEST registers' own channel, when they do not share the main address.
    let test_route = match routing.test_route {
        Some((test_endpoint, test_registers)) => {
            let channel = open_dps_channel(&app, &test_endpoint, timeout).await?;
            Some((test_endpoint, test_registers, channel))
        }
        None => None,
    };

    let known_at_start: std::collections::HashSet<String> = registers
        .iter()
        .map(|register| register.fiscal_number.clone())
        .collect();
    // Build the per-FN bindings (operator EDS keys) from the secure DB — for the registers
    // of the start set only: one added since is bound when the watch loop brings it up.
    let registry = build_routed_registry(
        &app,
        &endpoint,
        Arc::clone(&dps),
        test_route.clone(),
        &JksOperatorKeyLoader,
    )
    .await?;
    let registry = registry.only(&known_at_start);

    // The registry can be rebuilt while the service runs: a cashier added by a settings
    // command beside it is picked up without a restart (`runtime::registry_reload`).
    let (publisher, live) = registry_channel(Arc::new(registry));
    let reloader = Reloader {
        endpoint,
        dps,
        test_route,
        loader: Arc::new(JksOperatorKeyLoader),
        known_at_start,
        every: registry_reload::WATCH_EVERY,
        built_from,
    };
    run_with_reload(app, live, publisher, reloader, shutdown).await
}

/// The registers' bindings, each on the channel of its own tax-service address: the main
/// one for all, except the registers of `test_route` — `(address, registers, channel)` —
/// which get that channel. The address of every register is recorded with it, for the
/// connection checks that must follow it.
pub async fn build_routed_registry(
    app: &App,
    endpoint: &str,
    dps: Arc<dyn DpsChannel>,
    test_route: Option<(String, Vec<String>, Arc<dyn DpsChannel>)>,
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
) -> anyhow::Result<BindingsRegistry> {
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, loader)
        .await?
        .with_main_endpoint(endpoint);
    Ok(match test_route {
        Some((test_endpoint, test_registers, test_channel)) => {
            registry.with_route_for(&test_registers, test_channel, &test_endpoint)
        }
        None => registry,
    })
}

/// Open a DPS channel to `endpoint`. Eager connect first: on the ordinary path a wrong host
/// is visible at boot. If that fails, an OUTAGE must not stop the boot — a register
/// rebooted while the network is down still has to come up and sell offline — so fall back
/// to a channel that dials on demand. A MALFORMED endpoint fails the lazy constructor too
/// (same validation), so a config error still hard-fails here.
pub(crate) async fn open_dps_channel(
    app: &App,
    endpoint: &str,
    timeout: Duration,
) -> anyhow::Result<Arc<dyn DpsChannel>> {
    let eager = match GrpcDpsChannel::connect(endpoint, timeout).await {
        Ok(channel) => return Ok(Arc::new(channel)),
        Err(eager) => eager,
    };
    let lazy = GrpcDpsChannel::connect_lazy(endpoint, timeout)
        .map_err(|e| anyhow::anyhow!("supervisor: DPS connect to {endpoint} failed: {e:?}"))?;
    // INFO: the audit row below is this outage's one entry in the problem journal.
    tracing::info!(
        target: "prro::runtime::supervisor",
        endpoint = %endpoint,
        error = ?eager,
        "supervisor: DPS unreachable at boot — starting anyway; the channel dials on demand"
    );
    let payload = serde_json::json!({
        "endpoint": endpoint,
        "error": format!("{eager:?}"),
    })
    .to_string();
    // Best-effort: the outage must not be turned into a boot failure by its own audit row.
    if let Err(e) = audit_log::append(
        app.db(),
        "supervisor",
        "dps_channel",
        "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT",
        Severity::Warning,
        None,
        Some(&payload),
    )
    .await
    {
        tracing::error!(
            target: "prro::runtime::supervisor",
            error = %e,
            "supervisor: outage audit row failed (non-fatal)"
        );
    }
    Ok(Arc::new(lazy))
}

/// Injectable seam — run the supervised loops over a PRE-BUILT registry.
/// Tests construct a stub-channel registry + a controllable `shutdown`,
/// bypassing the live `GrpcDpsChannel::connect`.
///
/// Lifecycle:
///   1. (5c) boot crash-recovery ONCE under the global reconcile mutex;
///   2. (5d) spawn the drain + return-online tick loops — each rebuilds
///      `fn_sign` FRESH per tick (signingTime freshness) and iterates the
///      registry's FNs; a tick bails between FNs on shutdown (F2), and per-FN
///      tick failures are logged, never fatal;
///   3. (5e/F1) hand off to [`supervise_task_set`] (via the two-task
///      [`supervise_until_shutdown`] wrapper), which waits on the `shutdown`
///      future AND every supervised task: a normal shutdown flips the watch
///      and JOINs ALL tasks within ONE shared grace before dropping the
///      [`App`]; a task dying before the flip → CRITICAL audit + `Err` for an
///      orchestrator restart.
pub async fn run_with_registry<F>(
    app: App,
    registry: Arc<BindingsRegistry>,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    run_with_registry_handle(app, RegistryHandle::fixed(registry), shutdown).await
}

/// [`run_with_registry`] over a registry that may be replaced while the loops run: the
/// write path and every loop ask `live` for the current registry (per request, per tick).
/// The boot work below — reconciliation, the listeners — uses the registry in force at
/// start.
pub async fn run_with_registry_handle<F>(
    app: App,
    live: RegistryHandle,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    run_supervised(app, live, None, shutdown).await
}

/// [`run_with_registry_handle`] with a watcher that rebuilds and publishes the registry
/// when the cashiers it was built from change (`runtime::registry_reload`).
pub async fn run_with_reload<F>(
    app: App,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    reloader: Reloader,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    run_supervised(app, live, Some((publisher, reloader)), shutdown).await
}

async fn run_supervised<F>(
    app: App,
    live: RegistryHandle,
    reload: Option<(RegistryPublisher, Reloader)>,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    let registry = live.current();
    tracing::info!(
        target: "prro::runtime::supervisor",
        operators = registry.len(),
        "supervisor: running"
    );
    // The registers the service started with, when it has a watch loop (`Reloader::
    // known_at_start`, read once by the caller). `None` — nothing is added while it runs,
    // and the boot reads `fiscal_number_config` as it always did.
    let start_set: Option<std::collections::HashSet<String>> = reload
        .as_ref()
        .map(|(_, reloader)| reloader.known_at_start.clone());
    let start_set = start_set.as_ref();

    // T3 (RULING 3.4) — one-time DEPRECATION audit for `shift_autoclose_enabled`.
    // The May spec's per-FN auto-close toggle is superseded: the shift-limit
    // auto-Z is now UNCONDITIONAL. The config key parses but is IGNORED; if it is
    // present we emit a single boot audit so operators learn it has no effect.
    if let Some(v) = app.config().offline.shift_autoclose_enabled {
        tracing::info!(
            target: "prro::runtime::supervisor",
            value = v,
            "config key `offline.shift_autoclose_enabled` is DEPRECATED and IGNORED \
             (RULING 3.4): the 24h shift-limit auto-Z is unconditional"
        );
        let payload = serde_json::json!({
            "key": "offline.shift_autoclose_enabled",
            "value": v,
            "ruling": "RULING 3.4",
            "effect": "parsed-but-ignored; auto-Z is unconditional",
        })
        .to_string();
        if let Err(e) = audit_log::append(
            app.db(),
            "config",
            "offline.shift_autoclose_enabled",
            "CONFIG_KEY_DEPRECATED_IGNORED",
            Severity::Warning,
            None,
            Some(&payload),
        )
        .await
        {
            tracing::error!(
                target: "prro::runtime::supervisor",
                error = %e,
                "supervisor: deprecation audit for shift_autoclose_enabled failed (non-fatal)"
            );
        }
    }

    // Self-update: a new program awaiting confirmation confirms HERE — the core has started
    // (migrations, integrity), the registry is built, and nothing has yet been reconciled,
    // sent or served. From here on it is never rolled back (`update::apply`).
    if let Some(updates) = app.updates() {
        updates.confirm_if_pending(app.db()).await?;
    }

    // ── 5c: boot crash-recovery ONCE, before any live loop ──
    // A FRESH per-FN fn_sign for this one-shot pass (build_fn_sign stamps
    // signingTime = now()).  Held in a LOCAL that outlives the reconcile
    // call so the resolver can borrow from it — a fn_sign built INSIDE the
    // closure would dangle (the RuntimeView<'a> borrows it).
    let fn_signs = build_fn_signs(&registry, "reconcile");
    {
        let resolver = |fn_id: &str| -> Option<RuntimeView<'_>> {
            let b = registry.get(fn_id)?;
            let s = fn_signs.get(fn_id)?;
            Some(RuntimeView {
                dps: b.dps.as_ref(),
                signing_ctx: &b.sign_ctx,
                fn_sign: s,
            })
        };
        let runtime = ReconciliationRuntime::with_resolver(resolver);
        // With a watch loop, only the registers the service started with: one added since
        // gets its boot work from the loop, when it is brought up.
        let summary = match start_set {
            Some(start_set) => app.reconcile_pending_for(runtime, start_set).await?,
            None => app.reconcile_pending_with(runtime).await?,
        };
        tracing::info!(
            target: "prro::runtime::supervisor",
            ?summary,
            "supervisor: boot reconciliation complete"
        );
    }

    // RS-3 inbox-reaper — BOOT SWEEP (after reconcile, BEFORE bind/serve).  No
    // live fiscalize can race it here, so it runs with NO age-gate: every stale
    // NEW/PROCESSING row is converged to a terminal inbox status
    // (terminalise-only, D-R1) so a replay answers honestly instead of a
    // 202-forever.  Non-fatal: a sweep error is logged; the runtime tick retries.
    match crate::services::reconciliation::inbox_reaper::sweep_at_start(app.db()).await {
        Ok(reaped) => tracing::info!(
            target: "prro::runtime::supervisor",
            ?reaped,
            "supervisor: boot inbox-reaper sweep complete"
        ),
        Err(e) => tracing::error!(
            target: "prro::runtime::supervisor",
            error = ?e,
            "supervisor: boot inbox-reaper sweep failed (non-fatal; runtime tick retries)"
        ),
    }

    // ── RS-2 piece-5b-ii: ingress startup preflight + bind (BEFORE any spawn) ──
    // A loopback-guard (D2) / D1-preflight / bind failure here is a BOOT
    // failure — it returns Err before ANY task is spawned, so a misconfigured
    // ingress never half-starts the spine.  Binding before spawn also makes a
    // bind error a boot failure, NOT a runtime loop-death.
    // ── A2.4 BINDING FLIPPED (AUD-L2-1a) — the inline write-path is now LIVE ──
    // All four activation-prerequisite gates are green at this HEAD:
    //   1. advance-at-SEND — the online chain seed advances ATOMICALLY with the
    //      `server_fiscal_no` stamp at the `Sending → Sent` CAS (not at ACK),
    //      closing the seed-fork; the RED-pin
    //      `tests/kill_point_matrix.rs::m1_02_online_seed_fork_a24_prerequisite`
    //      is un-#[ignore]'d + GREEN.
    //   2. D5 gate — the worker will not sign/mint a successor while a non-issued
    //      sibling rests on the FN (drift-assert would fire post-wire otherwise).
    //   3. the `online_convergence` ER resolver — re-drives the D5 blocker so the
    //      FN un-gates at runtime (no FN-wide stall until reboot).
    //   4. migration 027 — one-shot online-issued boundary assert.
    // D6 (LOCKED): this DI-swap is a PURE CODE change, NO config knob.  A
    // downgrade back to `UnimplementedWritePath` is a code revert, and MUST only
    // be taken after QUIESCING the FN to a terminal state (no doc resting past
    // the first advance-at-SENT) — never mid-flight.
    // CLOSED-BY-REAPER (RULING 2): the RS-3 stale-`PROCESSING`/`NEW` reaper is now
    // wired — a BOOT sweep above (before this bind) + the `spawn_reaper_loop`
    // runtime tick converge a structural-breach row (an A4-unexpected inline Noop
    // / a no-wire race / an `advance_to_ack` fault / a pre-lease binding failure)
    // to a TERMINAL inbox status, so a replay answers honestly instead of a
    // `202 IN_PROGRESS`-forever.  TERMINALISE-ONLY (D-R1): the reaper NEVER
    // re-fiscalizes (an auto re-drive would phantom a second fiscal check for one
    // physical sale) and NEVER mis-terminalises an in-flight/`Sent` doc (recon
    // owns it).  See `services::reconciliation::inbox_reaper`.
    // finding-2 pin: the DI root binds via the SINGLE named production factory
    // (behaviourally pinned in `tests/a3_final_binding_flip.rs` — a revert to
    // `UnimplementedWritePath` fails the pin, which a raw `Arc::new` swap did not).
    let write_path: Arc<dyn WritePathEntry> = production_write_path_live(app.clone(), live.clone());
    // The listener fronts (`runtime::ingress::fronts`): the ones the process running this app
    // bound — they outlive this round, and until it serves they answer what their owner put in
    // force — or this round's own, bound here as the supervisor always bound its listeners
    // (no refusal; stopped with the round).
    let (fronts, own_fronts) = match app.listener_fronts() {
        Some(fronts) => (fronts, false),
        None => (
            Arc::new(ListenerFronts::bind(&app.config().listeners, None, None).await?),
            true,
        ),
    };
    // Whatever way this function returns, the routers it puts in the fronts' slots — and the
    // app they hold — are let go of.
    let _release = ReleaseFronts(Arc::clone(&fronts));
    let bound_ingress =
        bind_rest_ingress(&app, &write_path, &registry, &live, start_set, &fronts).await?;
    // The registers a page-made listener may serve at once — the same set `bind_rest_ingress`
    // serves by.
    let served_at_start: std::collections::HashSet<String> = match start_set {
        Some(start_set) => start_set.clone(),
        None => crate::db::repositories::fiscal_number_config::list_all(app.db())
            .await?
            .into_iter()
            .map(|c| c.fiscal_number)
            .collect(),
    };
    // The local admin page (`[admin_ui] enabled = true`): bound with the ingress listeners,
    // before any task runs, so a non-loopback address or a failed bind is a start failure.
    let admin_ui_listener = crate::admin_ui::bind_if_enabled(&app.config().admin_ui)
        .await
        .map_err(|e| anyhow::anyhow!("admin UI: {e}"))?;
    // The control channel (`[control]`, on by default): bound here for the same reason — a
    // non-loopback address or a failed bind is a start failure.
    let control_listener = crate::runtime::control::bind_if_enabled(&app.config().control)
        .await
        .map_err(|e| anyhow::anyhow!("control channel: {e}"))?;

    // Self-update: a release staged before this start may be installed now — after the boot
    // reconciliation (which may itself have closed what was closing) and the start's own
    // checks, before any listener's front is filled or any loop runs — when the rules allow
    // (`update::controller::UpdateController::install_at_start`: it asks for the install, which
    // is a stop of this round).
    if let Some(updates) = app.updates() {
        // First: which channel it comes from — an address changed in the config drops the switch.
        updates.take_up_channel(app.db()).await;
        updates.install_at_start(app.db()).await;
    }
    // A stop asked for while the service started (a signal, or that install) is honoured
    // BEFORE anything is served: no front filled, no loop spawned.
    let mut shutdown = Box::pin(shutdown);
    if futures::FutureExt::now_or_never(&mut shutdown).is_some() {
        tracing::info!(
            target: "prro::runtime::supervisor",
            "supervisor: a stop was asked for during the start; stopping before serving"
        );
        // Nothing of this round outlives it through the update controller (review B1).
        if let Some(updates) = app.updates() {
            updates.detach();
        }
        return Ok(());
    }

    // ── 5d: spawn the drain + return-online tick loops ──
    // The FN set is fixed at registry build time (read-only post-boot), so
    // collect the keys ONCE and hand each loop an owned copy — sidesteps the
    // `fns()` borrow vs per-iteration `get()` borrow dance inside the task.

    let (drain_secs, drain_clamped) = app.config().supervisor.clamped_drain_interval_seconds();
    if drain_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = app.config().supervisor.drain_interval_seconds,
            clamped = drain_secs,
            "supervisor.drain_interval_seconds out of bounds; clamped"
        );
    }
    let (probe_secs, probe_clamped) = app.config().offline.clamped_probe_interval_seconds();
    if probe_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = app.config().offline.return_online_probe_interval_seconds,
            clamped = probe_secs,
            "offline.return_online_probe_interval_seconds out of bounds; clamped"
        );
    }
    let (converge_secs, converge_clamped) = app
        .config()
        .supervisor
        .clamped_online_convergence_interval_seconds();
    if converge_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = app.config().supervisor.online_convergence_interval_seconds,
            clamped = converge_secs,
            "supervisor.online_convergence_interval_seconds out of bounds; clamped"
        );
    }
    let (auto_z_secs, auto_z_clamped) = app.config().supervisor.clamped_auto_z_interval_seconds();
    if auto_z_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = app.config().supervisor.auto_z_interval_seconds,
            clamped = auto_z_secs,
            "supervisor.auto_z_interval_seconds out of bounds; clamped"
        );
    }
    let backup_enabled = app.config().backup.enabled;
    let (backup_secs, backup_clamped) = app.config().backup.clamped_interval_seconds();
    if backup_enabled && backup_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = app.config().backup.interval_seconds,
            clamped = backup_secs,
            "backup.interval_seconds out of bounds; clamped"
        );
    }

    // One watch channel fans the shutdown signal to ALL loops; `biased`
    // select makes the shutdown branch win even when a tick is ready.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let drain_handle = spawn_drain_loop(
        app.clone(),
        live.clone(),
        Duration::from_secs(drain_secs),
        shutdown_rx.clone(),
    );
    let probe_handle = spawn_probe_loop(
        app.clone(),
        live.clone(),
        Duration::from_secs(probe_secs),
        shutdown_rx.clone(),
    );
    let convergence_handle = spawn_convergence_loop(
        app.clone(),
        live.clone(),
        Duration::from_secs(converge_secs),
        shutdown_rx.clone(),
    );
    // T3 (RULING 3.4) — the UNCONDITIONAL shift-limit auto-Z ticker.
    let auto_z_handle = spawn_auto_z_loop(
        app.clone(),
        live.clone(),
        Duration::from_secs(auto_z_secs),
        shutdown_rx.clone(),
    );
    // bd 6bj step 1 — held-evidence probe loop (per-FN, fixed interval, no config knob).
    let held_probe_handle = spawn_held_probe_loop(app.clone(), live.clone(), shutdown_rx.clone());
    // Does the tax service still hold each register (`[registration]`; bd `PRRO_GATE-6ax5`).
    let registration_handle =
        crate::runtime::registration_loop::spawn(app.clone(), live.clone(), shutdown_rx.clone());
    // RS-3 inbox-reaper loop — not per-FN (inbox-global), unconditional, fixed
    // interval (no config knob, D6).  Complements the boot sweep above.
    let reaper_handle = spawn_reaper_loop(
        app.clone(),
        crate::services::reconciliation::inbox_reaper::REAPER_TICK_INTERVAL,
        shutdown_rx.clone(),
    );
    // RS-4 backup loop — not per-FN (no registry/fn_ids), conditional on the
    // `[backup] enabled` switch.
    let backup_handle = if backup_enabled {
        Some(spawn_backup_loop(
            app.clone(),
            Duration::from_secs(backup_secs),
            shutdown_rx.clone(),
        ))
    } else {
        tracing::info!(
            target: "prro::runtime::supervisor",
            "backup disabled (backup.enabled = false); loop not spawned"
        );
        None
    };

    // ── 5b-ii: spawn one axum ingress server per pre-bound RestHttp listener ──
    // Each is a `GracefulOkAfterShutdown` supervised task: its
    // `with_graceful_shutdown` returns `Ok(())` once the watch flips; a serve
    // error / panic before the flip is a loop-death (F1).
    let ingress_count = bound_ingress.len();
    let mut tasks = vec![
        SupervisedTask::runs_until_shutdown("drain", drain_handle),
        SupervisedTask::runs_until_shutdown("probe", probe_handle),
        SupervisedTask::runs_until_shutdown("online-convergence", convergence_handle),
        SupervisedTask::runs_until_shutdown("auto-z", auto_z_handle),
        SupervisedTask::runs_until_shutdown("inbox-reaper", reaper_handle),
        SupervisedTask::runs_until_shutdown("held-evidence-probe", held_probe_handle),
        SupervisedTask::runs_until_shutdown("registration-check", registration_handle),
    ];
    if let Some(handle) = backup_handle {
        tasks.push(SupervisedTask::runs_until_shutdown("backup", handle));
    }
    // K4 — this PC's clock against the tax service's (`clock_check`): a warning only, never
    // a reason to refuse a sale. Run when `[supervisor.dps] command_url` is set; its verdict
    // is shown on the admin overview.
    let clock_check = crate::runtime::clock_check::ClockCheck::default();
    if let Some(handle) = crate::runtime::clock_check::spawn_if_configured(
        &app,
        clock_check.clone(),
        shutdown_rx.clone(),
    ) {
        tasks.push(SupervisedTask::runs_until_shutdown(
            "pc-clock-check",
            handle,
        ));
    }
    // Crash records go beside the main database (`telemetry::crash`).
    crate::telemetry::crash::set_dir(crate::telemetry::crash::crashes_dir_for(
        &app.config().database.db_path,
    ));
    // The problem journal (`problems`): read-only observers of the ledger writing only their
    // own table, outside every write-path transaction and lease. Its "new defect" signal
    // wakes the telemetry loop (which sends nothing without the operator's consent).
    let telemetry_wake = Arc::new(tokio::sync::Notify::new());
    if app.config().problems.enabled {
        let (interval, _, _, _, clamped) = app.config().problems.clamped();
        if clamped {
            tracing::info!(
                target: "prro::problems",
                "problems settings out of bounds; clamped"
            );
        }
        let journal = crate::problems::journal::Journal::new(
            app.db().clone(),
            crate::problems::journal::Thresholds::from_cfg(&app.config().problems),
            Arc::new(crate::services::time_budget::SystemClock),
        )
        .with_clock_check(clock_check.clone())
        .with_extra(crate::problems::journal::Extra::from_cfg(app.config()))
        .with_wake(telemetry_wake.clone());
        tasks.push(SupervisedTask::runs_until_shutdown(
            "problem-journal",
            crate::problems::journal::spawn_loop(
                journal,
                Duration::from_secs(interval),
                shutdown_rx.clone(),
            ),
        ));
    }
    // The operator actions that change the ledger (`operator_actions`): ONE runner, shared by
    // the admin page, the control channel and the collector's offline wishes (telemetry) — the
    // service's app (its per-register write lease) and the registry in force.
    let actions = Arc::new(crate::operator_actions::ActionRunner::in_service(
        app.clone(),
        live.clone(),
    ));
    // Telemetry (`telemetry`): sends nothing without the operator's consent AND
    // `[telemetry] url`; without an address the loop is not started at all.
    let telemetry_handle = crate::telemetry::TelemetryHandle::new(
        app.config(),
        telemetry_wake.clone(),
        chrono::Utc::now(),
    )
    .with_registry(live.clone());
    if app.config().telemetry.url().is_some() {
        let runner =
            crate::telemetry::runner::Runner::new(app.db().clone(), telemetry_handle.clone())
                .with_clock_check(clock_check.clone())
                .with_updates(app.updates().cloned())
                .with_actions(actions.clone());
        tasks.push(SupervisedTask::runs_until_shutdown(
            "telemetry",
            crate::telemetry::runner::spawn_loop(
                runner,
                Arc::new(crate::services::time_budget::SystemClock),
                shutdown_rx.clone(),
            ),
        ));
    }
    // Every listener is served through a front (`ingress::fronts`). A Ready one is activated
    // here, before it is served, so it answers exactly as the plain ingress router does; a
    // NotProvisioned one stays empty (`503 FN_NOT_PROVISIONED`). What activates an empty one
    // — its activator and the state it would serve with — is kept HERE, on the supervisor's
    // side, by fiscal number, and handed to the registry watch loop: the one place that
    // knows when the register has been brought up. The listener's router never holds it, so
    // no request can reach that state before the front is activated.
    let mut waiting: registry_reload::WaitingListeners = HashMap::new();
    for (activator, front) in bound_ingress {
        match front {
            IngressFront::Ready(state) => activator.activate(*state),
            IngressFront::NotProvisioned {
                fiscal_number,
                parked,
            } => {
                waiting.insert(fiscal_number, Box::new(move || activator.activate(*parked)));
            }
        }
    }
    // The listeners made on the settings page (`runtime::page_listeners`), on the same fronts:
    // bound and served here for the registers of the start; from here on kept in step with
    // their table by the watch loop and the settings page. One that cannot be served is audited
    // and tried again — never a start failure.
    let page_listeners = PageListeners::new(
        app.clone(),
        Arc::clone(&fronts),
        Arc::clone(&write_path),
        live.clone(),
        served_at_start.clone(),
    );
    page_listeners.sync(&served_at_start).await;
    if let Some((publisher, reloader)) = reload {
        tasks.push(SupervisedTask::runs_until_shutdown(
            "registry-watch",
            registry_reload::spawn_watch_loop_with_listeners(
                app.clone(),
                reloader,
                live.clone(),
                publisher,
                std::mem::take(&mut waiting),
                Some(page_listeners.clone()),
                shutdown_rx.clone(),
            ),
        ));
    }
    // Without a watch loop nothing brings a register up while the service runs: the empty
    // fronts stay empty for good (dropping an activator leaves its front as it is).
    drop(waiting);
    // The core serves from here on: a refusal the fronts' owner put in force until now is
    // lifted. The round's stop waits until no request can reach it and none it was handed is
    // still being answered (`ListenerFronts::quiesced`) — under the one shared grace, as it
    // waited for its own ingress servers (invariant #9). Own fronts start serving here, where
    // the supervisor always spawned its ingress servers (fronts its owner bound serve already).
    fronts.open();
    fronts.serve();
    tasks.push(SupervisedTask::graceful(
        "ingress-fronts",
        spawn_fronts_task(Arc::clone(&fronts), own_fronts, shutdown_rx.clone()),
    ));
    // Self-update: what `install` judges by (this service's write paths, ledger and operator
    // actions), and the loop — only with `[updates] enabled = true`.
    let updates = app.updates().cloned();
    if let Some(updates) = &updates {
        updates.attach(
            Arc::new(crate::update::controller::ServiceProbe::new(&app, &actions)),
            app.db().clone(),
        );
        if updates.enabled() {
            tasks.push(SupervisedTask::runs_until_shutdown(
                "updates",
                Arc::clone(updates).spawn_loop(shutdown_rx.clone()),
            ));
        }
    }
    let control_enabled = control_listener.is_some();
    if let Some(listener) = control_listener {
        let bound = listener
            .local_addr()
            .map_err(|e| anyhow::anyhow!("control channel local_addr: {e}"))?;
        let published = crate::runtime::control::publish_key(&app.config().database.db_path, bound)
            .map_err(|e| anyhow::anyhow!("control channel key file: {e}"))?;
        let state = crate::runtime::control::ControlState::new(
            actions.clone(),
            published.key(),
            app.db().clone(),
        )
        .with_updates(updates.clone());
        tracing::info!(
            target: "prro::runtime::supervisor",
            %bound,
            key_file = %published.path().display(),
            "control channel listening (loopback only)"
        );
        let handle = tokio::spawn(crate::runtime::control::serve(
            listener,
            state,
            published,
            shutdown_rx.clone(),
        ));
        tasks.push(SupervisedTask::graceful("control", handle));
    }
    // The admin page: read-only over the same pools and the registry in force; stops with
    // the rest on the shared shutdown watch.
    let admin_ui_enabled = admin_ui_listener.is_some();
    if let Some(listener) = admin_ui_listener {
        let bound = listener
            .local_addr()
            .map_err(|e| anyhow::anyhow!("admin UI local_addr: {e}"))?;
        let state = crate::admin_ui::AdminUiState::new(
            app.db().clone(),
            app.db_secure().clone(),
            Some(live.clone()),
            bound,
        )
        .with_backup(app.config().backup.clone())
        .with_settings(crate::admin_ui::AdminSettings::production(
            app.config().clone(),
        ))
        .with_actions(actions.clone())
        .with_updates(updates.clone())
        .with_clock_check(clock_check.clone())
        .with_telemetry(telemetry_handle.clone())
        .with_page_listeners(page_listeners.clone())
        // The cash console hands its commands to the SAME write path as the REST ingress.
        .with_console(Arc::clone(&write_path));
        tracing::info!(
            target: "prro::runtime::supervisor",
            %bound,
            "admin UI listening (loopback only)"
        );
        let handle = tokio::spawn(crate::admin_ui::serve(listener, state, shutdown_rx.clone()));
        tasks.push(SupervisedTask::graceful("admin-ui", handle));
    }

    tracing::info!(
        target: "prro::runtime::supervisor",
        drain_interval_secs = drain_secs,
        probe_interval_secs = probe_secs,
        online_convergence_interval_secs = converge_secs,
        backup_enabled,
        backup_interval_secs = backup_secs,
        ingress_listeners = ingress_count,
        admin_ui_enabled,
        control_enabled,
        "supervisor: drain + return-online + online-convergence + backup + ingress tasks running"
    );

    // F1 + F2: hand the wait/teardown lifecycle to the generalized (test-
    // injectable) supervise core over the full named task set.
    // The run marker (`problems::journal::note_start` / `note_stop`): a run that never reaches
    // `note_stop` (power cut, killed) is reported by the next start's journal. Single-statement
    // writes on `gateway_meta`; a failure is logged, never a reason not to serve.
    let journal_db = app.db().clone();
    if let Err(e) = crate::problems::journal::note_start(
        &journal_db,
        chrono::Utc::now(),
        &crate::problems::gateway_version(),
    )
    .await
    {
        tracing::warn!(target: "prro::problems", error = %e, "run marker not written");
    }
    let result = supervise_task_set(app, shutdown, shutdown_tx, tasks).await;
    if let Err(e) = crate::problems::journal::note_stop(&journal_db, result.is_ok()).await {
        tracing::warn!(target: "prro::problems", error = %e, "run marker not written");
    }
    // Nothing of the stopped service outlives it through the update controller (the app
    // holds the controller; the controller must not keep the app's pools — review B1).
    if let Some(updates) = &updates {
        updates.detach();
    }
    result
}

/// Empties the fronts' slots when dropped: the routers this round put there hold its app.
struct ReleaseFronts(Arc<ListenerFronts>);

impl Drop for ReleaseFronts {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The round's side of its listener fronts, a supervised task. Before the shutdown flip: it
/// ends — a loop-death, audited — only if a listener's server ends unasked. At the flip: the
/// round's own fronts stop serving (axum's graceful shutdown, as its ingress servers did); then
/// it ends once no request can reach this round and none it was handed is still answered
/// ([`ListenerFronts::quiesced`]) — joined under the one shared grace.
fn spawn_fronts_task(
    fronts: Arc<ListenerFronts>,
    own: bool,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = async {
                while !*shutdown_rx.borrow_and_update() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {}
            () = fronts.died() => {
                anyhow::bail!("an ingress listener stopped serving before the shutdown");
            }
        }
        if own {
            fronts.stop_servers();
        }
        fronts.quiesced().await;
        Ok(())
    })
}

/// What a bound `RestHttp` listener serves.
enum IngressFront {
    /// The FN is registered and passed the D1 preflight — the real ingress router.
    Ready(Box<IngressState>),
    /// The FN is not in `fiscal_number_config` yet. The listener is bound, but it serves a
    /// router that holds no pools and no write path and answers `503 FN_NOT_PROVISIONED`.
    /// `parked` is the state it is activated with once its register has been brought up
    /// while the service runs; the supervisor keeps it, never the listener's router.
    NotProvisioned {
        fiscal_number: String,
        parked: Box<IngressState>,
    },
}

/// RS-2 piece-5b-ii — run the ingress startup preflight, then BIND every
/// `RestHttp` listener.  Done BEFORE any task is spawned so a preflight/bind
/// failure cleanly fails the boot (returns `Err` → process exits non-zero →
/// orchestrator restart), and so a bind error is a BOOT failure rather than a
/// runtime loop-death.  Returns the bound listeners + their per-listener axum
/// [`IngressState`] + supervised-task names, ready to spawn.
///
/// Preflight order (fail-closed):
///   1. D2 loopback-only guard over ALL listeners (a non-loopback `RestHttp`
///      address in the config refuses to boot; a register's setting widens the bind);
///   2. main-DB FN existence. A `RestHttp` listener whose FN is NOT in
///      `fiscal_number_config` no longer fails the boot (operator ruling 2026-12-05: the
///      gateway starts first, the register is added afterwards). It is bound as
///      [`IngressFront::NotProvisioned`]: no pools, no write path, `503` on every route —
///      so the secure-DB D1 state alone still cannot let a client reach the ledger for an
///      unconfigured FN;
///   3. per-`RestHttp`-FN D1 frozen-slot preflight (cash baseline + kind drift) — for
///      REGISTERED FNs only, and still a boot failure;
///   4. `driver_id` validation + the listener's front (both still boot failures). The
///      socket itself is bound by [`ListenerFronts::bind`] — by the caller, from the same
///      config and with the same checks, or earlier by the process that runs this app.
async fn bind_rest_ingress(
    app: &App,
    write_path: &Arc<dyn WritePathEntry>,
    registry: &BindingsRegistry,
    live: &RegistryHandle,
    start_set: Option<&std::collections::HashSet<String>>,
    fronts: &ListenerFronts,
) -> anyhow::Result<Vec<(server::FrontActivator, IngressFront)>> {
    let listeners = app.config().listeners.clone();

    // (1) D2 loopback-only pilot — refuse a non-loopback RestHttp bind.
    crate::config::validate_rs2_loopback_binds(&listeners)
        .map_err(|e| anyhow::anyhow!("RS-2 ingress loopback guard: {e}"))?;

    // (2) The FNs a listener may serve at once. With a watch loop: the set the service
    // started with (`start_set`, read once by the caller) — NOT the table re-read here: a
    // register a settings command added after that set was read is not provisioned yet;
    // its listener is parked and the watch loop brings it up. Without one: the main-DB
    // `fiscal_number_config`, read once. Either way the secure-DB D1 state alone never
    // lets a listener for an unconfigured FN bind as Ready (a stray `payment_methods`
    // slot must not let a bogus listener accept POSTs). Checked per-listener BEFORE D1.
    let configured_fns: std::collections::HashSet<String> = match start_set {
        Some(start_set) => start_set.clone(),
        None => crate::db::repositories::fiscal_number_config::list_all(app.db())
            .await
            .map_err(|e| anyhow::anyhow!("RS-2 ingress: read fiscal_number_config: {e}"))?
            .into_iter()
            .map(|c| c.fiscal_number)
            .collect(),
    };

    // (2b) one ingress front per FN — PRE-PASS (fail fast before binding).
    // Two RestHttp listeners for the same fiscal_number (e.g. on `127.0.0.1`
    // and `::1`) would stand up two inline write-path entrypoints for one FN,
    // leaning entirely on the RS-3 single-writer lease (invariant #2).  Reject
    // at config instead.
    let mut seen_fns: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for l in listeners
        .iter()
        .filter(|l| l.kind == ListenerKind::RestHttp)
    {
        if !seen_fns.insert(l.fiscal_number.as_str()) {
            anyhow::bail!(
                "RS-2 ingress: duplicate RestHttp listener for fn {} — exactly one \
                 ingress front per fiscal_number is allowed (single-writer invariant)",
                l.fiscal_number
            );
        }
    }

    let mut bound = Vec::new();
    for l in listeners
        .iter()
        .filter(|l| l.kind == ListenerKind::RestHttp)
    {
        // (3) main-DB FN existence. Unknown FN ⇒ the listener still binds, but as a
        // not-provisioned front (see `IngressFront`).
        let provisioned = configured_fns.contains(&l.fiscal_number);
        if !provisioned {
            // INFO: a fresh installation's ordinary start; the audit row below is its one entry
            // in the problem journal.
            tracing::info!(
                target: "prro::runtime::supervisor",
                fiscal_number = %l.fiscal_number,
                port = l.port,
                "RS-2 ingress listener fn is not among the registers the service started \
                 with — the listener answers 503 FN_NOT_PROVISIONED until `prro admin add-fn` + \
                 `prro admin add-operator` are run; the running service then brings the \
                 register up and the listener serves it (a restart does it too)"
            );
            let payload = serde_json::json!({
                "fn": l.fiscal_number,
                "port": l.port,
            })
            .to_string();
            if let Err(e) = audit_log::append(
                app.db(),
                "ingress_listener",
                &l.fiscal_number,
                "INGRESS_LISTENER_FN_NOT_PROVISIONED",
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await
            {
                tracing::error!(
                    target: "prro::runtime::supervisor",
                    error = %e,
                    "supervisor: not-provisioned audit row failed (non-fatal)"
                );
            }
        }

        // (4) D1 frozen-slot preflight per REGISTERED RestHttp FN (secure DB).
        if provisioned {
            preflight_d1_slots(app.db_secure(), &l.fiscal_number)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("RS-2 ingress D1 preflight (fn {}): {e}", l.fiscal_number)
                })?;
        }

        // (5) validate driver_id + the listener's front (bound by `ListenerFronts::bind`, with
        // SO_REUSEADDR as before; an error there is a boot failure too).
        let driver_id = DriverId::new(&l.driver_id).map_err(|e| {
            anyhow::anyhow!(
                "RS-2 ingress listener (fn {}) invalid driver_id: {e}",
                l.fiscal_number
            )
        })?;
        let port = fronts.port_for(&l.fiscal_number).ok_or_else(|| {
            anyhow::anyhow!(
                "RS-2 ingress listener (fn {}, port {}): no bound front for it",
                l.fiscal_number,
                l.port
            )
        })?;

        let front = if provisioned {
            IngressFront::Ready(Box::new(IngressState {
                main_pool: app.db().clone(),
                secure_pool: app.db_secure().clone(),
                listener_fn: l.fiscal_number.clone(),
                driver_id,
                protocol: Protocol::Rest,
                write_path: Arc::clone(write_path),
                // Pilot P0 — the status route reports when the FN's key expires.
                key_valid_to: registry
                    .get(&l.fiscal_number)
                    .and_then(|b| b.sign_ctx.session.cert_valid_to()),
                // ... read from the registry in force at each request, which can be
                // replaced while the service runs.
                registry: Some(live.clone()),
            }))
        } else {
            // What a Ready listener gets, but no key date: the register has no binding yet,
            // and the status route reads the key's date from the registry in force anyway.
            IngressFront::NotProvisioned {
                fiscal_number: l.fiscal_number.clone(),
                parked: Box::new(IngressState {
                    main_pool: app.db().clone(),
                    secure_pool: app.db_secure().clone(),
                    listener_fn: l.fiscal_number.clone(),
                    driver_id,
                    protocol: Protocol::Rest,
                    write_path: Arc::clone(write_path),
                    key_valid_to: None,
                    registry: Some(live.clone()),
                }),
            }
        };
        tracing::info!(
            target: "prro::runtime::supervisor",
            fiscal_number = %l.fiscal_number,
            listener = %port.name,
            provisioned,
            "RS-2 ingress listener ready"
        );
        bound.push((port.activator(&app.config().ingress), front));
    }
    Ok(bound)
}

/// The terminal-completion contract for a supervised task — how to read a
/// task that has stopped running.
///
/// The live discriminator is whether the shutdown watch was already flipped
/// when the task completed (see [`classify_completion`]); the tag is carried
/// for audit context and so a future task class with different semantics
/// (e.g. a one-shot that is SUPPOSED to finish early) slots in without
/// re-touching this RS-1 F1 seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedTerminal {
    /// drain / probe tick loops: run until the shutdown watch flips.  ANY
    /// completion BEFORE the flip (`Ok`, `Err`, or panic) is an invariant-bug
    /// loop-death.
    RunsUntilShutdown,
    /// axum ingress servers (RS-2 piece-5b-ii): `with_graceful_shutdown`
    /// returns `Ok(())` NORMALLY once the watch flips.  `Ok`-AFTER-flip is the
    /// normal graceful exit; `Ok`-BEFORE-flip (e.g. a swallowed bind/serve
    /// error) and any `Err`/panic are loop-death.
    GracefulOkAfterShutdown,
}

/// A supervised background task: a spawned handle + the name used in
/// logs/audits + its terminal-completion contract.
///
/// The handle yields `anyhow::Result<()>` (NOT bare `()`) so the F1 seam can
/// distinguish a graceful `Ok(())` from a real task `Err` — e.g. an axum
/// `serve().await` failure (RS-2 piece-5b-ii) — and audit the actual cause
/// instead of a generic "returned unexpectedly".  drain/probe loops return
/// `Ok(())` on watch-exit.
///
/// Fields are private — build via [`runs_until_shutdown`](Self::runs_until_shutdown)
/// or [`graceful`](Self::graceful) so a future precondition (e.g. name
/// validation for the audit entity_id) can be enforced in one place without a
/// breaking API change.
pub struct SupervisedTask {
    name: String,
    handle: JoinHandle<anyhow::Result<()>>,
    expected: ExpectedTerminal,
}

impl SupervisedTask {
    /// A [`RunsUntilShutdown`](ExpectedTerminal::RunsUntilShutdown) task — the
    /// drain / probe loops (any completion before the shutdown flip is a
    /// loop-death).
    pub fn runs_until_shutdown(
        name: impl Into<String>,
        handle: JoinHandle<anyhow::Result<()>>,
    ) -> Self {
        Self {
            name: name.into(),
            handle,
            expected: ExpectedTerminal::RunsUntilShutdown,
        }
    }

    /// A [`GracefulOkAfterShutdown`](ExpectedTerminal::GracefulOkAfterShutdown)
    /// task — an axum ingress server (RS-2 piece-5b-ii) whose
    /// `with_graceful_shutdown` returns `Ok(())` once the watch flips.  An
    /// `Ok`-after-flip is the normal exit; `Ok`-before-flip / `Err` / panic
    /// are loop-death.  The handle must yield the server result
    /// (`axum::serve(...).await.map_err(Into::into)`), NOT swallow it, so a
    /// `serve()` failure is captured in the F1 audit.
    pub fn graceful(name: impl Into<String>, handle: JoinHandle<anyhow::Result<()>>) -> Self {
        Self {
            name: name.into(),
            handle,
            expected: ExpectedTerminal::GracefulOkAfterShutdown,
        }
    }
}

/// What a supervised task's run produced once joined — lets the F1 seam tell a
/// graceful `Ok(())` from a real task `Err` (e.g. an axum `serve()` failure)
/// from a panic, so a pre-flip `Err` is audited WITH its cause rather than a
/// generic "returned unexpectedly".
enum TaskOutcome {
    /// `Ok(())` — graceful exit (axum) / watch-exit (drain/probe).
    ReturnedOk,
    /// `Err(_)` — e.g. an axum `serve()` error; carries the cause.
    ReturnedErr(anyhow::Error),
    /// Panicked (or cancelled — we never abort, so in practice a panic).
    Panicked(tokio::task::JoinError),
}

impl TaskOutcome {
    fn from_join(res: Result<anyhow::Result<()>, tokio::task::JoinError>) -> Self {
        match res {
            Ok(Ok(())) => TaskOutcome::ReturnedOk,
            Ok(Err(e)) => TaskOutcome::ReturnedErr(e),
            Err(je) => TaskOutcome::Panicked(je),
        }
    }

    /// `true` ONLY for a genuine panic (`JoinError::is_panic`) — the audit
    /// payload's `panicked` field.
    fn panicked(&self) -> bool {
        matches!(self, TaskOutcome::Panicked(je) if je.is_panic())
    }

    /// Audit / log detail.  For `ReturnedErr` this is the task's own error
    /// (the load-bearing improvement: a swallowed axum serve error is now
    /// surfaced).
    fn detail(&self) -> String {
        match self {
            TaskOutcome::ReturnedOk => "task returned Ok before the shutdown flip".to_string(),
            TaskOutcome::ReturnedErr(e) => format!("task returned Err: {e:#}"),
            TaskOutcome::Panicked(je) => format!("{je}"),
        }
    }
}

/// How a completed supervised task is treated.
enum Disposition {
    /// Expected wind-down — a panic is logged but does NOT trigger a restart.
    Normal,
    /// Invariant-bug loop death — CRITICAL audit + fail the supervisor for an
    /// orchestrator restart.
    LoopDeath,
}

/// Classify a task that stopped running, given its policy + whether the
/// shutdown watch had already been flipped at completion time.
///
/// The live axis is `watch_flipped`:
///   - BEFORE the flip nothing should stop — every policy ⇒ [`LoopDeath`]
///     (drain/probe early exit; axum `Ok`-before-flip / `Err` / panic);
///   - AFTER the flip every task is winding down ⇒ [`Normal`] (a panic is
///     logged by the caller, never a NEW restart — operator: post-shutdown
///     join results don't change F1 restart semantics).
///
/// `_expected` is part of the signature for audit context + future task
/// classes; today the two policies coincide on the `watch_flipped` axis, so it
/// is intentionally unused here.  When RS-2 piece-5b-ii adds a policy that
/// genuinely diverges, branch on it HERE (and add a variant-distinguishing
/// test).
///
/// [`LoopDeath`]: Disposition::LoopDeath
/// [`Normal`]: Disposition::Normal
fn classify_completion(_expected: ExpectedTerminal, watch_flipped: bool) -> Disposition {
    if watch_flipped {
        Disposition::Normal
    } else {
        Disposition::LoopDeath
    }
}

/// Log an abnormal task exit WITHOUT triggering a restart — used for
/// completions AFTER the watch flip (normal wind-down).  A graceful `Ok`
/// exit is silent; a panic or a real `Err` (e.g. an axum serve error during
/// graceful shutdown) is logged with its cause.
fn log_join_failure(name: &str, outcome: &TaskOutcome) {
    match outcome {
        TaskOutcome::ReturnedOk => {}
        TaskOutcome::ReturnedErr(e) => tracing::error!(
            target: "prro::runtime::supervisor",
            loop_name = name,
            error = %e,
            "supervised task returned Err during wind-down"
        ),
        TaskOutcome::Panicked(je) => tracing::error!(
            target: "prro::runtime::supervisor",
            loop_name = name,
            error = %je,
            "supervised task panicked during wind-down"
        ),
    }
}

/// The supervisor's wait + teardown lifecycle (F1), generalized to a NAMED
/// SET of supervised tasks (RS-2 piece-5b-i — drain/probe today, + per-listener
/// axum servers in 5b-ii).  Preserves the RS-1 F1 invariants:
///   - **biased** shutdown priority: the external `shutdown` is polled FIRST,
///     so a normal shutdown is never misread as a task death (and a task dying
///     at the SAME poll as shutdown is benignly suppressed — the process is
///     already going down, crash-equivalent / re-drained next boot);
///   - **one shared grace** bounds the join of ALL remaining tasks (never a
///     per-task sequential grace), matching the runbook's `TimeoutStopSec >
///     grace` (1×) contract;
///   - a task completing BEFORE the flip → CRITICAL `SUPERVISOR_LOOP_DIED`
///     audit + `Err` for an orchestrator restart; AFTER the flip → normal
///     wind-down (panics logged, no new restart).
///
/// Only the FIRST pre-flip loop-death is the audited restart cause; flipping
/// the watch then winds the siblings down under the shared grace.  Integration
/// tests inject handles here to drive each path without a real tick panic.
pub async fn supervise_task_set<F>(
    app: App,
    shutdown: F,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<SupervisedTask>,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    let (grace_secs, grace_clamped) = app.config().supervisor.clamped_shutdown_grace_seconds();
    if grace_clamped {
        tracing::info!(
            target: "prro::runtime::supervisor",
            raw = app.config().supervisor.shutdown_grace_seconds,
            clamped = grace_secs,
            "supervisor.shutdown_grace_seconds out of bounds; clamped"
        );
    }
    let grace = Duration::from_secs(grace_secs);

    tokio::pin!(shutdown);

    // Defensive: an empty set has nothing to supervise — just await shutdown.
    if tasks.is_empty() {
        shutdown.await;
        let _ = shutdown_tx.send(true);
        app.write_path_tasks().close();
        let _ = tokio::time::timeout(grace, app.write_path_tasks().wait()).await;
        drop(app);
        return Ok(());
    }

    // Move each handle into a tagged future so a completion tells us WHICH
    // task ended, under which policy, and HOW (Ok / Err / panic).
    let mut pending: FuturesUnordered<_> = tasks
        .into_iter()
        .map(|t| async move {
            let outcome = TaskOutcome::from_join(t.handle.await);
            (t.name, t.expected, outcome)
        })
        .collect();

    // ── Phase 1: WAIT — biased shutdown priority (F1 invariant). ──
    let first = tokio::select! {
        biased;
        () = &mut shutdown => None,
        completed = pending.next() => completed,
    };

    // Flip the watch → the still-running loops exit at their next biased select
    // poll (the in-flight tick bails between FNs, F2); axum servers begin
    // graceful shutdown.
    let _ = shutdown_tx.send(true);

    // A pre-flip completion (Phase 1 won over shutdown) is a loop-death.
    let mut loop_death: Option<String> = None;
    if let Some((name, expected, outcome)) = first {
        match classify_completion(expected, /* watch_flipped = */ false) {
            Disposition::LoopDeath => {
                audit_loop_died(&app, &name, expected, outcome).await;
                loop_death = Some(name);
            }
            // Unreachable today (pre-flip ⇒ LoopDeath); defensive for a future
            // "completes-early-Ok" task class.
            Disposition::Normal => log_join_failure(&name, &outcome),
        }
    } else {
        tracing::info!(
            target: "prro::runtime::supervisor",
            "supervisor: shutdown signal received; stopping tasks"
        );
    }

    // ── Phase 2: JOIN the rest under ONE shared grace (F1 invariant). ──
    // The watch is now flipped, so every remaining completion is expected
    // wind-down — `classify_completion(_, watch_flipped = true)` is `Normal`
    // for every policy by construction, so we log a panic but never trigger a
    // NEW restart (operator: post-shutdown join results don't change F1
    // restart semantics).
    let join_rest = async {
        while let Some((name, _expected, outcome)) = pending.next().await {
            log_join_failure(&name, &outcome);
        }
        // Invariant #9 — the write paths running detached from their request (a client that
        // left mid-request, `inline_binding`) finish under the same grace: the ingress server
        // above has stopped taking requests, so the tracker only drains.
        app.write_path_tasks().close();
        app.write_path_tasks().wait().await;
    };
    if tokio::time::timeout(grace, join_rest).await.is_err() {
        tracing::warn!(
            target: "prro::runtime::supervisor",
            grace_secs = grace.as_secs(),
            "supervised tasks did not finish within the shutdown grace; proceeding (per-doc drain is crash-safe)"
        );
    }

    // On grace-elapse the still-running tasks are DETACHED (not aborted —
    // crash-safe per the per-doc drain).  A detached task that captured an
    // `app.clone()` keeps the `Arc<App::Inner>` (PidLock + DB pools) alive
    // until IT ends; under the current single-supervisor-then-exit topology
    // that is bounded by process exit, so this `drop(app)` only releases the
    // supervisor's own clone.  (If a future caller runs `supervise_task_set`
    // and keeps the process alive afterwards, abort the survivors here first.)
    drop(app);
    match loop_death {
        Some(which) => Err(anyhow::anyhow!(
            "supervisor: {which} task exited before shutdown — failing for orchestrator restart (see SUPERVISOR_LOOP_DIED audit)"
        )),
        None => {
            tracing::info!(target: "prro::runtime::supervisor", "supervisor: shut down");
            Ok(())
        }
    }
}

/// RS-1 F1 compatibility wrapper — the drain + probe pair as a two-task
/// supervised set.  Preserved so existing call sites/tests stay byte-stable;
/// new call sites (RS-2 piece-5b-ii) build the [`SupervisedTask`] set directly.
pub async fn supervise_until_shutdown<F>(
    app: App,
    shutdown: F,
    shutdown_tx: watch::Sender<bool>,
    drain_handle: JoinHandle<anyhow::Result<()>>,
    probe_handle: JoinHandle<anyhow::Result<()>>,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send,
{
    supervise_task_set(
        app,
        shutdown,
        shutdown_tx,
        vec![
            SupervisedTask::runs_until_shutdown("drain", drain_handle),
            SupervisedTask::runs_until_shutdown("probe", probe_handle),
        ],
    )
    .await
}

/// Emit the durable CRITICAL `SUPERVISOR_LOOP_DIED` audit when a supervised
/// task exits before shutdown.  Panic-guarded (best-effort) like the probe-tick
/// audit contract — if the audit insert itself fails we fall back to tracing.
async fn audit_loop_died(app: &App, which: &str, expected: ExpectedTerminal, outcome: TaskOutcome) {
    let panicked = outcome.panicked();
    let detail = outcome.detail();
    tracing::error!(
        target: "prro::runtime::supervisor",
        loop_name = which,
        expected = ?expected,
        panicked,
        detail = %detail,
        "supervisor: task died before shutdown — failing the supervisor for orchestrator restart"
    );
    let payload = serde_json::json!({
        "loop": which,
        "expected": format!("{expected:?}"),
        "panicked": panicked,
        "detail": detail,
    });
    if let Err(audit_err) = audit_log::append(
        app.db(),
        "supervisor",
        which,
        "SUPERVISOR_LOOP_DIED",
        Severity::Critical,
        None,
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::error!(
            target: "prro::runtime::supervisor",
            audit_error = %audit_err,
            loop_name = which,
            "supervisor: CRITICAL SUPERVISOR_LOOP_DIED audit insert failed"
        );
    }
}

/// Build a fresh per-FN `fn_sign` map.  `build_fn_sign` stamps
/// `signingTime = now()`, so this is rebuilt for EACH consuming pass (the
/// one-shot reconcile here; per-tick by the loops in 5d) — NEVER cached for
/// the process lifetime.  An FN whose `fn_sign` build fails is skipped
/// (logged) so one bad key defers that FN rather than killing the pass.  This line, the
/// start's, is the WARN of such a fault: the loops' own lines of the same fault are INFO, so
/// that it is one entry in the problem journal, not one per loop.
fn build_fn_signs(registry: &BindingsRegistry, ctx: &str) -> HashMap<String, CheckSignBlob> {
    let mut map = HashMap::new();
    for fn_id in registry.fns() {
        if let Some(b) = registry.get(fn_id) {
            match build_fn_sign(&b.sign_ctx.session, fn_id) {
                Ok(blob) => {
                    map.insert(fn_id.to_string(), blob);
                }
                Err(e) => {
                    tracing::warn!(
                        target: "prro::runtime::supervisor",
                        fiscal_number = fn_id,
                        ctx,
                        error = ?e,
                        "fn_sign build failed; FN skipped this pass"
                    );
                }
            }
        }
    }
    map
}

/// Spawn the offline-backlog drain ticker — one tokio task iterating every
/// registered FN each `interval`.  `MissedTickBehavior::Skip` keeps a slow
/// drain from queueing missed ticks; `biased` select makes shutdown win.
fn spawn_drain_loop(
    app: App,
    live: RegistryHandle,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        // A second receiver for the between-FN check inside drain_tick — the
        // select! below holds `&mut shutdown_rx` for its `changed()` arm, so
        // the tick body cannot borrow the same receiver.
        let tick_shutdown = shutdown_rx.clone();
        let mut iv = tokio::time::interval(interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // F1 INVARIANT: this loop must return `Ok(())` ONLY (on watch-exit).
        // A `?`/`return Err(_)` added here would surface as a pre-flip
        // loop-death → CRITICAL audit + process restart.  Per-FN errors are
        // logged-and-skipped INSIDE `drain_tick`, never propagated.
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "drain loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    // The registry in force at this tick, and its registers.
                    let registry = live.current();
                    let fn_ids = registered(&registry);
                    drain_tick(&app, &registry, &fn_ids, &tick_shutdown).await;
                }
            }
        }
    })
}

/// One drain pass over all FNs ([`drain_register`] each).  It serves a register left
/// `GOING_ONLINE` by a start, a run cut short, a lifted block or a resolved hold; a register the
/// return-online probe brings back is drained by the probe's own pass ([`probe_tick`]).
async fn drain_tick(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    shutdown: &watch::Receiver<bool>,
) {
    for fn_id in fn_ids {
        // F2: bail BETWEEN FNs so a shutdown during a long multi-FN pass is
        // honored promptly instead of only after the whole pass returns.  The
        // residual unboundedness inside a single FN's per-doc drain is bounded
        // by the supervisor's grace-timeout join (crash-safe to cut).
        if *shutdown.borrow() {
            return;
        }
        let Some(b) = served(app, registry, fn_id).await else {
            continue;
        };
        drain_register(app, b, fn_id).await;
    }
}

/// THE scheduled drain of one register, for the drain tick and the return-online probe alike: one
/// run of the backoff-gated [`App::drain_offline_backlog_scheduled_with_keys`] (the register's
/// keys: the drain may have to re-sign its undelivered tail), then what its outcome asks of the
/// register's mode.  Rebuilds `fn_sign` FRESH (signingTime must be current at the wire call — NEVER
/// boot-cached).  An `fn_sign` build failure or a drain error is logged, never propagated — one bad
/// FN never stops the others or kills the loop.  The caller holds no lock (the drain takes the App
/// reconcile mutex, and under it the register's lease where it needs it).
///
/// While the tax service's "not registered" stands no drain runs, and a register left
/// `GOING_ONLINE` would refuse every sale: it goes back to selling offline in its own session
/// instead, whatever the drain's back-off says.
async fn drain_register(app: &App, b: &OperatorBindings, fn_id: &str) {
    match returning_under_a_suspicion(app, fn_id).await {
        Ok(false) => {}
        Ok(true) => {
            interrupt_after_tick(app, fn_id, DrainInterruptCause::NotRegistered).await;
            return;
        }
        Err(e) => {
            tracing::error!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                error = ?e,
                "drain tick: the register's registration readings could not be read"
            );
            return;
        }
    }
    let fn_sign = match build_fn_sign(&b.sign_ctx.session, fn_id) {
        Ok(s) => s,
        Err(e) => {
            tracing::info!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                error = ?e,
                "drain tick: fn_sign build failed; FN skipped this tick"
            );
            return;
        }
    };
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    match app
        .drain_offline_backlog_scheduled_with_keys(fn_id, &view, b)
        .await
    {
        Ok(outcome) => {
            tracing::debug!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                ?outcome,
                "drain tick complete"
            );
            // bd `PRRO_GATE-e69` step 3 — the drain reports its tick held because the head's
            // `lastChk` could not be asked: the register sells offline again while the tax
            // service cannot be asked. The decision about the mode is the supervisor's, as
            // `OFFLINE → GOING_ONLINE` is its probe's; an operator's own drain does not
            // interrupt. Here, ABOVE `App::drain_offline_backlog_scheduled`, whose own
            // back-off behaviour after a transport hold is pinned (`rec2_scheduled_after_…`).
            if let crate::app::ScheduledDrainOutcome::Ran(summary) = &outcome {
                if summary.held_because_lastchk_not_asked() {
                    interrupt_after_tick(app, fn_id, DrainInterruptCause::LastChkUnreachable).await;
                }
                // It answers, and its answer about the head is behind: nothing but time is missing,
                // and a register must not refuse sales for it.
                if summary.held_because_answer_behind() {
                    interrupt_after_tick(app, fn_id, DrainInterruptCause::AnswerBehind).await;
                }
                // The drain looked before its first send and may send nothing: a register that
                // delivers nothing must not refuse sales — back to selling offline too.
                if summary.nothing_may_be_sent() {
                    interrupt_after_tick(app, fn_id, DrainInterruptCause::NothingMayBeSent).await;
                }
                // "Not registered" to a document: it rests as after a lost answer, and the register
                // goes on in its own session.
                if summary.register_not_registered() {
                    interrupt_after_tick(app, fn_id, DrainInterruptCause::NotRegistered).await;
                }
            }
        }
        Err(e) => {
            tracing::error!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                error = ?e,
                "drain tick failed"
            );
        }
    }
}

/// Is the register `GOING_ONLINE` while a suspicion about its registration stands
/// (`registration_check::suspicion_stands`)? The first "not registered" came in the middle of a
/// return, or a start let the register out of an older version's block.
async fn returning_under_a_suspicion(app: &App, fn_id: &str) -> sqlx::Result<bool> {
    use crate::db::models::enums::NodeMode;
    let node = crate::db::repositories::node_state::get(app.db(), fn_id).await?;
    if node.map(|n| n.mode) != Some(NodeMode::GoingOnline) {
        return Ok(false);
    }
    crate::services::registration_check::suspicion_stands(app.db(), fn_id).await
}

/// bd `PRRO_GATE-e69` step 3 — one of the supervisor's loops interrupts a drain
/// (`App::interrupt_drain`, under the register's write lease). The drain's back-off is left as
/// it is (review round R3): the return-online probe tick waits for it ([`probe_tick`]). A refused
/// condition changes nothing and is logged by its name; a fault is logged, never propagated (the
/// loops' F1 contract).
async fn interrupt_after_tick(app: &App, fn_id: &str, cause: DrainInterruptCause) {
    match app.interrupt_drain(fn_id, cause).await {
        Ok(Ok(interrupted)) => {
            tracing::info!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                cause = cause.as_str(),
                ?interrupted,
                "drain interrupted; the register sells offline"
            );
        }
        Ok(Err(refused)) => {
            tracing::info!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                condition = refused.code(),
                "drain not interrupted: {refused:?}"
            );
        }
        Err(e) => {
            tracing::error!(
                target: "prro::runtime::supervisor",
                fiscal_number = fn_id,
                error = ?e,
                "drain interrupt failed"
            );
        }
    }
}

/// The supervisor's scheduled drain pass ([`drain_tick`], the real one) over `fn_ids`, for
/// integration tests (the crate's `*_for_testing` seam pattern): no shutdown pending.
#[cfg(any(test, feature = "test-support"))]
pub async fn drain_tick_for_testing(app: &App, registry: &BindingsRegistry, fn_ids: &[String]) {
    let (_keep, shutdown) = watch::channel(false);
    drain_tick(app, registry, fn_ids, &shutdown).await;
}

/// The supervisor's return-online probe pass ([`probe_tick`], the real one) over `fn_ids`, for
/// integration tests: no shutdown pending. Only the probe itself — not the cashier-role refresh
/// or the automatic code request the probe LOOP also runs on its ticks.
#[cfg(any(test, feature = "test-support"))]
pub async fn probe_tick_for_testing(app: &App, registry: &BindingsRegistry, fn_ids: &[String]) {
    let (_keep, shutdown) = watch::channel(false);
    probe_tick_under_shutdown_for_testing(app, registry, fn_ids, &shutdown).await;
}

/// [`probe_tick_for_testing`] under the test's own shutdown signal.
#[cfg(any(test, feature = "test-support"))]
pub async fn probe_tick_under_shutdown_for_testing(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    shutdown: &watch::Receiver<bool>,
) {
    probe_tick(app, registry, fn_ids, app.offline_holds(), shutdown).await;
}

/// The supervisor's online-convergence pass ([`convergence_tick`], the real one) over `fn_ids`,
/// for integration tests (the crate's `*_for_testing` seam pattern): no shutdown pending.
#[cfg(any(test, feature = "test-support"))]
pub async fn convergence_tick_for_testing(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
) {
    let (_keep, shutdown) = watch::channel(false);
    convergence_tick(app, registry, fn_ids, &shutdown).await;
}

/// The supervisor's automatic-Z pass ([`auto_z_tick`], the real one) over `fn_ids`, for
/// integration tests: no shutdown pending.
#[cfg(any(test, feature = "test-support"))]
pub async fn auto_z_tick_for_testing(app: &App, registry: &BindingsRegistry, fn_ids: &[String]) {
    let (_keep, shutdown) = watch::channel(false);
    auto_z_tick(app, registry, fn_ids, &shutdown).await;
}

/// The supervisor's held-probe loop's state across passes, for integration tests: the real
/// pass ([`held_probe_tick`]) with its per-register back-off kept between calls.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct HeldProbeLoopForTesting {
    backoff: HeldProbeBackoff,
    /// How far this loop's clock is ahead of the process's monotonic clock ([`Self::advance`]).
    skew: std::time::Duration,
}

#[cfg(any(test, feature = "test-support"))]
impl HeldProbeLoopForTesting {
    /// One held-probe pass over `fn_ids`, as the loop runs it (no shutdown pending). Returns
    /// whether some register was inside its stopped window.
    pub async fn tick(
        &mut self,
        app: &App,
        registry: &BindingsRegistry,
        fn_ids: &[String],
    ) -> bool {
        let (_keep, shutdown) = watch::channel(false);
        let skew = self.skew;
        let now = move || tokio::time::Instant::now() + skew;
        held_probe_tick(app, registry, fn_ids, &shutdown, &mut self.backoff, &now).await
    }

    /// The loop's clock moves on by `by`: its back-off and its stopped window are judged as if
    /// that much time had passed between passes (the invariant fuzzer's link lane).
    pub fn advance(&mut self, by: std::time::Duration) {
        self.skew += by;
    }
}

/// Spawn the B1 online-convergence ticker — one tokio task iterating every
/// registered FN each `interval`, driving resting online `SENT`/`KVT1` docs to
/// `ACK` via the reused recovery arms (OCF-5 runtime owner).  Exact structural
/// copy of [`spawn_drain_loop`]: `MissedTickBehavior::Skip` + `biased` select
/// makes shutdown win, and the loop returns `Ok(())` only (F1).
/// bd `PRRO_GATE-6bj` step 1 — the held-evidence probe loop.
///
/// For an FN whose transient send outcome is HELD (`SENDING` + `PENDING_APPLY` +
/// `routing_class = TransientRetry`, node `STOP_MODE`), ask DPS what it actually holds via the
/// existing `last_chk` probe and record the verdict in the audit log — so the operator who must
/// resolve the hold decides on a fact instead of a guess.
///
/// bd 6bj step 2: the loop now runs the held-send RESOLVER (`held_resolution`) on top of that probe.
/// For an FN with nothing held it makes ZERO wire calls — which is every FN, almost always. It
/// resolves `Accepted` only with the tax service's own id for the held document (from `lastChk`, or
/// — slice E1a — from the answer to a resend of the SAME stored bytes, made only when `lastChk`
/// shows the held document's predecessor, at most three wire attempts per document in total),
/// through the operator-completion orchestrator, and converges that document to `ACK` under the
/// FN's write lease. Every other answer leaves the hold exactly as it was. Interval:
/// `HELD_RESOLVE_TICK_INTERVAL` (one minute), with a five-minute backoff after a failed probe or an
/// unanswered resend — no-knob constants, the D6 precedent. A register in `STOP_MODE` (it cannot
/// sell until its hold is resolved) is asked every `HELD_RESOLVE_STOPPED_TICK_INTERVAL` (ten
/// seconds) instead, failed probe or not (operator 2026-12-14), for the first
/// `HELD_RESOLVE_STOPPED_FAST_WINDOW` (ten minutes) after the loop first sees it stopped; after
/// that once a minute, a failed probe waiting a minute too (a hold nobody settles must not cost the
/// tax service a signed `lastChk` every ten seconds all night). The window starts again once the
/// register has left `STOP_MODE` and is stopped again. The loop ticks every ten seconds while some
/// register is inside its window; the other registers keep their minute and their five-minute
/// backoff. The resend rules (window, three wire attempts) are the resolver's own and are not made
/// faster.
fn spawn_held_probe_loop(
    app: App,
    live: RegistryHandle,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let tick_shutdown = shutdown_rx.clone();
        // bd 6bj step 2: one minute while a hold rests (a hold-free tick is a SELECT per FN and no
        // wire call); a register whose probe failed backs off to the step-1 five-minute cadence.
        // Ten seconds while a register is inside its stopped window (`held_tick_interval`). The
        // first pass at once.
        let mut next = std::time::Duration::ZERO;
        let mut backoff = HeldProbeBackoff::default();
        // F1 INVARIANT: `Ok(())` only (on watch-exit); per-FN errors are logged-and-skipped
        // inside the tick, never propagated — same contract as every sibling loop.
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "held-evidence probe loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep(next) => {
                    // The registry in force at this tick, and its registers.
                    let registry = live.current();
                    let fn_ids = registered(&registry);
                    let any_fast = held_probe_tick(
                        &app,
                        &registry,
                        &fn_ids,
                        &tick_shutdown,
                        &mut backoff,
                        &tokio::time::Instant::now,
                    )
                    .await;
                    next = held_tick_interval(any_fast);
                }
            }
        }
    })
}

/// One held-evidence pass over all FNs.  Rebuilds `fn_sign` FRESH per FN (signingTime must be
/// current at the wire call — NEVER cached) — the mirror of [`convergence_tick`], for the same
/// reasons, with the same per-FN error isolation.
///
/// bd 6bj step 2: each FN goes through [`App::resolve_held_for_fn`] (the step-1 probe + audit, then
/// an automatic `Accepted` only when the tax service provably holds our document). A failed probe
/// (`Indeterminate`: transport, decode, `-4`, …) puts the FN on the five-minute backoff.
/// The held-probe tick's per-register backoff: a failed probe (`Indeterminate` — transport,
/// decode, `-4`, …) leaves the register alone until `now + interval`; any other outcome clears it.
/// It also remembers when each register was last asked, so that while the loop ticks every ten
/// seconds (some register is inside its stopped window) any other register is still asked once a
/// minute, and when each register was first seen stopped (forgotten once it is seen not stopped).
#[derive(Debug, Default)]
struct HeldProbeBackoff {
    until: std::collections::HashMap<String, tokio::time::Instant>,
    last: std::collections::HashMap<String, tokio::time::Instant>,
    stopped_since: std::collections::HashMap<String, tokio::time::Instant>,
}

impl HeldProbeBackoff {
    /// Whether the register is still waiting out a failed probe at `now`.
    fn is_waiting(&self, fn_id: &str, now: tokio::time::Instant) -> bool {
        self.until.get(fn_id).is_some_and(|until| now < *until)
    }

    /// Whether the register is asked at this pass: not while it waits out a failed probe; then a
    /// register inside its stopped window (`fast`) at every pass (every ten seconds), any other
    /// once its minute is over.
    fn due(&self, fn_id: &str, now: tokio::time::Instant, fast: bool) -> bool {
        use crate::services::reconciliation::held_resolution::HELD_RESOLVE_TICK_INTERVAL;
        if self.is_waiting(fn_id, now) {
            return false;
        }
        fast || self
            .last
            .get(fn_id)
            .is_none_or(|at| now >= *at + HELD_RESOLVE_TICK_INTERVAL)
    }

    /// The register at this pass, read `stopped` (`STOP_MODE`) or not: whether it is inside its
    /// stopped window — stopped, and first seen stopped less than
    /// `HELD_RESOLVE_STOPPED_FAST_WINDOW` ago (that moment is recorded here, and forgotten when it
    /// is seen not stopped, so a register stopped again gets a new window) — and whether it is
    /// asked at this pass. Returns `(fast, due)`.
    fn at_pass(&mut self, fn_id: &str, now: tokio::time::Instant, stopped: bool) -> (bool, bool) {
        use crate::services::reconciliation::held_resolution::HELD_RESOLVE_STOPPED_FAST_WINDOW;
        let fast = if stopped {
            let since = *self.stopped_since.entry(fn_id.to_string()).or_insert(now);
            now < since + HELD_RESOLVE_STOPPED_FAST_WINDOW
        } else {
            self.stopped_since.remove(fn_id);
            false
        };
        (fast, self.due(fn_id, now, fast))
    }

    /// Record one probe's outcome for the register.
    fn record(
        &mut self,
        fn_id: &str,
        failed: bool,
        now: tokio::time::Instant,
        interval: std::time::Duration,
    ) {
        self.last.insert(fn_id.to_string(), now);
        if failed {
            self.until.insert(fn_id.to_string(), now + interval);
        } else {
            self.until.remove(fn_id);
        }
    }

    /// The register was asked, with no outcome to record (the pass failed locally).
    fn touch(&mut self, fn_id: &str, now: tokio::time::Instant) {
        self.last.insert(fn_id.to_string(), now);
    }
}

/// Whether one resolver pass puts the register on the five-minute backoff: a failed probe, or a
/// resend (E1a) that got no answer or a refusal — the link or the tax service is not taking it now,
/// and asking every minute would only add load. Every other outcome (including "too soon", which
/// already says when to come back) keeps the one-minute cadence.
fn held_outcome_backs_off(
    outcome: &crate::services::reconciliation::held_resolution::HeldOutcome,
) -> bool {
    use crate::services::reconciliation::held_resolution::{HeldOutcome, KeepReason};
    matches!(
        outcome,
        HeldOutcome::Kept(
            KeepReason::Indeterminate { .. }
                | KeepReason::ResendUnanswered { .. }
                | KeepReason::ResendRefused { .. }
        )
    )
}

/// The wait after a pass that backs off, while the register is STOPPED (`STOP_MODE`) over its
/// hold and inside its ten-minute window (`HELD_RESOLVE_STOPPED_FAST_WINDOW`; after it, a minute):
/// half the ten-second stopped tick (the next pass starts ten seconds after this one ENDS),
/// so the very next pass asks again. Rehearsal 2026-12-14: the link came back, the probe at that
/// moment still failed, and the five-minute wait kept the register unable to sell for six minutes
/// although the next probe resolved it in one call.
pub(crate) const HELD_PROBE_STOPPED_BACKOFF: std::time::Duration =
    std::time::Duration::from_secs(5);

/// How long a register waits after a pass that backs off: short while it is inside its stopped
/// window (`fast`: it cannot sell until the hold is resolved); a minute once it has been stopped
/// longer — still stopped, so not the five minutes, but no faster than it is asked; `otherwise`
/// — the five-minute protection of the tax service from a register that is not stopped. Read from
/// `node_state.mode == STOP_MODE` (the hold's stop reason itself is not recorded where the backoff
/// is decided).
fn held_backoff_interval(
    stopped: bool,
    fast: bool,
    otherwise: std::time::Duration,
) -> std::time::Duration {
    use crate::services::reconciliation::held_resolution::HELD_RESOLVE_TICK_INTERVAL;
    if fast {
        HELD_PROBE_STOPPED_BACKOFF
    } else if stopped {
        HELD_RESOLVE_TICK_INTERVAL
    } else {
        otherwise
    }
}

/// The pause before the next pass: ten seconds while some register is inside its stopped window,
/// else a minute.
fn held_tick_interval(any_fast: bool) -> std::time::Duration {
    use crate::services::reconciliation::held_resolution::{
        HELD_RESOLVE_STOPPED_TICK_INTERVAL, HELD_RESOLVE_TICK_INTERVAL,
    };
    if any_fast {
        HELD_RESOLVE_STOPPED_TICK_INTERVAL
    } else {
        HELD_RESOLVE_TICK_INTERVAL
    }
}

/// One pass; returns whether any register was inside its stopped window at it (one SELECT per
/// register). `now` is the loop's clock (`tokio::time::Instant::now` — a `test-support` build's
/// `HeldProbeLoopForTesting` moves it on by its skew).
async fn held_probe_tick(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    shutdown: &watch::Receiver<bool>,
    backoff: &mut HeldProbeBackoff,
    now: &(dyn Fn() -> tokio::time::Instant + Sync),
) -> bool {
    use crate::services::reconciliation::held_evidence_probe::HELD_PROBE_TICK_INTERVAL;
    let mut any_fast = false;
    for fn_id in fn_ids {
        // F2: bail BETWEEN FNs so shutdown is honored promptly.
        if *shutdown.borrow() {
            return any_fast;
        }
        let stopped = matches!(
            crate::db::repositories::node_state::get(app.db(), fn_id).await,
            Ok(Some(ns)) if ns.mode == crate::db::models::enums::NodeMode::StopMode
        );
        let (fast, due) = backoff.at_pass(fn_id, now(), stopped);
        any_fast |= fast;
        if !due {
            continue;
        }
        let Some(b) = served(app, registry, fn_id).await else {
            continue;
        };
        let fn_sign = match build_fn_sign(&b.sign_ctx.session, fn_id) {
            Ok(s) => s,
            Err(e) => {
                backoff.touch(fn_id, now());
                tracing::info!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "held-evidence probe tick: fn_sign build failed; FN skipped this tick"
                );
                continue;
            }
        };
        let view = RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: &fn_sign,
        };
        match app.resolve_held_for_fn(fn_id, &view).await {
            Ok(Some(resolution)) => {
                // `stopped` / `fast` as read before the pass: a pass that resolved the hold does
                // not back off at all, so only a still-stopped register gets the shorter wait.
                backoff.record(
                    fn_id,
                    held_outcome_backs_off(&resolution.outcome),
                    now(),
                    held_backoff_interval(stopped, fast, HELD_PROBE_TICK_INTERVAL),
                );
                tracing::info!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    ?resolution,
                    "held-send resolver: verdict for the resting hold"
                );
                // bd `PRRO_GATE-e69` step 3 — the pass reports that the hold's `lastChk` could
                // not be asked: a drain stopped over its hold sells offline again (the interrupt's
                // own conditions decide — a drain hold, STOP_MODE; already interrupted → nothing).
                // This loop's decision, under the register's lease; `check-held` does not.
                if resolution.last_chk_not_asked {
                    interrupt_after_tick(app, fn_id, DrainInterruptCause::HeldLastChkUnreachable)
                        .await;
                }
            }
            Ok(None) => {
                // No hold rests: nothing to wait out.
                backoff.record(fn_id, false, now(), HELD_PROBE_TICK_INTERVAL);
            }
            Err(e) => {
                backoff.touch(fn_id, now());
                tracing::error!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "held-evidence probe tick failed; FN skipped this tick"
                );
            }
        }
    }
    any_fast
}

fn spawn_convergence_loop(
    app: App,
    live: RegistryHandle,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        // Second receiver for the between-FN check inside convergence_tick (see
        // spawn_drain_loop).
        let tick_shutdown = shutdown_rx.clone();
        let mut iv = tokio::time::interval(interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // F1 INVARIANT: this loop must return `Ok(())` ONLY (on watch-exit).
        // A `?`/`return Err(_)` here would surface as a pre-flip loop-death →
        // CRITICAL audit + process restart.  Per-FN errors are
        // logged-and-skipped INSIDE `convergence_tick`, never propagated.
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "online-convergence loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    // The registry in force at this tick, and its registers.
                    let registry = live.current();
                    let fn_ids = registered(&registry);
                    convergence_tick(&app, &registry, &fn_ids, &tick_shutdown).await;
                }
            }
        }
    })
}

/// One online-convergence pass over all FNs.  Rebuilds `fn_sign` FRESH per FN
/// (signingTime must be current at the wire call — NEVER cached) and routes
/// through the A4-gated [`App::converge_online_for_fn`].  A per-FN `fn_sign`
/// build failure or tick error is logged and skipped — one bad FN never stops
/// the others or kills the loop.  Mirror of [`drain_tick`].
async fn convergence_tick(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    shutdown: &watch::Receiver<bool>,
) {
    for fn_id in fn_ids {
        // F2: bail BETWEEN FNs so a shutdown during a long multi-FN pass is
        // honored promptly instead of only after the whole pass returns.
        if *shutdown.borrow() {
            return;
        }
        let Some(b) = served(app, registry, fn_id).await else {
            continue;
        };
        let fn_sign = match build_fn_sign(&b.sign_ctx.session, fn_id) {
            Ok(s) => s,
            Err(e) => {
                tracing::info!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "online-convergence tick: fn_sign build failed; FN skipped this tick"
                );
                continue;
            }
        };
        let view = RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: &fn_sign,
        };
        match app.converge_online_for_fn(fn_id, &view).await {
            Ok(summary) => {
                tracing::debug!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    ?summary,
                    "online-convergence tick complete"
                );
            }
            Err(e) => {
                tracing::error!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "online-convergence tick failed"
                );
            }
        }
    }
}

/// Spawn the T3 (RULING 3.4) UNCONDITIONAL auto-Z ticker — one tokio task
/// iterating every registered FN each `interval`, closing (durably) any shift
/// that has crossed its 24h document-derived budget. Exact structural copy of
/// [`spawn_convergence_loop`]: `MissedTickBehavior::Skip` + `biased` select makes
/// shutdown win, the loop returns `Ok(())` only (F1), and per-FN errors are
/// logged-and-skipped inside [`auto_z_tick`] (never propagated). Reads the ONE
/// production clock ([`crate::services::time_budget::SystemClock`]).
fn spawn_auto_z_loop(
    app: App,
    live: RegistryHandle,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let tick_shutdown = shutdown_rx.clone();
        let mut iv = tokio::time::interval(interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // F1 INVARIANT: this loop must return `Ok(())` ONLY (on watch-exit).
        // Per-FN errors are logged-and-skipped INSIDE `auto_z_tick`.
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "auto-z loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    // The registry in force at this tick, and its registers.
                    let registry = live.current();
                    let fn_ids = registered(&registry);
                    auto_z_tick(&app, &registry, &fn_ids, &tick_shutdown).await;
                }
            }
        }
    })
}

/// One auto-Z pass over all FNs. Rebuilds `fn_sign` FRESH per FN (signingTime
/// must be current at the wire call for the online Z leg — NEVER cached) and
/// routes through the UNCONDITIONAL [`App::auto_z_close_over_limit_for_fn`] with
/// the production [`SystemClock`]. A per-FN `fn_sign` build failure or tick error
/// is logged and skipped — one bad FN never stops the others or kills the loop.
/// Mirror of [`convergence_tick`].
async fn auto_z_tick(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    shutdown: &watch::Receiver<bool>,
) {
    let clock = crate::services::time_budget::SystemClock;
    for fn_id in fn_ids {
        // F2: bail BETWEEN FNs so a shutdown during a long multi-FN pass is
        // honored promptly.
        if *shutdown.borrow() {
            return;
        }
        let Some(b) = served(app, registry, fn_id).await else {
            continue;
        };
        let fn_sign = match build_fn_sign(&b.sign_ctx.session, fn_id) {
            Ok(s) => s,
            Err(e) => {
                tracing::info!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "auto-z tick: fn_sign build failed; FN skipped this tick"
                );
                continue;
            }
        };
        let view = RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: &fn_sign,
        };
        match app
            .auto_z_close_over_limit_for_fn(fn_id, &clock, &view)
            .await
        {
            Ok(outcome) => {
                use crate::services::write_path::AutoZOutcome;
                // Emit a durable audit ONLY when the ticker actually acted (Issued
                // / Escalated) — a NotDue tick is silent (the common case).
                match &outcome {
                    AutoZOutcome::NotDue => {}
                    AutoZOutcome::Issued => {
                        tracing::info!(
                            target: "prro::runtime::supervisor",
                            fiscal_number = fn_id,
                            "auto-z tick: shift closed durably at the 24h boundary"
                        );
                        emit_auto_z_audit(app, fn_id, "AUTO_Z_SHIFT_LIMIT_CLOSED", None).await;
                    }
                    AutoZOutcome::Escalated { code } => {
                        tracing::info!(
                            target: "prro::runtime::supervisor",
                            fiscal_number = fn_id,
                            code = %code,
                            "auto-z tick: 24h Z attempt did not succeed — handled via \
                             the existing Z failure route (retry / RMR), never silent"
                        );
                        emit_auto_z_audit(app, fn_id, "AUTO_Z_SHIFT_LIMIT_ESCALATED", Some(code))
                            .await;
                    }
                    AutoZOutcome::ScheduledIssued => {
                        tracing::info!(
                            target: "prro::runtime::supervisor",
                            fiscal_number = fn_id,
                            "auto-z tick: shift closed durably by the register's scheduled Z"
                        );
                        emit_auto_z_audit(app, fn_id, "AUTO_Z_SCHEDULED_CLOSED", None).await;
                    }
                    AutoZOutcome::ScheduledEscalated { code } => {
                        tracing::info!(
                            target: "prro::runtime::supervisor",
                            fiscal_number = fn_id,
                            code = %code,
                            "auto-z tick: scheduled Z attempt did not succeed — handled via \
                             the existing Z failure route (retry / RMR), never silent"
                        );
                        emit_auto_z_audit(app, fn_id, "AUTO_Z_SCHEDULED_ESCALATED", Some(code))
                            .await;
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "auto-z tick failed"
                );
            }
        }
    }
}

/// Best-effort durable audit for an auto-Z action (Issued / Escalated). A failed
/// audit insert is logged, never fatal (mirrors the probe-tick audit contract).
async fn emit_auto_z_audit(app: &App, fn_id: &str, event: &str, code: Option<&str>) {
    let payload = serde_json::json!({ "fiscal_number": fn_id, "code": code }).to_string();
    let severity = if code.is_some() {
        Severity::Critical
    } else {
        Severity::Info
    };
    if let Err(e) = audit_log::append(
        app.db(),
        "shift",
        fn_id,
        event,
        severity,
        None,
        Some(&payload),
    )
    .await
    {
        tracing::error!(
            target: "prro::runtime::supervisor",
            fiscal_number = fn_id,
            audit_error = %e,
            "auto-z tick: audit insert failed (non-fatal)"
        );
    }
}

/// Spawn the RS-4 backup ticker — one tokio task that snapshots + prunes BOTH
/// DB files (`main` + `secure`) every `interval`.  Same F1/F2/biased/Skip
/// discipline as [`spawn_drain_loop`]; a backup failure is logged-and-swallowed
/// inside [`crate::db::backup::snapshot_and_prune`] and NEVER fails the loop or
/// the fiscal path (F1).  Unlike the per-FN loops the FIRST tick is delayed by
/// one full interval (`interval_at`): an instant-after-boot snapshot only
/// duplicates the on-disk DB an operator already has, and would make every
/// short-lived supervised process snapshot needlessly.
fn spawn_backup_loop(
    app: App,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        // First tick at now + interval (NOT immediate — see fn doc).
        let mut iv = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut first_tick = true;
        // F1 INVARIANT: this loop returns `Ok(())` ONLY (on watch-exit); backup
        // errors are swallowed inside the tick body, never propagated.
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "backup loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    backup_tick(&app, &mut first_tick).await;
                }
            }
        }
    })
}

/// RS-3 inbox-reaper runtime tick — an age-gated sweep on a fixed interval (NOT
/// per-FN; the reaper is inbox-global).  Mirrors [`spawn_backup_loop`]: errors
/// are swallowed inside the tick body (the sweep is idempotent — the next tick
/// retries), so this loop returns `Ok(())` ONLY on shutdown (F1).  Closes the
/// runtime-structural 202-hang edges (an A4-unexpected inline Noop / an
/// `advance_to_ack` fault / a pre-lease binding failure) without a reboot.
fn spawn_reaper_loop(
    app: App,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut iv = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "inbox-reaper loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    match crate::services::reconciliation::inbox_reaper::sweep(
                        app.db(),
                        Some(crate::services::reconciliation::inbox_reaper::REAPER_STALE_THRESHOLD),
                    )
                    .await
                    {
                        Ok(reaped) => tracing::debug!(
                            target: "prro::runtime::supervisor",
                            ?reaped,
                            "inbox-reaper tick complete"
                        ),
                        Err(e) => tracing::error!(
                            target: "prro::runtime::supervisor",
                            error = ?e,
                            "inbox-reaper tick failed (swallowed; retries next tick)"
                        ),
                    }
                }
            }
        }
    })
}

/// One backup pass: ensure the dir exists, then snapshot + prune `main` then
/// `secure`.  The same-device advisory runs ONCE (first tick).  Every failure
/// is logged-and-swallowed (F2: a bad backup never stops the supervisor or the
/// fiscal path).
async fn backup_tick(app: &App, first_tick: &mut bool) {
    let dir = app.config().backup.dir.clone();
    let keep_last = app.config().backup.keep_last;
    let max_age_days = app.config().backup.max_age_days;

    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            target: "prro::runtime::supervisor",
            dir = %dir.display(),
            error = ?e,
            "backup tick: cannot create backup dir; skipped this tick"
        );
        return;
    }

    if *first_tick {
        *first_tick = false;
        backup_same_device_advisory(app, &dir).await;
    }

    let main_path = app.config().database.db_path.clone();
    let secure_path = app.config().database.secure_db_path.clone();
    let _ = crate::db::backup::snapshot_and_prune(
        app.db(),
        &main_path,
        &dir,
        "main",
        keep_last,
        max_age_days,
    )
    .await;
    let _ = crate::db::backup::snapshot_and_prune(
        app.db_secure(),
        &secure_path,
        &dir,
        "secure",
        keep_last,
        max_age_days,
    )
    .await;
}

/// Emit an advisory (a log line + a Warning `BACKUP_ON_SAME_DEVICE` audit row) once
/// if `backup_dir` shares a physical device with the live main DB — a single disk
/// failure would then lose BOTH the ledger and its backups.  The log line is INFO:
/// the problem journal counts every WARN line, and the audit row already is this
/// advice's one entry there.  Best-effort: a metadata/audit error is
/// logged-and-swallowed, never fails the loop.
async fn backup_same_device_advisory(app: &App, backup_dir: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let live = app.config().database.db_path.clone();
        if let (Ok(d), Ok(l)) = (std::fs::metadata(backup_dir), std::fs::metadata(&live)) {
            if d.dev() == l.dev() {
                tracing::info!(
                    target: "prro::runtime::supervisor",
                    backup_dir = %backup_dir.display(),
                    live_db = %live.display(),
                    "backup directory is on the SAME device as the live DB — a single disk failure loses both; use a second physical device (see docs/operations/RETENTION_POLICY.md)"
                );
                let payload = serde_json::json!({
                    "backup_dir": backup_dir.display().to_string(),
                    "live_db": live.display().to_string(),
                });
                let _ = crate::db::repositories::audit_log::append(
                    app.db(),
                    "backup",
                    &backup_dir.display().to_string(),
                    "BACKUP_ON_SAME_DEVICE",
                    crate::db::models::enums::Severity::Warning,
                    None,
                    Some(&payload.to_string()),
                )
                .await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (app, backup_dir);
    }
}

/// Spawn the return-online probe ticker — one tokio task iterating every
/// registered FN each `interval`.  Same skip/biased discipline as the drain
/// loop.
fn spawn_probe_loop(
    app: App,
    live: RegistryHandle,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        // Second receiver for the between-FN check inside probe_tick (see
        // spawn_drain_loop).
        let tick_shutdown = shutdown_rx.clone();
        let mut iv = tokio::time::interval(interval);
        iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut roles =
            super::cashier_roles_refresh::RefreshSchedule::starting(std::time::Instant::now());
        // Offline codes asked for when a register runs low (off unless configured).
        let codes = app.config().offline.auto_replenish();
        let mut codes_due = auto_replenish::Schedule::starting(std::time::Instant::now());
        let mut codes_memory = auto_replenish::Memory::default();
        // F1 INVARIANT: this loop must return `Ok(())` ONLY (on watch-exit).
        // A `?`/`return Err(_)` added here would surface as a pre-flip
        // loop-death → CRITICAL audit + process restart.  Per-FN errors are
        // logged-and-skipped INSIDE `probe_tick`, never propagated.
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::supervisor", "probe loop: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = iv.tick() => {
                    // The registry in force at this tick, and its registers.
                    let registry = live.current();
                    let fn_ids = registered(&registry);
                    probe_tick(&app, &registry, &fn_ids, app.offline_holds(), &tick_shutdown).await;
                    // The cashiers' roles ride on this loop: read from the tax service
                    // on its first tick (not at boot — an unreachable service must not
                    // delay the start), then on `RefreshSchedule`'s terms.
                    if roles.is_due(std::time::Instant::now()) {
                        let all_answered = super::cashier_roles_refresh::refresh_all(
                            &app,
                            &registry,
                            &fn_ids,
                            &tick_shutdown,
                        )
                        .await;
                        roles.passed(all_answered, std::time::Instant::now());
                    }
                    // Offline codes ride on this loop too: the first look is on its first
                    // tick, so "at start" and "right after coming back online" need no
                    // hook of their own.
                    if codes.enabled && codes_due.is_due(std::time::Instant::now()) {
                        auto_replenish_all(
                            &app,
                            &registry,
                            &fn_ids,
                            &tick_shutdown,
                            None,
                            &codes,
                            &mut codes_memory,
                        )
                        .await;
                        codes_due.passed(std::time::Instant::now(), codes.check_every);
                    }
                }
            }
        }
    })
}

/// One pass of the automatic request for offline codes over all registers
/// (`offline_sync::auto_replenish`). A register without a loaded key is skipped; nothing
/// is propagated — what happened is in the audit log.
///
/// The connection check before a request goes to the register's OWN tax-service address
/// (a test register and a production one may talk to different servers); `reachability`
/// replaces it for every register (tests).
pub async fn auto_replenish_all(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    shutdown: &watch::Receiver<bool>,
    reachability: Option<&dyn DpsReachability>,
    settings: &auto_replenish::Settings,
    memory: &mut auto_replenish::Memory,
) {
    for fn_id in fn_ids {
        if *shutdown.borrow() {
            return;
        }
        let Some(binding) = served(app, registry, fn_id).await else {
            continue;
        };
        let own = registry
            .endpoint_of(fn_id)
            .and_then(TcpReachability::for_endpoint);
        let probe = match reachability {
            Some(injected) => Some(injected),
            None => own.as_ref().map(|probe| probe as &dyn DpsReachability),
        };
        let outcome = auto_replenish::tick_for_register(
            app,
            binding.dps.as_ref(),
            &binding.sign_ctx,
            probe,
            settings,
            fn_id,
            memory,
            std::time::Instant::now(),
        )
        .await;
        tracing::debug!(target: "prro::runtime::supervisor", ?outcome, "offline codes: register looked at");
    }
}

/// The registers of a registry, as the loops walk them.
fn registered(registry: &BindingsRegistry) -> Vec<String> {
    registry.fns().map(str::to_string).collect()
}

/// The keys a loop works for the register with; `None` — the loop passes it by: no key is loaded,
/// or the tax service no longer holds the register (`services::deregistered`) and no loop asks
/// about it, sends for it or writes a row of it. A state that cannot be read is the loop's own
/// next read to report.
async fn served<'r>(
    app: &App,
    registry: &'r BindingsRegistry,
    fn_id: &str,
) -> Option<&'r OperatorBindings> {
    let bindings = registry.get(fn_id)?;
    match crate::services::deregistered::is_deregistered(app.db(), fn_id).await {
        Ok(true) => None,
        Ok(false) | Err(_) => Some(bindings),
    }
}

/// One return-online probe pass over all FNs.  Rebuilds `fn_sign` FRESH per FN
/// then delegates to [`offline_hold::probe_unless_held`] — a register held
/// offline by a command is passed by, any other is probed (read-only over the wire — flips
/// `Offline → GoingOnline` on a reachable DPS).  A register it moved is drained
/// AT ONCE, in this same pass ([`drain_register`]: the backlog flush + final
/// `GoingOnline → Online`, or back to `Offline`): in `GOING_ONLINE` every sale is
/// refused, so the register does not wait there for the drain loop's next tick.
/// Mirrors the W8 return-online probe
/// loop's CRITICAL-audit-on-infra-error contract (see
/// [`crate::services::offline_sync::return_online_probe`]) so a DB/audit
/// failure is durably visible, not merely traced.
async fn probe_tick(
    app: &App,
    registry: &BindingsRegistry,
    fn_ids: &[String],
    holds: &offline_hold::Deadlines,
    shutdown: &watch::Receiver<bool>,
) {
    for fn_id in fn_ids {
        // F2: bail between FNs on shutdown (see drain_tick).
        if *shutdown.borrow() {
            return;
        }
        let Some(b) = served(app, registry, fn_id).await else {
            continue;
        };
        // bd `PRRO_GATE-e69` step 3, review round R3 — a register whose scheduled drain is not
        // due (its back-off window is open) is neither asked nor moved: leaving `OFFLINE`, where
        // it sells, for `GOING_ONLINE`, where it does not, is of no use before the drain may run.
        // So after an interrupted drain the cycles of a half-open link follow the drain's own
        // back-off, and the register sells offline in between.
        if !app.drain_due(fn_id).await {
            continue;
        }
        let fn_sign = match build_fn_sign(&b.sign_ctx.session, fn_id) {
            Ok(s) => s,
            Err(e) => {
                tracing::info!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = ?e,
                    "probe tick: fn_sign build failed; FN skipped this tick"
                );
                continue;
            }
        };
        match offline_hold::probe_unless_held(
            app,
            holds,
            &crate::services::time_budget::SystemClock,
            std::time::Instant::now(),
            app.config().offline.enforcement_toggles(),
            b.dps.as_ref(),
            fn_id,
            &fn_sign,
        )
        .await
        {
            // The probe moved the register under its write lease — it waited for a document in
            // progress, as the other moves of these loops do — and has given the lease back: the
            // drain takes the App reconcile mutex first, a lease only under it.
            // Not on a shutdown: the next start's drain takes a register left `GOING_ONLINE`.
            Ok(TickOutcome::Success { .. }) if !*shutdown.borrow() => {
                drain_register(app, b, fn_id).await;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(
                    target: "prro::runtime::supervisor",
                    fiscal_number = fn_id,
                    error = %e,
                    "probe tick error (DB or audit insert failure)"
                );
                let payload = serde_json::json!({
                    "fiscal_number": fn_id,
                    "error": format!("{e:#}"),
                });
                if let Err(audit_err) = audit_log::append(
                    app.db(),
                    "return_online_probe",
                    fn_id,
                    "RETURN_ONLINE_PROBE_LOOP_ERROR",
                    Severity::Critical,
                    None,
                    Some(&payload.to_string()),
                )
                .await
                {
                    tracing::error!(
                        target: "prro::runtime::supervisor",
                        audit_error = %audit_err,
                        fiscal_number = fn_id,
                        "probe tick: CRITICAL audit insert failed; loop continues"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod held_probe_backoff_tests {
    use super::HeldProbeBackoff;
    use std::time::Duration;

    /// Which resolver outcomes back off: the failed probe and the resend that got no answer or a
    /// refusal — nothing else (a too-soon pass, a kept predecessor, an acceptance keep the minute).
    #[test]
    fn only_a_failed_probe_or_an_unanswered_or_refused_resend_backs_off() {
        use crate::services::reconciliation::held_resolution::{HeldOutcome, KeepReason};
        let backs_off = |r: KeepReason| super::held_outcome_backs_off(&HeldOutcome::Kept(r));
        assert!(backs_off(KeepReason::Indeterminate { reason: "t".into() }));
        assert!(backs_off(KeepReason::ResendUnanswered {
            detail: "t".into()
        }));
        assert!(backs_off(KeepReason::ResendRefused {
            code: Some(-3),
            detail: "ERROR_SAVE".into()
        }));
        for r in [
            KeepReason::ResendTooSoon { wait_secs: 10 },
            KeepReason::ResendAttemptsSpent { used: 3 },
            KeepReason::ResendNotPermitted { why: "x".into() },
            KeepReason::Predecessor {
                actual_id: "1".into(),
            },
            KeepReason::NoChecks,
            KeepReason::DuplicateNotShown {
                after: Box::new(KeepReason::NoChecks),
            },
        ] {
            assert!(!backs_off(r.clone()), "{r:?}");
        }
        assert!(!super::held_outcome_backs_off(&HeldOutcome::Accepted {
            server_fiscal_no: "1".into(),
            document_state: "ACK".into(),
        }));
    }

    #[test]
    fn a_failed_probe_waits_out_exactly_the_interval_and_a_good_one_clears_it() {
        let t0 = tokio::time::Instant::now();
        let five = Duration::from_secs(300);
        let mut b = HeldProbeBackoff::default();
        assert!(!b.is_waiting("4001601370", t0), "nothing recorded yet");

        b.record("4001601370", true, t0, five);
        assert!(b.is_waiting("4001601370", t0), "right after the failure");
        assert!(b.is_waiting("4001601370", t0 + Duration::from_secs(299)));
        assert!(
            !b.is_waiting("4001601370", t0 + five),
            "the interval is over at exactly now + interval"
        );
        assert!(
            !b.is_waiting("4001602958", t0),
            "other registers are not held back"
        );

        b.record("4001601370", false, t0 + Duration::from_secs(1), five);
        assert!(
            !b.is_waiting("4001601370", t0 + Duration::from_secs(2)),
            "an answered probe clears the backoff"
        );
    }

    // Rehearsal 2026-12-14 (F2) + operator "30–60 s — can be more often": a register STOPPED over
    // its hold is asked every ten seconds, failed probe or not, for ten minutes after it was first
    // seen stopped, then once a minute (a failed probe waiting a minute); any other register keeps
    // the one-minute cadence and the five-minute backoff. The pass after this one starts ten
    // seconds after this one ENDS, i.e. no earlier than `t0 + 10 s` for a probe recorded at `t0`.
    const STOPPED: &str = "4001601370";
    const NOT_STOPPED: &str = "4001602958";

    /// The loop ticks every ten seconds while some register is inside its stopped window, else
    /// every minute.
    #[test]
    fn the_loop_ticks_every_ten_seconds_while_a_register_is_stopped() {
        assert_eq!(super::held_tick_interval(true), Duration::from_secs(10));
        assert_eq!(super::held_tick_interval(false), Duration::from_secs(60));
    }

    /// A stopped register whose probe failed waits at most until the next ten-second pass.
    #[test]
    fn a_stopped_register_is_asked_again_at_the_next_pass_after_a_failed_probe() {
        use crate::services::reconciliation::held_evidence_probe::HELD_PROBE_TICK_INTERVAL;
        let t0 = tokio::time::Instant::now();
        let wait = super::held_backoff_interval(true, true, HELD_PROBE_TICK_INTERVAL);
        assert!(wait <= Duration::from_secs(10), "{wait:?}");
        let mut b = HeldProbeBackoff::default();
        b.record(STOPPED, true, t0, wait);
        assert!(b.is_waiting(STOPPED, t0), "not hammered within the pass");
        assert!(
            !b.is_waiting(STOPPED, t0 + Duration::from_secs(10)),
            "asked again at the next ten-second pass"
        );
    }

    /// A stopped register is due at every pass — not once a minute.
    #[test]
    fn a_stopped_register_is_due_at_every_ten_second_pass() {
        use crate::services::reconciliation::held_evidence_probe::HELD_PROBE_TICK_INTERVAL;
        let t0 = tokio::time::Instant::now();
        let mut b = HeldProbeBackoff::default();
        assert!(b.due(STOPPED, t0, true), "never asked → due");
        b.record(STOPPED, false, t0, HELD_PROBE_TICK_INTERVAL);
        assert!(b.due(STOPPED, t0 + Duration::from_secs(10), true));
    }

    /// A register that is not stopped: asked once a minute even while the loop ticks every ten
    /// seconds, and a failed probe keeps it away for five minutes.
    #[test]
    fn a_register_not_stopped_keeps_the_minute_and_the_five_minute_backoff() {
        use crate::services::reconciliation::held_evidence_probe::HELD_PROBE_TICK_INTERVAL;
        let t0 = tokio::time::Instant::now();
        let mut b = HeldProbeBackoff::default();
        assert!(b.due(NOT_STOPPED, t0, false), "never asked → due");

        b.record(NOT_STOPPED, false, t0, HELD_PROBE_TICK_INTERVAL);
        assert!(!b.due(NOT_STOPPED, t0 + Duration::from_secs(10), false));
        assert!(!b.due(NOT_STOPPED, t0 + Duration::from_secs(59), false));
        assert!(b.due(NOT_STOPPED, t0 + Duration::from_secs(60), false));

        let wait = super::held_backoff_interval(false, false, HELD_PROBE_TICK_INTERVAL);
        assert_eq!(wait, Duration::from_secs(300));
        b.record(NOT_STOPPED, true, t0, wait);
        assert!(!b.due(NOT_STOPPED, t0 + Duration::from_secs(60), false));
        assert!(!b.due(NOT_STOPPED, t0 + Duration::from_secs(299), false));
        assert!(b.due(NOT_STOPPED, t0 + Duration::from_secs(300), false));
    }

    /// A register asked at `t0` whose pass failed locally (`touch`: no outcome to record) counts as
    /// asked: at the pass ten seconds later — the loop ticks so while another register is stopped —
    /// it is not due before its minute; the stopped one is.
    #[test]
    fn a_register_asked_without_an_outcome_is_not_due_at_the_next_ten_second_pass() {
        let t0 = tokio::time::Instant::now();
        let mut b = HeldProbeBackoff::default();
        b.touch(NOT_STOPPED, t0);
        b.touch(STOPPED, t0);
        let pass = t0 + Duration::from_secs(10);
        assert!(!b.due(NOT_STOPPED, pass, false));
        assert!(b.due(STOPPED, pass, true));
    }

    /// A stopped register is asked at every ten-second pass for the first ten minutes after it was
    /// first seen stopped, and once a minute after that.
    #[test]
    fn a_stopped_register_is_asked_every_ten_seconds_for_ten_minutes_then_once_a_minute() {
        use crate::services::reconciliation::held_evidence_probe::HELD_PROBE_TICK_INTERVAL;
        let t0 = tokio::time::Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = HeldProbeBackoff::default();
        assert_eq!(
            b.at_pass(STOPPED, t0, true),
            (true, true),
            "first seen stopped"
        );
        b.record(STOPPED, false, t0, HELD_PROBE_TICK_INTERVAL);
        assert_eq!(b.at_pass(STOPPED, at(10), true), (true, true));
        b.record(STOPPED, false, at(590), HELD_PROBE_TICK_INTERVAL);
        assert_eq!(
            b.at_pass(STOPPED, at(599), true),
            (true, true),
            "still inside"
        );
        // Ten minutes after it was first seen stopped: the window is over.
        assert_eq!(b.at_pass(STOPPED, at(600), true), (false, false));
        assert_eq!(b.at_pass(STOPPED, at(649), true), (false, false));
        assert_eq!(
            b.at_pass(STOPPED, at(650), true),
            (false, true),
            "its minute"
        );
        b.record(STOPPED, false, at(650), HELD_PROBE_TICK_INTERVAL);
        assert_eq!(b.at_pass(STOPPED, at(660), true), (false, false));
        assert_eq!(b.at_pass(STOPPED, at(710), true), (false, true));
    }

    /// After its window a stopped register's failed probe waits one minute: not the five minutes of
    /// a register that is not stopped, not the five seconds of the window.
    #[test]
    fn after_the_window_a_failed_probe_of_a_stopped_register_waits_one_minute() {
        use crate::services::reconciliation::held_evidence_probe::HELD_PROBE_TICK_INTERVAL;
        assert_eq!(
            super::held_backoff_interval(true, false, HELD_PROBE_TICK_INTERVAL),
            Duration::from_secs(60)
        );
        assert_eq!(
            super::held_backoff_interval(true, true, HELD_PROBE_TICK_INTERVAL),
            Duration::from_secs(5)
        );
        assert_eq!(
            super::held_backoff_interval(false, false, HELD_PROBE_TICK_INTERVAL),
            Duration::from_secs(300)
        );
    }

    /// The window starts again when the register has been seen out of `STOP_MODE` and is stopped
    /// again; a register that stays stopped keeps its first moment.
    #[test]
    fn the_window_restarts_once_the_register_has_left_stop_mode() {
        let t0 = tokio::time::Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = HeldProbeBackoff::default();
        assert!(b.at_pass(STOPPED, t0, true).0);
        assert!(
            !b.at_pass(STOPPED, at(700), true).0,
            "stayed stopped: no new window"
        );
        assert!(
            !b.at_pass(STOPPED, at(710), false).0,
            "not stopped: no window"
        );
        assert!(
            b.at_pass(STOPPED, at(720), true).0,
            "stopped again: a new window"
        );
        assert!(b.at_pass(STOPPED, at(1319), true).0);
        assert!(!b.at_pass(STOPPED, at(1320), true).0);
    }

    /// The advice about a backup folder on the database's own disk is ONE problem — its audit
    /// row: the log line beside it is not counted as a second one.
    #[tokio::test]
    async fn the_same_disk_backup_advice_is_one_problem_not_two() {
        use crate::problems::{journal, store};
        use tracing_subscriber::layer::SubscriberExt;
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::telemetry::logs::ErrorCountLayer),
        );
        let dir = tempfile::tempdir().unwrap();
        let db = dir
            .path()
            .join("advice.db")
            .display()
            .to_string()
            .replace('\\', "/");
        let cfg = crate::config::AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap();
        let app = crate::app::App::boot(cfg).await.unwrap();
        let mut journal = journal::Journal::new(
            app.db().clone(),
            journal::Thresholds::from_cfg(&app.config().problems),
            std::sync::Arc::new(crate::services::time_budget::SystemClock),
        )
        .with_extra(journal::Extra::from_cfg(app.config()));

        super::backup_same_device_advisory(&app, dir.path()).await;
        journal.tick().await.unwrap();

        let of_the_advice: Vec<(String, i64)> = store::list(app.db(), None)
            .await
            .unwrap()
            .into_iter()
            .filter(|p| p.kind.starts_with("BACKUP_") || p.code.contains("supervisor.rs"))
            .map(|p| (p.kind, p.count))
            .collect();
        // Where the system does not tell the disks apart there is no advice at all.
        let expected = if cfg!(unix) {
            vec![("BACKUP_ON_SAME_DEVICE".to_string(), 1)]
        } else {
            Vec::new()
        };
        assert_eq!(of_the_advice, expected);
    }

    /// The first start of a new installation — the tax service does not answer yet, the
    /// listener's register is not added yet — is two problems, the two audit rows, each once,
    /// and none of them "possibly our defect": the log lines beside them are not counted.
    #[tokio::test]
    async fn a_first_start_without_link_and_register_is_two_rows_and_no_defect_of_ours() {
        use crate::problems::{journal, store, ProblemClass};
        use tracing_subscriber::layer::SubscriberExt;
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::telemetry::logs::ErrorCountLayer),
        );
        let dir = tempfile::tempdir().unwrap();
        let db = dir
            .path()
            .join("first.db")
            .display()
            .to_string()
            .replace('\\', "/");
        let cfg = crate::config::AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n\n\
             [[listeners]]\ntype = \"rest_http\"\nport = 0\ndriver_id = \"drv-rest\"\n\
             fn = \"4000000101\"\nlisten_addr = \"127.0.0.1\"\n"
        ))
        .unwrap();
        let app = crate::app::App::boot(cfg).await.unwrap();
        // Nothing listens on the discard port: the eager connection fails at once.
        let dps = super::open_dps_channel(&app, "http://127.0.0.1:9", Duration::from_secs(1))
            .await
            .unwrap();
        let registry = crate::runtime::bindings::BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            dps,
            &crate::runtime::key_loader::JksOperatorKeyLoader,
        )
        .await
        .unwrap();
        // The stop is asked for already: the start goes through its checks and ends before it
        // serves.
        super::run_with_registry(
            app.clone(),
            std::sync::Arc::new(registry),
            std::future::ready(()),
        )
        .await
        .unwrap();
        journal::Journal::new(
            app.db().clone(),
            journal::Thresholds::from_cfg(&app.config().problems),
            std::sync::Arc::new(crate::services::time_budget::SystemClock),
        )
        // The log lines are read only with these.
        .with_extra(journal::Extra::from_cfg(app.config()))
        .tick()
        .await
        .unwrap();

        let problems = store::list(app.db(), None).await.unwrap();
        for kind in [
            "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT",
            "INGRESS_LISTENER_FN_NOT_PROVISIONED",
        ] {
            let counts: Vec<i64> = problems
                .iter()
                .filter(|p| p.kind == kind)
                .map(|p| p.count)
                .collect();
            assert_eq!(counts, vec![1], "{kind}");
        }
        let ours: Vec<(&str, &str)> = problems
            .iter()
            .filter(|p| p.class() == ProblemClass::OurDefect)
            .map(|p| (p.kind.as_str(), p.code.as_str()))
            .collect();
        assert_eq!(ours, Vec::<(&str, &str)>::new());
    }

    /// A pass over three registers reports "a register was stopped" wherever the stopped one is
    /// (so the loop waits ten seconds), and "none" when none is (a minute).
    #[tokio::test]
    async fn a_pass_reports_a_stopped_register_wherever_it_is_among_three() {
        use crate::db::models::enums::NodeMode;
        let dir = tempfile::tempdir().unwrap();
        let db = dir
            .path()
            .join("held.db")
            .display()
            .to_string()
            .replace('\\', "/");
        let cfg = crate::config::AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap();
        let app = crate::app::App::boot(cfg).await.unwrap();
        let dps: std::sync::Arc<dyn crate::transports::dps::channel::DpsChannel> =
            std::sync::Arc::new(
                crate::transports::dps::GrpcDpsChannel::connect_lazy(
                    "http://127.0.0.1:9",
                    Duration::from_secs(1),
                )
                .unwrap(),
            );
        // No operator: no register is bound, so a pass reads each one's mode and asks nobody.
        let registry = crate::runtime::bindings::BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            dps,
            &crate::runtime::key_loader::JksOperatorKeyLoader,
        )
        .await
        .unwrap();
        let fns: Vec<String> = ["4000000101", "4000000102", "4000000103"]
            .iter()
            .map(|f| f.to_string())
            .collect();
        for f in &fns {
            crate::db::repositories::fiscal_number_config::insert(
                app.db(),
                &crate::db::repositories::fiscal_number_config::NewFnConfig {
                    fiscal_number: f.clone(),
                    tax_number: "12345678".into(),
                    vat_payer_inn: None,
                    fiscal_mode: crate::db::models::enums::FiscalMode::Test,
                    org_name: None,
                    point_name: None,
                    org_address: None,
                    tsp_enabled: false,
                    offline_enabled: true,
                    national_check_enabled: false,
                    min_offline_codes: 0,
                    max_offline_codes: 0,
                },
            )
            .await
            .unwrap();
            let inserted = sqlx::query(
                "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
                 next_lnd, backend_profile_id, transport_profile_id) \
                 VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
            )
            .bind(f)
            .execute(app.db())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
            assert_eq!(inserted, Ok(()));
        }
        let (_tx, shutdown) = tokio::sync::watch::channel(false);
        for (modes, stopped_long_ago, expect_fast) in [
            (
                [NodeMode::Online, NodeMode::StopMode, NodeMode::Online],
                false,
                true,
            ),
            (
                [NodeMode::StopMode, NodeMode::Online, NodeMode::Online],
                false,
                true,
            ),
            (
                [NodeMode::Online, NodeMode::Online, NodeMode::Online],
                false,
                false,
            ),
            // Stopped since before its ten-minute window: the loop ticks once a minute again.
            (
                [NodeMode::Online, NodeMode::StopMode, NodeMode::Online],
                true,
                false,
            ),
        ] {
            for (f, mode) in fns.iter().zip(modes) {
                sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
                    .bind(mode.as_str())
                    .bind(f)
                    .execute(app.db())
                    .await
                    .unwrap();
            }
            let mut b = HeldProbeBackoff::default();
            if stopped_long_ago {
                let then = tokio::time::Instant::now()
                    .checked_sub(Duration::from_secs(11 * 60))
                    .expect("a monotonic clock older than eleven minutes");
                for f in &fns {
                    b.at_pass(f, then, true);
                }
            }
            let fast = super::held_probe_tick(
                &app,
                &registry,
                &fns,
                &shutdown,
                &mut b,
                &tokio::time::Instant::now,
            )
            .await;
            assert_eq!(fast, expect_fast, "{modes:?} long ago: {stopped_long_ago}");
            let wait = if expect_fast { 10 } else { 60 };
            assert_eq!(
                super::held_tick_interval(fast),
                Duration::from_secs(wait),
                "{modes:?} long ago: {stopped_long_ago}"
            );
        }
    }
}
