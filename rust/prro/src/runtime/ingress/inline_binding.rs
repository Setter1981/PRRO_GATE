//! RS-3 A2.4 — the production write-path binding (`InlineWritePath`).
//!
//! Replaces [`UnimplementedWritePath`](super::seam::UnimplementedWritePath) at
//! the supervisor DI root once the A2.4 prerequisite gates pass (advance-at-SEND
//! / D5 gate + resolver / migration 027 / `m1_02` RED-pin green).  A thin,
//! FN-agnostic adapter: the handler hands it an inbox row; it resolves the
//! per-FN deps from the boot-built [`BindingsRegistry`] (DPS channel + signing
//! context), builds a fresh `fn_sign`, establishes the per-FN single-writer
//! lease ([`App::acquire_fn_gate`] — invariant #2, held OUTSIDE every write-tx
//! per invariant #1), and delegates to [`inline::run`].
//!
//! It owns NOTHING beyond the wiring: the inbox-terminalise obligation, the
//! lease CAS, and the fail-safe replay semantics all live in `inline::run`
//! (audited in the A2.4 Phase-1 arm-table). It adds WHERE two things run, both in
//! the detached task: the release of a refused request's still-`NEW` row
//! (PRRO_GATE-91d), for every refusal (`fiscalize_attached`), and after it the note
//! on a cash rounding of neither rule (PRRO_GATE-xdux, `note_rounding_off_table`).
use std::sync::Arc;

use async_trait::async_trait;
use sqlx::SqlitePool;
use tokio::sync::OwnedMutexGuard;

use crate::app::App;
use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::db::repositories::fiscal_documents::terminal_outcome_by_request_id;
use crate::db::repositories::ingress_inbox::InboxRow;
use crate::runtime::bindings::{
    BindingsRegistry, OperatorKeyLoader, RegistryHandle, SignerSelectError,
};
use crate::runtime::ingress::convert::cash_rounding_off_table;
use crate::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use crate::runtime::key_loader::build_fn_sign;
use crate::services::offline_sync::auto_entry::{AutoEntry, DpsReachability, TcpReachability};
use crate::services::time_budget::{Clock, SystemClock, TimeBudgetGate};
use crate::services::write_path::inline;
use crate::services::write_path::inline_map::codes;
use crate::services::write_path::shift_beside_closing::BesideClosingSwitch;

/// The inline write-path binding.  Holds an [`App`] (pools + per-FN gate) and
/// the boot-built [`BindingsRegistry`] (per-FN DPS + signing context); resolves
/// both by `row.fiscal_number` at `fiscalize` time.
///
/// T3 (RULING 3.6) — also holds the ONE injected [`Clock`]: prod is
/// [`SystemClock`]; tests inject a `FixedClock` via [`new_with_clock`] so the
/// document-derived time-budget admission gate advances deterministically. The
/// per-budget enforcement toggles are read from `app.config().offline`.
///
/// [`new_with_clock`]: InlineWritePath::new_with_clock
#[derive(Clone)]
pub struct InlineWritePath {
    app: App,
    registry: RegistryHandle,
    clock: Arc<dyn Clock>,
    /// An injected connection probe for the automatic offline entry (tests): the entry is
    /// then on regardless of config. `None` — production: the probe is made per request
    /// from the register's own tax-service address (`endpoint_probe`).
    reachability: Option<Arc<dyn DpsReachability>>,
    /// Opens a cashier's staged key when the switch to it falls due at his shift open
    /// (`cashier_keys::opener_key_at_shift_open`). Production: the service's own loader.
    key_loader: Arc<dyn OperatorKeyLoader>,
    /// TEMPORARY (design "a new shift during a long outage", slice 2; slice 6 removes it) — the
    /// switch of the test-only seam `write_path::shift_beside_closing`, handed to every
    /// request's policy. Closed; only a `test-support` build can open it
    /// ([`Self::with_shift_open_beside_closing`]).
    beside_closing: BesideClosingSwitch,
}

impl InlineWritePath {
    /// Production constructor — the system-UTC clock (RULING 3.6).
    pub fn new(app: App, registry: Arc<BindingsRegistry>) -> Self {
        Self::new_with_clock(app, registry, Arc::new(SystemClock))
    }

    /// Test/injection constructor — a caller-supplied [`Clock`] (a `FixedClock`
    /// in tests). All budgets + the admission gate read THIS clock (RULING 3.6).
    pub fn new_with_clock(
        app: App,
        registry: Arc<BindingsRegistry>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::new_live(app, RegistryHandle::fixed(registry), clock)
    }

    /// The binding over a registry that may be replaced while the service runs: every
    /// request takes the registry in force when it arrives and keeps it to its end.
    pub fn new_live(app: App, registry: RegistryHandle, clock: Arc<dyn Clock>) -> Self {
        Self {
            app,
            registry,
            clock,
            reachability: None,
            key_loader: Arc::new(crate::runtime::key_loader::JksOperatorKeyLoader),
            beside_closing: BesideClosingSwitch::default(),
        }
    }

    /// The same binding with the slice-2 seam OPEN: an offline shift open beside a shift closing
    /// in the offline drain is admitted (`write_path::shift_beside_closing`). `test-support`
    /// builds only.
    #[cfg(feature = "test-support")]
    pub fn with_shift_open_beside_closing(mut self) -> Self {
        self.beside_closing = BesideClosingSwitch::opened();
        self
    }

    /// The same binding with another key loader for the switch to a staged key (tests).
    pub fn with_key_loader(mut self, loader: Arc<dyn OperatorKeyLoader>) -> Self {
        self.key_loader = loader;
        self
    }

    /// The same binding with an injected connection probe (tests): the automatic offline
    /// entry is then on regardless of config, with config's attempts and timeout.
    pub fn with_reachability(mut self, reachability: Arc<dyn DpsReachability>) -> Self {
        self.reachability = Some(reachability);
        self
    }

    /// The connection probe of the automatic offline entry for one register, when config
    /// turns the entry on (`offline.auto_enter_on_unreachable`): a connection to the
    /// address THAT register talks to — a test register and a production one may talk to
    /// different servers. `None` — the automatic entry is off, or the address is not one
    /// a connection can be tried to.
    fn endpoint_probe(&self, registry: &BindingsRegistry, fn_id: &str) -> Option<TcpReachability> {
        let cfg = self.app.config();
        if !cfg.offline.auto_enter_on_unreachable {
            return None;
        }
        let endpoint = registry
            .endpoint_of(fn_id)
            .or(cfg.supervisor.dps.endpoint.as_deref())?;
        TcpReachability::for_endpoint(endpoint)
    }
}

/// RS-3 A2.4 finding-2 pin — the SINGLE production write-path construction site.
/// The supervisor DI root calls THIS (not an inline `Arc::new(...)`) so the
/// binding choice is behaviourally testable: `production_write_path(..).fiscalize`
/// must NEVER return `NotImplemented`.  A revert of the flip (back to
/// `UnimplementedWritePath`) here fails the DI pin
/// (`tests/a3_final_binding_flip.rs`).
pub fn production_write_path(app: App, registry: Arc<BindingsRegistry>) -> Arc<dyn WritePathEntry> {
    Arc::new(InlineWritePath::new(app, registry))
}

/// T3 (RULING 3.6) — the same production binding with an INJECTED [`Clock`].
/// Tests build this with a `FixedClock` so the document-derived time budgets
/// advance deterministically end-to-end through the real write path (the seam
/// RAGE W5 `Op::AdvanceClock` drives). Prod always uses [`production_write_path`]
/// (system UTC).
/// The production binding over a registry that may be replaced while the service runs
/// (see [`RegistryHandle`]) — what the supervisor builds.
pub fn production_write_path_live(app: App, registry: RegistryHandle) -> Arc<dyn WritePathEntry> {
    Arc::new(InlineWritePath::new_live(
        app,
        registry,
        Arc::new(SystemClock),
    ))
}

pub fn production_write_path_with_clock(
    app: App,
    registry: Arc<BindingsRegistry>,
    clock: Arc<dyn Clock>,
) -> Arc<dyn WritePathEntry> {
    Arc::new(InlineWritePath::new_with_clock(app, registry, clock))
}

#[async_trait]
impl WritePathEntry for InlineWritePath {
    /// The write path runs in a task DETACHED from the request that started it — from taking
    /// the register's lock through finalize ([`Self::fiscalize_attached`]). The request awaits
    /// its result and answers if the client is still there; a client that leaves mid-request
    /// (hyper then drops the request future) no longer cancels the write path halfway — e.g.
    /// inside the tax service's send, which used to leave the document `SENDING` under a
    /// `CALL_STARTED` reservation, the register `ONLINE` and every later sale refused until a
    /// restart. Nothing else changes: the same lock, the same inbox semantics (a retry with
    /// the same key while the task runs is answered by `resolve_replay` from the inbox and the
    /// ledger, never a second write), the same answers. Graceful shutdown waits for these
    /// tasks ([`App::write_path_tasks`]).
    ///
    /// The note on the receipt's cash rounding is written by the same task before it hands the
    /// outcome over (PRRO_GATE-xdux): it is on record when the request is answered, and neither a
    /// client that left nor a stop loses it.
    async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        let this = self.clone();
        let detached_row = row.clone();
        let task = self.app.write_path_tasks().spawn(async move {
            let outcome = this.fiscalize_attached(&detached_row).await;
            note_rounding_off_table(&detached_row, this.app.db()).await;
            outcome
        });
        match task.await {
            Ok(outcome) => outcome,
            // A panic in the write path surfaces exactly as it did when it ran in place.
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // Cancelled: only the runtime shutting down cancels a spawned task. The inbox row
            // stays as the write path left it; a retry is answered from it.
            Err(_) => Err(FiscalError::Internal {
                request_id: row.request_id,
                code: codes::DISPATCH_INTERNAL,
            }),
        }
    }
}

/// One INFO audit row `CASH_ROUNDING_OFF_TABLE` beside the document of a receipt whose stated
/// cash rounding is the one of neither of the National Bank's two rules
/// ([`cash_rounding_off_table`] over the row's converted payload): the receipt is issued as asked,
/// the difference is kept for whoever asks later. For a request recorded for the first time — the
/// only one the handler brings to the write path — and any document of it, whatever its state; no
/// document (the request was refused with nothing minted) — no row. A failed read or write is
/// logged and the note is dropped: the outcome is never touched. Pool reads and one insert, after
/// the register's lease is released.
async fn note_rounding_off_table(row: &InboxRow, main_pool: &SqlitePool) {
    let Some(note) = cash_rounding_off_table(&row.payload_json) else {
        return;
    };
    let document = match terminal_outcome_by_request_id(main_pool, &row.request_id).await {
        Ok(Some(document)) => document,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(read_err = %e, "cash rounding off the table: document not read");
            return;
        }
    };
    if let Err(ae) = audit_log::append(
        main_pool,
        "fiscal_document",
        &document.document_id,
        "CASH_ROUNDING_OFF_TABLE",
        Severity::Info,
        None,
        Some(&note.to_string()),
    )
    .await
    {
        tracing::warn!(
            document_id = %document.document_id,
            audit_err = %ae,
            "cash rounding off the table: audit append failed; the receipt is not affected"
        );
    }
}

impl InlineWritePath {
    /// The write path itself, run by [`WritePathEntry::fiscalize`] in a detached task — and the
    /// ONE place a refusal that created nothing frees the request's key
    /// ([`inline::release_refused_request`], PRRO_GATE-91d): every `Err` of the request, the
    /// binding's own before [`inline::run`] included, releases the inbox row if it is still `NEW`
    /// (guarded; a terminalised or leased row is kept), so the same request sent again is a first
    /// request. (A refusal "try again later" decided after the lease has already freed its key in
    /// its own transaction — `write_path::refused_key` — and finds nothing to do here.) Inside the
    /// detached task, so a client who hung up leaves no `NEW` row behind either. A cancelled task
    /// (the runtime shutting down) or a panic never gets here: the boot reaper keeps that case.
    /// The release runs under the register's write lease, taken FIRST and held across the whole
    /// request.
    async fn fiscalize_attached(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        // ONE registry for the whole request: the signer, the channel and the address all
        // come from the registry in force when the request arrived, even if another one is
        // published while it runs (or while it waits for the lease below).
        let registry = self.registry.current();
        // Establish the per-FN single-writer lease and hold it across the ENTIRE fiscalize
        // and the release of a refusal (invariant #2; the A4 forward contract on
        // `acquire_fn_gate`). The gate is a `tokio::sync::Mutex`, held OUTSIDE every
        // `with_immediate` write-tx (invariant #1). `inline::run` establishes the inbox lease
        // (NEW→PROCESSING) and owns the inbox-terminalise obligation + the fail-safe replay
        // semantics (audited in the A2.4 Phase-1 arm-table).
        let gate = self.app.acquire_fn_gate(&row.fiscal_number).await;
        let outcome = self.fiscalize_leased(row, &registry, &gate).await;
        if let Err(refusal) = &outcome {
            inline::release_refused_request(self.app.db(), row, refusal).await;
        }
        outcome
    }

    /// [`Self::fiscalize_attached`]'s request over `registry`, under the register's write
    /// lease `gate`.
    async fn fiscalize_leased(
        &self,
        row: &InboxRow,
        registry: &BindingsRegistry,
        gate: &OwnedMutexGuard<()>,
    ) -> Result<FiscalOutcome, FiscalError> {
        let fn_id = row.fiscal_number.as_str();
        // A register the tax service no longer holds may have neither a key nor a channel.
        if let Some(refused) =
            inline::refuse_on_a_deregistered_register(self.app.db(), row).await
        {
            return refused;
        }
        // Resolve the per-FN binding (DPS channel + signing context) from the
        // boot-built registry.  A registered RestHttp listener exists ONLY for
        // an FN present in the registry (`bind_rest_ingress` cross-checks
        // `fiscal_number_config`), so a miss here is a structural boot/registry
        // breach → 500 (defensive; unreachable on a healthy boot).
        let binding = registry.get(fn_id).ok_or(FiscalError::Internal {
            request_id: row.request_id,
            code: codes::MISSING_PROFILE_BINDING,
        })?;
        // A FRESH per-request `fn_sign` (stamps `signingTime = now()`), same as
        // the supervisor's reconcile / convergence passes build per tick.
        let fn_sign =
            build_fn_sign(&binding.sign_ctx.session, fn_id).map_err(|_| FiscalError::Internal {
                request_id: row.request_id,
                // A broken operator key/cert (the CMS build over the FN failed)
                // → a signing-setup breach, distinct from a missing binding.
                code: codes::SIGN_INTERNAL,
            })?;
        // T3 (RULING 3.3/3.6) — the time-budget policy: the injected clock +
        // the per-budget enforcement toggles from config. Read fresh per call so
        // a config hot-reload (future) takes effect without a rebind.
        // The emergency regime (owner's ruling 2026-12-16): the limits config lifts, so a
        // crossing of one is recorded once (`offline_regime::record_crossings`).
        let mut budget_gate = TimeBudgetGate::new(
            self.clock.as_ref(),
            self.app.config().offline.enforcement_toggles(),
        )
        .with_lifted_limits(self.app.config().offline.lifted_limits());
        budget_gate.beside_closing = self.beside_closing;
        let own_probe = self.endpoint_probe(registry, fn_id);
        let probe: Option<&dyn DpsReachability> = match self.reachability.as_deref() {
            Some(injected) => Some(injected),
            None => own_probe
                .as_ref()
                .map(|probe| probe as &dyn DpsReachability),
        };
        let budget_gate = match probe {
            Some(probe) => {
                let (attempts, timeout, pause) = self.app.config().offline.auto_enter_probe();
                budget_gate.with_auto_entry(AutoEntry {
                    probe,
                    attempts,
                    timeout,
                    pause,
                })
            }
            None => budget_gate,
        };
        // The register's keys, so a session BEGIN inside an open shift is signed with the
        // shift opener's key (E11 / E11b — `inline::begin_signer`).
        // The registers whose lost code-request answer is settled before an online document.
        // A client's request: refused "try again later" (503) with no document, it leaves no row,
        // so the same request sent again is carried out (`write_path::refused_key`).
        let budget_gate = budget_gate
            .with_register_keys(binding)
            .with_unsettled_codes(self.app.unsettled_codes())
            .with_try_again_key_freed();
        // Whose key signs this request (migration 022: several operators per register,
        // each with their own key). A cashier the register cannot sign for is refused
        // HERE, under the lease and before anything is acquired: nothing is minted, the
        // inbox row goes terminal with one audit row.
        let sign_ctx = match binding.signer_for(row.signed_by_cashier_id.as_deref()) {
            Ok(ctx) => ctx,
            Err(e) => {
                let (event_type, code) = match e {
                    SignerSelectError::CashierNotRegistered => (
                        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED",
                        codes::CASHIER_NOT_REGISTERED,
                    ),
                    SignerSelectError::CashierKeyUnavailable => (
                        "REQUEST_REFUSED_CASHIER_KEY_UNAVAILABLE",
                        codes::CASHIER_KEY_UNAVAILABLE,
                    ),
                };
                return inline::refuse_pre_acquire(self.app.db(), row, event_type, code).await;
            }
        };
        // A shift is opened only with the key of the opener's row in force in the database —
        // what a restart loads (`cashier_keys`): a key staged for him is switched to here
        // when due, and a key this registry still holds but the database no longer names
        // (renewed, or the cashier removed) is refused HERE, under the lease and before
        // anything is minted or signed. Other documents are untouched: inside a shift the
        // opener's key in force signs to its end.
        if row.operation_type == "SHIFT_OPEN" {
            if let Some(cashier) = row.signed_by_cashier_id.as_deref() {
                use crate::cashier_keys::{opener_key_at_shift_open, OpenerKey};
                let refusal = match opener_key_at_shift_open(
                    &self.app,
                    self.key_loader.as_ref(),
                    binding,
                    fn_id,
                    cashier,
                    chrono::Utc::now(),
                )
                .await
                {
                    OpenerKey::Current => None,
                    OpenerKey::Changing => Some((
                        "REQUEST_REFUSED_CASHIER_KEY_CHANGING",
                        codes::CASHIER_KEY_CHANGING,
                    )),
                    OpenerKey::NotRegistered => Some((
                        "REQUEST_REFUSED_CASHIER_NOT_REGISTERED",
                        codes::CASHIER_NOT_REGISTERED,
                    )),
                };
                if let Some((event_type, code)) = refusal {
                    return inline::refuse_pre_acquire(self.app.db(), row, event_type, code).await;
                }
            }
        }
        inline::run(
            self.app.db(),
            self.app.db_secure(),
            binding.dps.as_ref(),
            sign_ctx,
            &fn_sign,
            gate,
            row,
            budget_gate,
        )
        .await
    }
}
