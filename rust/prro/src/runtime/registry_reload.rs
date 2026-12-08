//! The service picks up cashiers added (or changed) while it runs.
//!
//! A settings command may now run beside the serving gateway (`runtime::singleton`,
//! `admin::open_for_settings`). This is the other half: the gateway notices that the
//! operators it built its registry from have changed, builds a new registry to the side,
//! and publishes it (`runtime::bindings::RegistryHandle`) — the next request and the next
//! tick of every loop use it.
//!
//! **How it notices.** Not a counter somebody must remember to bump: a fingerprint of what
//! the registry is built FROM — the `operators` rows, the registers, and each key file's
//! size and modification time — looked at every few seconds. A row edited by hand, or a
//! key file replaced at the same path, is seen too.
//!
//! **What a reload may never do** is take a working register down or change who signs in
//! the middle of a shift. For every register whose signers changed the decision
//! ([`judge`]) is made holding that register's write gate, so no request of it is in
//! flight between the look at the shift and the publish:
//!
//! * its key no longer loads → it KEEPS the binding it had;
//! * its shift is not closed → the change is taken only if it merely ADDS cashiers (the
//!   same primary, every loaded key unchanged); otherwise it keeps what it had, and the
//!   change is taken once the shift is closed;
//! * its shift is closed → the new binding is taken;
//! * a register that did not exist when the service started is left out — bringing a new
//!   register up needs the boot work a register gets at start (a later slice).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::app::App;
use crate::db::models::enums::{Severity, ShiftState};
use crate::db::repositories::{audit_log, fiscal_number_config, node_state, operators};
use crate::runtime::bindings::{
    BindingsRegistry, OperatorBindings, OperatorKeyLoader, RegistryHandle, RegistryPublisher,
};
use crate::transports::dps::channel::DpsChannel;

/// How often the fingerprint is looked at.
pub const WATCH_EVERY: Duration = Duration::from_secs(5);

/// What a reload needs to build a registry the way the service built its first one.
pub struct Reloader {
    /// The main tax-service address and its channel.
    pub endpoint: String,
    pub dps: Arc<dyn DpsChannel>,
    /// The TEST registers' own address, registers and channel, when they have one.
    pub test_route: Option<(String, Vec<String>, Arc<dyn DpsChannel>)>,
    pub loader: Arc<dyn OperatorKeyLoader>,
    /// The registers that existed when the service started.
    pub known_at_start: HashSet<String>,
    /// How often to look.
    pub every: Duration,
    /// The fingerprint taken BEFORE the registry in force was built — never after: a
    /// change made between the build and a fingerprint taken later would be counted as
    /// already applied and go unnoticed. `None` — rebuild at the first look.
    pub built_from: Option<String>,
}

/// Who signs on a register: its primary operator and every operator whose key is loaded,
/// with their certificates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signers {
    pub primary: String,
    pub loaded: BTreeMap<String, Vec<u8>>,
}

impl Signers {
    pub fn of(binding: &OperatorBindings) -> Self {
        let certs = binding.loaded_operator_certs();
        Self {
            // The primary is listed first.
            primary: certs.first().map(|(id, _)| id.clone()).unwrap_or_default(),
            loaded: certs.into_iter().collect(),
        }
    }

    /// `self` has everything `old` had, unchanged, under the same primary — it only added.
    fn only_adds_to(&self, old: &Signers) -> bool {
        self.primary == old.primary
            && old
                .loaded
                .iter()
                .all(|(id, cert)| self.loaded.get(id) == Some(cert))
    }
}

/// Why a register keeps the binding it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepWhy {
    /// The newly built registry has no binding for it: its primary key did not load.
    KeyNoLongerLoads,
    /// Its shift is not closed and the change is more than added cashiers.
    ShiftNotClosed,
}

/// What happens to one register's binding at a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    TakeNew,
    KeepOld(KeepWhy),
    /// Not served: the register appeared after the service started.
    LeaveOut,
}

/// Decide for one register. `None` — it has a binding neither before nor after.
pub fn judge(
    old: Option<&Signers>,
    new: Option<&Signers>,
    shift_closed: bool,
    known_at_start: bool,
) -> Option<Verdict> {
    match (old, new) {
        (None, None) => None,
        (Some(_), None) => Some(Verdict::KeepOld(KeepWhy::KeyNoLongerLoads)),
        (None, Some(_)) => Some(if known_at_start {
            Verdict::TakeNew
        } else {
            Verdict::LeaveOut
        }),
        (Some(old), Some(new)) => Some(if shift_closed || new.only_adds_to(old) {
            Verdict::TakeNew
        } else {
            Verdict::KeepOld(KeepWhy::ShiftNotClosed)
        }),
    }
}

/// A fingerprint of everything the registry is built from.
pub async fn fingerprint(app: &App) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    let mut put = |part: &[u8]| {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    };
    let mut rows = operators::list_all(app.db_secure())
        .await
        .map_err(|e| anyhow::anyhow!("operators: {e}"))?;
    rows.sort_by_key(|row| row.id);
    for row in &rows {
        put(&row.id.to_le_bytes());
        put(row.operator_id.as_bytes());
        put(row.fiscal_number.as_bytes());
        put(row.key_path.as_bytes());
        put(&row.key_pass_enc);
        put(&[u8::from(row.is_active), u8::from(row.is_primary)]);
        // The key file itself: replaced at the same path, it is a different key.
        let file = match std::fs::metadata(&row.key_path) {
            Ok(meta) => format!("{}:{:?}", meta.len(), meta.modified().ok()),
            Err(_) => "missing".to_string(),
        };
        put(file.as_bytes());
    }
    let mut registers = fiscal_number_config::list_all(app.db()).await?;
    registers.sort_by(|a, b| a.fiscal_number.cmp(&b.fiscal_number));
    for register in &registers {
        put(register.fiscal_number.as_bytes());
        put(register.fiscal_mode.as_str().as_bytes());
        put(register.tax_number.as_bytes());
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// What a reload came to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reloaded {
    /// Registers whose new binding was taken.
    pub taken: Vec<String>,
    /// Registers that keep their binding until their shift is closed.
    pub deferred: Vec<String>,
    /// Registers that keep their binding because their key no longer loads.
    pub kept: Vec<String>,
    /// Registers left out because they appeared after the service started.
    pub left_out: Vec<String>,
}

async fn note(app: &App, fiscal_number: &str, event: &str, severity: Severity, detail: &str) {
    let payload = serde_json::json!({ "fiscal_number": fiscal_number, "detail": detail });
    if let Err(error) = audit_log::append(
        app.db(),
        "registry",
        fiscal_number,
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::warn!(target: "prro::runtime::registry_reload", %error, event, "audit row failed");
    }
}

/// Build a registry from what is in the databases now, decide register by register, and
/// publish the result.
pub async fn reload_and_publish(
    app: &App,
    reloader: &Reloader,
    live: &RegistryHandle,
    publisher: &RegistryPublisher,
) -> anyhow::Result<Reloaded> {
    // Built to the side; the channels are the ones the service already has.
    let built = super::supervisor::build_routed_registry(
        app,
        &reloader.endpoint,
        Arc::clone(&reloader.dps),
        reloader.test_route.clone(),
        reloader.loader.as_ref(),
    )
    .await?;
    let current = live.current();

    let signers = |registry: &BindingsRegistry, fiscal_number: &str| {
        registry.get(fiscal_number).map(Signers::of)
    };
    let mut changed: Vec<String> = current
        .fns()
        .chain(built.fns())
        .map(str::to_string)
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|fiscal_number| signers(&current, fiscal_number) != signers(&built, fiscal_number))
        .collect();
    // One order for every reload: the only place that holds several gates at once.
    changed.sort();

    // No request of a changed register is in flight from here to the publish.
    let mut gates = Vec::with_capacity(changed.len());
    for fiscal_number in &changed {
        gates.push(app.acquire_fn_gate(fiscal_number).await);
    }

    let mut out = Reloaded::default();
    let mut keep = Vec::new();
    for fiscal_number in &changed {
        // A register without a node state has no shift.
        let shift_closed = node_state::get(app.db(), fiscal_number)
            .await?
            .is_none_or(|node| node.shift_state == ShiftState::Closed);
        let verdict = judge(
            signers(&current, fiscal_number).as_ref(),
            signers(&built, fiscal_number).as_ref(),
            shift_closed,
            reloader.known_at_start.contains(fiscal_number),
        );
        match verdict {
            Some(Verdict::TakeNew) => out.taken.push(fiscal_number.clone()),
            Some(Verdict::KeepOld(KeepWhy::ShiftNotClosed)) => {
                keep.push(fiscal_number.clone());
                out.deferred.push(fiscal_number.clone());
            }
            Some(Verdict::KeepOld(KeepWhy::KeyNoLongerLoads)) => {
                keep.push(fiscal_number.clone());
                out.kept.push(fiscal_number.clone());
            }
            Some(Verdict::LeaveOut) => out.left_out.push(fiscal_number.clone()),
            None => {}
        }
    }
    // Registers whose signers did not change keep the very binding they have.
    let unchanged: Vec<String> = current
        .fns()
        .filter(|fiscal_number| !changed.iter().any(|c| c == fiscal_number))
        .map(str::to_string)
        .collect();
    keep.extend(unchanged);

    let merged = Arc::new(built.kept_from(&current, &keep, &out.left_out));
    publisher.publish(Arc::clone(&merged));
    drop(gates);

    for fiscal_number in &out.taken {
        note(
            app,
            fiscal_number,
            "REGISTRY_RELOADED",
            Severity::Info,
            "the register's cashiers were re-read while the service runs",
        )
        .await;
    }
    for fiscal_number in &out.deferred {
        note(
            app,
            fiscal_number,
            "REGISTRY_RELOAD_DEFERRED_SHIFT_OPEN",
            Severity::Warning,
            "a key or the primary cashier changed while the shift is not closed; the change \
             takes effect once the shift is closed",
        )
        .await;
    }
    for fiscal_number in &out.kept {
        note(
            app,
            fiscal_number,
            "REGISTRY_RELOAD_KEPT_OLD_BINDING",
            Severity::Warning,
            "the primary cashier's key no longer loads; the register keeps the key it had",
        )
        .await;
    }
    for fiscal_number in &out.left_out {
        note(
            app,
            fiscal_number,
            "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART",
            Severity::Warning,
            "the register was added after the service started; it is served after a restart",
        )
        .await;
    }
    Ok(out)
}

/// Is the shift of any of `registers` closed now?
async fn any_closed(app: &App, registers: &[String]) -> bool {
    for fiscal_number in registers {
        if let Ok(node) = node_state::get(app.db(), fiscal_number).await {
            if node.is_none_or(|node| node.shift_state == ShiftState::Closed) {
                return true;
            }
        }
    }
    false
}

/// The watch loop. Returns `Ok(())` only, on shutdown: every error inside a tick is
/// logged and the tick is tried again — a reload that fails must not take the service
/// down with it.
pub fn spawn_watch_loop(
    app: App,
    reloader: Reloader,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reloader.every);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // What the registry in force was built from.
        let mut applied = reloader.built_from.clone();
        let mut deferred: Vec<String> = Vec::new();
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!(target: "prro::runtime::registry_reload", "registry watch: shutdown; exiting");
                        return Ok(());
                    }
                }
                _ = ticker.tick() => {
                    let now = match fingerprint(&app).await {
                        Ok(now) => now,
                        Err(error) => {
                            tracing::warn!(target: "prro::runtime::registry_reload", %error, "registry watch: could not read the settings");
                            continue;
                        }
                    };
                    let due = applied.as_ref() != Some(&now) || any_closed(&app, &deferred).await;
                    if !due {
                        continue;
                    }
                    match reload_and_publish(&app, &reloader, &live, &publisher).await {
                        Ok(done) => {
                            tracing::info!(target: "prro::runtime::registry_reload", ?done, "registry watch: reloaded");
                            // The cashiers' roles of the registers that changed, at once
                            // rather than at the next half-hourly refresh.
                            if !done.taken.is_empty() {
                                super::cashier_roles_refresh::refresh_all(
                                    app.db(),
                                    &live.current(),
                                    &done.taken,
                                    &shutdown_rx,
                                )
                                .await;
                            }
                            applied = Some(now);
                            deferred = done.deferred;
                        }
                        Err(error) => {
                            tracing::warn!(target: "prro::runtime::registry_reload", %error, "registry watch: reload failed; the registry in force is unchanged");
                        }
                    }
                }
            }
        }
    })
}
