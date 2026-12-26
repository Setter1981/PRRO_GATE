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
//! * a register that did not exist when the service started (a LATE register) is brought
//!   up — given the boot work a register gets at start — only when it is FRESH (no node
//!   state, document, shift or delivery reservation), its kind matches the address it would
//!   talk to, the channel to that address is open, its cashier's key loads and its payment
//!   slots pass the preflight ([`classify_late`], [`reload_and_publish_with_known`]);
//!   otherwise it is left out, with an audit row saying why.
//!
//! **Its listener.** A register brought up while the service runs is served by the
//! listener the config file names for it, if there is one: the watch loop makes that
//! listener serve it right AFTER the registry with its binding is published
//! ([`spawn_watch_loop_with_listeners`]). The loop knows nothing of ingress: what makes a
//! listener serve is handed to it by the supervisor ([`WaitingListeners`], and
//! [`PageListeners`] for the listeners made on the settings page, looked at every tick).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::app::App;
use crate::db::models::enums::{FiscalMode, Severity};
use crate::db::repositories::{audit_log, fiscal_number_config, operators};
use crate::runtime::bindings::{
    BindingsRegistry, OperatorBindings, OperatorKeyLoader, RegistryHandle, RegistryPublisher,
};
use crate::runtime::page_listeners::PageListeners;
use crate::services::offline_sync::auto_entry::{DpsReachability, TcpReachability};
use crate::services::offline_sync::auto_replenish;
use crate::services::reconciliation::RuntimeView;
use crate::transports::dps::channel::DpsChannel;

/// How often the fingerprint is looked at.
pub const WATCH_EVERY: Duration = Duration::from_secs(5);

/// A cashier's staged key that could not be loaded is tried again after this long.
pub const RETRY_FAILED_SWITCH_AFTER: Duration = Duration::from_secs(60);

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

/// What may be done with a LATE register — one that appeared after the service started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LateRegister {
    /// It already has a history here (a node state, a document, a shift or a delivery
    /// reservation): only a full start does the boot work such a register needs.
    HasHistory,
    /// The register and the address it would talk to are not of one kind (the text says
    /// how) — e.g. a production register on a gateway whose main address is a test one.
    WrongKindOfAddress(String),
    /// It needs a channel to the test address it names; channels are opened at start only.
    NeedsTestChannel(String),
    /// It may be brought up — on the test channel when `on_test_channel`, else on the main.
    Candidate { on_test_channel: bool },
}

/// Decide for one late register, checking in this order and stopping at the first that
/// applies: its history, the kind of its address (`environment_guard::route`), the channel
/// it needs. `test_channel` is the test address the service HAS a channel for, if any.
/// No database and no network: `has_history` is read by the caller.
pub fn classify_late(
    fiscal_number: &str,
    mode: FiscalMode,
    has_history: bool,
    endpoint: &str,
    test_channel: Option<&str>,
) -> LateRegister {
    if has_history {
        return LateRegister::HasHistory;
    }
    let routing = match super::environment_guard::route(
        std::iter::once((fiscal_number.to_string(), mode)),
        endpoint,
        test_channel,
    ) {
        Ok(routing) => routing,
        Err(mismatch) => return LateRegister::WrongKindOfAddress(mismatch.to_string()),
    };
    match routing.test_route {
        None => LateRegister::Candidate {
            on_test_channel: false,
        },
        Some((address, _)) if test_channel.map(str::trim) == Some(address.as_str()) => {
            LateRegister::Candidate {
                on_test_channel: true,
            }
        }
        Some((address, _)) => LateRegister::NeedsTestChannel(address),
    }
}

/// Has the register a history here — a node state, a document, a shift or a delivery
/// reservation? Read-only, one statement.
async fn has_history(app: &App, fiscal_number: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM node_state WHERE fiscal_number = ?) \
             OR EXISTS (SELECT 1 FROM fiscal_documents WHERE fiscal_number = ?) \
             OR EXISTS (SELECT 1 FROM shifts WHERE fiscal_number = ?) \
             OR EXISTS (SELECT 1 FROM delivery_reservation WHERE fiscal_number = ?)",
    )
    .bind(fiscal_number)
    .bind(fiscal_number)
    .bind(fiscal_number)
    .bind(fiscal_number)
    .fetch_one(app.db())
    .await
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
    /// Registers left out because they appeared after the service started and could not be
    /// brought up (the audit row says why).
    pub left_out: Vec<String>,
    /// Registers that appeared after the service started and were brought up by this reload.
    pub brought_up: Vec<String>,
    /// Registers left out (also in [`left_out`](Self::left_out)) for a reason that can clear
    /// without anything the fingerprint covers changing — their payment slots failed the
    /// preflight. The watch loop looks again at its next tick while this is not empty.
    pub not_ready: Vec<String>,
}

/// What makes the listener of one register serve it. Called once, by the watch loop, after
/// the register has been brought up and the registry with its binding published. Made by
/// the supervisor, which owns the listeners (`runtime::supervisor`).
pub type ActivateListener = Box<dyn FnOnce() + Send>;

/// The listeners bound for registers that are not served yet, by fiscal number.
pub type WaitingListeners = HashMap<String, ActivateListener>;

/// The late-register audit rows the previous reload of one watch loop wrote or would have
/// written. A row that would say again exactly what it said then — the same register, event
/// and detail — is not written again; a row the previous reload did not have is.
#[derive(Default)]
struct LastNotes(HashSet<(String, &'static str, String)>);

/// One audit row about a register's place in the running service. Best effort.
pub(super) async fn note(
    app: &App,
    fiscal_number: &str,
    event: &str,
    severity: Severity,
    detail: &str,
) {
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
/// publish the result. The registers known to the service are `reloader.known_at_start`:
/// for ONE reload. A caller that reloads repeatedly must keep the known set across reloads
/// with [`reload_and_publish_with_known`] — here a register brought up by an earlier call
/// would be a late register with a history again.
pub async fn reload_and_publish(
    app: &App,
    reloader: &Reloader,
    live: &RegistryHandle,
    publisher: &RegistryPublisher,
) -> anyhow::Result<Reloaded> {
    let mut known = reloader.known_at_start.clone();
    reload_and_publish_with_known(app, reloader, live, publisher, &mut known).await
}

/// [`reload_and_publish`] over the set of registers the service knows it serves, `known`,
/// owned by the caller: a register brought up here is added to it, so its boot work is
/// never repeated.
///
/// A LATE register (in `fiscal_number_config`, not in `known`) goes through, in order:
/// [`classify_late`] (history → address kind → channel), the registry built with the test
/// candidates on the test channel, then — only if it has a binding there — the D1 preflight,
/// its fresh `fn_sign`, and [`App::bring_up_fn`]. A candidate without a binding is not
/// ready: nothing is written and no audit row; it is looked at again at the next reload.
pub async fn reload_and_publish_with_known(
    app: &App,
    reloader: &Reloader,
    live: &RegistryHandle,
    publisher: &RegistryPublisher,
    known: &mut HashSet<String>,
) -> anyhow::Result<Reloaded> {
    // No memory of an earlier reload: every audit row is written.
    reload_noting(
        app,
        reloader,
        live,
        publisher,
        known,
        &mut LastNotes::default(),
    )
    .await
}

/// [`reload_and_publish_with_known`], writing a late-register audit row only when `last`
/// does not hold the same row from the previous reload.
async fn reload_noting(
    app: &App,
    reloader: &Reloader,
    live: &RegistryHandle,
    publisher: &RegistryPublisher,
    known: &mut HashSet<String>,
    last: &mut LastNotes,
) -> anyhow::Result<Reloaded> {
    let mut out = Reloaded::default();
    // Audit rows about late registers, written after the publish like every other.
    let mut late_notes: Vec<(String, &'static str, Severity, String)> = Vec::new();
    // Late registers whose fate is decided here, before `judge`.
    let mut decided: HashSet<String> = HashSet::new();

    // (a) + (b) — the late registers, classified before anything is built.
    let test_channel = reloader
        .test_route
        .as_ref()
        .map(|(address, _, _)| address.as_str());
    let mut registers = fiscal_number_config::list_all(app.db()).await?;
    registers.sort_by(|a, b| a.fiscal_number.cmp(&b.fiscal_number));
    let mut candidates = Vec::new();
    let mut on_test_channel = Vec::new();
    for register in registers {
        let fiscal_number = register.fiscal_number.clone();
        if known.contains(&fiscal_number) {
            continue;
        }
        let history = has_history(app, &fiscal_number).await?;
        match classify_late(
            &fiscal_number,
            register.fiscal_mode,
            history,
            &reloader.endpoint,
            test_channel,
        ) {
            LateRegister::HasHistory => late_notes.push((
                fiscal_number.clone(),
                "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART",
                Severity::Warning,
                "the register was added after the service started and already has a history \
                 here (a node state, a document, a shift or a delivery reservation); it is \
                 served after a restart"
                    .to_string(),
            )),
            LateRegister::WrongKindOfAddress(error) => late_notes.push((
                fiscal_number.clone(),
                "HOT_ADD_ENVIRONMENT_MISMATCH",
                Severity::Critical,
                format!("the register is not brought up: {error}"),
            )),
            LateRegister::NeedsTestChannel(address) => late_notes.push((
                fiscal_number.clone(),
                "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART",
                Severity::Warning,
                format!(
                    "the register is a TEST register and needs a channel to the test address \
                     {address}; that channel is opened at start; it is served after a restart"
                ),
            )),
            LateRegister::Candidate {
                on_test_channel: test,
            } => {
                if test {
                    on_test_channel.push(fiscal_number.clone());
                }
                candidates.push(register);
                continue;
            }
        }
        out.left_out.push(fiscal_number.clone());
        decided.insert(fiscal_number);
    }

    // (c) Built to the side; the channels are the ones the service already has. A late TEST
    // candidate is put on the test channel here — never bound to the main one, not even in
    // this registry, which (e) below talks to the tax service through.
    let test_route = reloader
        .test_route
        .clone()
        .map(|(address, mut registers, channel)| {
            registers.extend(on_test_channel.iter().cloned());
            (address, registers, channel)
        });
    let built = super::supervisor::build_routed_registry(
        app,
        &reloader.endpoint,
        Arc::clone(&reloader.dps),
        test_route,
        reloader.loader.as_ref(),
    )
    .await?;

    // (d) + (e) — bring the candidates up, each through its own binding in `built`.
    for register in &candidates {
        let fiscal_number = &register.fiscal_number;
        // (d) Not ready yet (no cashier, or the primary's key did not load): nothing is
        // written; looked at again when the fingerprint moves.
        let Some(binding) = built.get(fiscal_number) else {
            continue;
        };
        let mut leave_out = |event: &'static str, detail: String| {
            late_notes.push((fiscal_number.clone(), event, Severity::Critical, detail));
            out.left_out.push(fiscal_number.clone());
            decided.insert(fiscal_number.clone());
        };
        // (e1) The read-only check the service makes before it serves a register — BEFORE
        // the boot work, so a failure touches nothing.
        if let Err(error) =
            super::ingress::preflight::preflight_d1_slots(app.db_secure(), fiscal_number).await
        {
            leave_out(
                "HOT_ADD_PREFLIGHT_FAILED",
                format!("the register is not brought up: {error}"),
            );
            // Payment slots are not in the fingerprint: looked at again at the next tick.
            out.not_ready.push(fiscal_number.clone());
            continue;
        }
        // (e2) The boot work, through this register's own binding and a fresh `fn_sign`,
        // the way the boot's resolver builds them.
        let fn_sign =
            match super::key_loader::build_fn_sign(&binding.sign_ctx.session, fiscal_number) {
                Ok(fn_sign) => fn_sign,
                Err(error) => {
                    leave_out(
                        "HOT_ADD_BOOT_WORK_FAILED",
                        format!(
                            "the register is not brought up: its identity for the tax service \
                         could not be signed: {error:?}"
                        ),
                    );
                    continue;
                }
            };
        let view = RuntimeView {
            dps: binding.dps.as_ref(),
            signing_ctx: &binding.sign_ctx,
            fn_sign: &fn_sign,
        };
        match app.bring_up_fn(register, view).await {
            Ok(summary) => {
                tracing::info!(target: "prro::runtime::registry_reload", fiscal_number = %fiscal_number, ?summary, "registry reload: late register brought up");
                // (e3) Known from now on: its boot work is never repeated.
                known.insert(fiscal_number.clone());
                decided.insert(fiscal_number.clone());
                out.brought_up.push(fiscal_number.clone());
            }
            Err(error) => leave_out(
                "HOT_ADD_BOOT_WORK_FAILED",
                format!("the register is not brought up: its boot work failed: {error}"),
            ),
        }
    }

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

    let mut keep = Vec::new();
    for fiscal_number in &changed {
        // A late register's fate was decided above: brought up (its new binding is
        // published, as `TakeNew`) or left out (already in `out.left_out`).
        if decided.contains(fiscal_number) {
            continue;
        }
        // The register's shift is closed: the same guard as the cashier's key switch
        // (`cashier_keys::register_shift_open`) — the projection AND every row not closed, a
        // DETACHED shift (closed offline, not yet delivered) included. A register without a node
        // state and without shift rows has no shift.
        let shift_closed =
            !crate::cashier_keys::register_shift_open(app.db(), fiscal_number).await?;
        let verdict = judge(
            signers(&current, fiscal_number).as_ref(),
            signers(&built, fiscal_number).as_ref(),
            shift_closed,
            known.contains(fiscal_number),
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
            Some(Verdict::LeaveOut) => {
                out.left_out.push(fiscal_number.clone());
                late_notes.push((
                    fiscal_number.clone(),
                    "REGISTRY_RELOAD_REGISTER_NEEDS_RESTART",
                    Severity::Warning,
                    "the register was added after the service started; it is served after a \
                     restart"
                        .to_string(),
                ));
            }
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
    let mut said = HashSet::new();
    for (fiscal_number, event, severity, detail) in late_notes {
        let row = (fiscal_number, event, detail);
        if !last.0.contains(&row) {
            note(app, &row.0, event, severity, &row.2).await;
        }
        said.insert(row);
    }
    last.0 = said;
    for fiscal_number in &out.brought_up {
        note(
            app,
            fiscal_number,
            "REGISTRY_REGISTER_BROUGHT_UP",
            Severity::Info,
            "the register was added after the service started and was brought up without a \
             restart",
        )
        .await;
    }
    Ok(out)
}

/// Is the shift of any of `registers` closed now? The guard of [`reload_noting`]
/// (`cashier_keys::register_shift_open`); a read that fails counts as not closed.
async fn any_closed(app: &App, registers: &[String]) -> bool {
    for fiscal_number in registers {
        if let Ok(open) = crate::cashier_keys::register_shift_open(app.db(), fiscal_number).await {
            if !open {
                return true;
            }
        }
    }
    false
}

/// The rule of [`Listeners::after_publish`]: take out of `waiting` — so each is made to
/// serve once — the listeners whose register is known to the loop AND has a binding in the
/// registry in force (`is_bound`), in fiscal-number order. Every other one stays parked.
fn take_ready(
    waiting: &mut WaitingListeners,
    known: &HashSet<String>,
    is_bound: impl Fn(&str) -> bool,
) -> Vec<(String, ActivateListener)> {
    let mut ready: Vec<String> = waiting
        .keys()
        .filter(|fiscal_number| known.contains(*fiscal_number) && is_bound(fiscal_number))
        .cloned()
        .collect();
    ready.sort();
    ready
        .into_iter()
        .filter_map(|fiscal_number| {
            waiting
                .remove(&fiscal_number)
                .map(|activate| (fiscal_number, activate))
        })
        .collect()
}

/// The listeners the watch loop makes serve, and what it has said about listeners.
struct Listeners {
    /// Not serving yet, by register.
    waiting: WaitingListeners,
    /// Every register the config file names a listener for and that was not served at
    /// start (the keys `waiting` started with).
    named: HashSet<String>,
    /// Registers `REGISTER_HAS_NO_LISTENER` was written for: once each.
    reported: HashSet<String>,
    /// The listeners made on the settings page, when the supervisor serves them.
    page: Option<PageListeners>,
}

impl Listeners {
    /// After a successful reload-and-publish — so the first request already finds the
    /// binding. By state, not by what this reload brought up: a register brought up by a
    /// reload that failed after it is published by a later one, and served then.
    async fn after_publish(
        &mut self,
        app: &App,
        in_force: &BindingsRegistry,
        known: &HashSet<String>,
        known_at_start: &HashSet<String>,
    ) {
        let ready = take_ready(&mut self.waiting, known, |fiscal_number| {
            in_force.get(fiscal_number).is_some()
        });
        for (fiscal_number, activate) in ready {
            activate();
            note(
                app,
                &fiscal_number,
                "LISTENER_ACTIVATED",
                Severity::Info,
                "the register's listener serves it from now on, without a restart",
            )
            .await;
        }
        if let Some(page) = &self.page {
            page.sync(known).await;
        }
        let page_made = |f: &str| self.page.as_ref().is_some_and(|page| page.has(f));
        let mut unheard: Vec<String> = known
            .iter()
            .filter(|fiscal_number| {
                !known_at_start.contains(*fiscal_number)
                    && !page_made(fiscal_number)
                    && !self.named.contains(*fiscal_number)
                    && !self.reported.contains(*fiscal_number)
                    && in_force.get(fiscal_number).is_some()
            })
            .cloned()
            .collect();
        unheard.sort();
        for fiscal_number in unheard {
            note(
                app,
                &fiscal_number,
                "REGISTER_HAS_NO_LISTENER",
                Severity::Warning,
                "the register was brought up while the service runs, but it has no listener: \
                 make one on the register's settings page (or `prro admin set-listener`) and \
                 the running service serves it, without a restart",
            )
            .await;
            self.reported.insert(fiscal_number);
        }
    }
}

/// The watch loop. Returns `Ok(())` only, on shutdown: every error inside a tick is
/// logged and the tick is tried again — a reload that fails must not take the service
/// down with it. It makes no listener serve and says nothing about listeners: see
/// [`spawn_watch_loop_with_listeners`].
pub fn spawn_watch_loop(
    app: App,
    reloader: Reloader,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    watch_loop(app, reloader, live, publisher, None, shutdown_rx)
}

/// [`spawn_watch_loop`] that also makes the listeners in `waiting` serve: after every
/// successful reload-and-publish, each one whose register is now known to the loop AND has
/// a binding in the registry in force is activated, once, with a `LISTENER_ACTIVATED` audit
/// row. A register brought up while the service runs that has no listener here, and had
/// none at start, gets one `REGISTER_HAS_NO_LISTENER` row for the life of the loop. `page` — the
/// listeners made on the settings page: compared with their table at every tick, whether or not
/// anything else changed (a setting beside the service, a port that was busy).
pub fn spawn_watch_loop_with_listeners(
    app: App,
    reloader: Reloader,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    waiting: WaitingListeners,
    page: Option<PageListeners>,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    let listeners = Listeners {
        named: waiting.keys().cloned().collect(),
        waiting,
        reported: HashSet::new(),
        page,
    };
    watch_loop(app, reloader, live, publisher, Some(listeners), shutdown_rx)
}

fn watch_loop(
    app: App,
    reloader: Reloader,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    mut listeners: Option<Listeners>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reloader.every);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // What the registry in force was built from.
        let mut applied = reloader.built_from.clone();
        let mut deferred: Vec<String> = Vec::new();
        // Registers whose readiness may change with nothing in the fingerprint moving.
        let mut not_ready: Vec<String> = Vec::new();
        // So a register that is retried every tick is not written about every tick.
        let mut last_notes = LastNotes::default();
        // The registers the service serves: those of the start, and every one brought up
        // since — so a register's boot work is done once.
        let mut known = reloader.known_at_start.clone();
        // When each staged key was last tried, so one that does not load is not re-read
        // every tick.
        let mut switch_tried = HashMap::new();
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
                    if let Some(page) = listeners.as_ref().and_then(|l| l.page.as_ref()) {
                        page.sync(&known).await;
                    }
                    // A cashier's staged key whose switch is due (his own shift closed) is
                    // switched to in the database first, each under its register's lease
                    // (`cashier_keys`); the fingerprint below then sees the change and this
                    // same tick re-reads the cashiers.
                    crate::cashier_keys::switch_all_due(
                        &app,
                        reloader.loader.as_ref(),
                        &mut switch_tried,
                        RETRY_FAILED_SWITCH_AFTER,
                    )
                    .await;
                    let now = match fingerprint(&app).await {
                        Ok(now) => now,
                        Err(error) => {
                            tracing::warn!(target: "prro::runtime::registry_reload", %error, "registry watch: could not read the settings");
                            continue;
                        }
                    };
                    let due = applied.as_ref() != Some(&now)
                        || !not_ready.is_empty()
                        || any_closed(&app, &deferred).await;
                    if !due {
                        continue;
                    }
                    match reload_noting(&app, &reloader, &live, &publisher, &mut known, &mut last_notes).await {
                        Ok(done) => {
                            tracing::info!(target: "prro::runtime::registry_reload", ?done, "registry watch: reloaded");
                            // The registry is published: a listener made to serve now finds
                            // its register's binding at its first request. Before the roles
                            // refresh below, which talks to the tax service: an unreachable
                            // one must not hold a listener back.
                            if let Some(listeners) = listeners.as_mut() {
                                listeners
                                    .after_publish(&app, &live.current(), &known, &reloader.known_at_start)
                                    .await;
                            }
                            // The cashiers' roles of the registers that changed or were
                            // brought up, at once rather than at the next half-hourly refresh.
                            let refresh: Vec<String> =
                                done.taken.iter().chain(&done.brought_up).cloned().collect();
                            if !refresh.is_empty() {
                                super::cashier_roles_refresh::refresh_all(
                                    app.db(),
                                    &live.current(),
                                    &refresh,
                                    &shutdown_rx,
                                )
                                .await;
                            }
                            // Once per register: `known` keeps it from being brought up again.
                            ask_codes_for_added(&app, &live.current(), &done.brought_up, &shutdown_rx)
                                .await;
                            applied = Some(now);
                            deferred = done.deferred;
                            not_ready = done.not_ready;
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

/// The one request for offline codes of each register just brought up
/// (`auto_replenish::ask_once_after_added`). No lease is held here; nothing is propagated — what
/// happened is in the audit log. A register not asked for before a shutdown is not asked for.
async fn ask_codes_for_added(
    app: &App,
    registry: &BindingsRegistry,
    brought_up: &[String],
    shutdown: &watch::Receiver<bool>,
) {
    let settings = app.config().offline.auto_replenish();
    for fiscal_number in brought_up {
        if *shutdown.borrow() {
            return;
        }
        let Some(binding) = registry.get(fiscal_number) else {
            continue;
        };
        let own = registry
            .endpoint_of(fiscal_number)
            .and_then(TcpReachability::for_endpoint);
        let outcome = auto_replenish::ask_once_after_added(
            app,
            binding.dps.as_ref(),
            &binding.sign_ctx,
            own.as_ref().map(|probe| probe as &dyn DpsReachability),
            &settings,
            fiscal_number,
        )
        .await;
        tracing::info!(target: "prro::runtime::registry_reload", fiscal_number, ?outcome, "offline codes: the one request for a register just added");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    const LATE_FN: &str = "4000000003";

    /// A listener known to the loop but without a binding in the registry in force — a
    /// register brought up by a reload that then failed before its publish — is not made to
    /// serve: it stays parked until a later publish has its binding.
    #[test]
    fn a_known_register_without_a_binding_in_force_stays_parked() {
        let served = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&served);
        let mut waiting: WaitingListeners = HashMap::new();
        waiting.insert(
            LATE_FN.to_string(),
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        );
        let known: HashSet<String> = [LATE_FN.to_string()].into_iter().collect();

        // Known, no binding in force.
        let ready = take_ready(&mut waiting, &known, |_| false);
        assert!(ready.is_empty(), "not activated without a binding in force");
        assert!(waiting.contains_key(LATE_FN), "it stays parked");
        // Bound, but not known to the loop.
        let ready = take_ready(&mut waiting, &HashSet::new(), |_| true);
        assert!(ready.is_empty(), "not activated before it is brought up");
        assert!(waiting.contains_key(LATE_FN), "it stays parked");
        assert!(!served.load(Ordering::SeqCst));

        // Known and bound: taken, once.
        let ready = take_ready(&mut waiting, &known, |fiscal_number| {
            fiscal_number == LATE_FN
        });
        assert_eq!(ready.len(), 1);
        assert!(waiting.is_empty(), "taken out: made to serve once");
        for (fiscal_number, activate) in ready {
            assert_eq!(fiscal_number, LATE_FN);
            activate();
        }
        assert!(served.load(Ordering::SeqCst), "activated");
    }
}
