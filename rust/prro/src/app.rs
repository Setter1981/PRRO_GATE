//! Composition root.  M1 wires DB pool + config; M2+ adds crypto,
//! transports, services.
//!
//! IMPORTANT (per bd-issue PRRO_GATE-ah8): `App::boot` MUST NOT blindly
//! call `node_state::upsert_initial(fn, Online, Closed, 1)` for every
//! configured FN.  Doing so would overwrite a `shift_state = Opened`
//! left by a crashed in-flight shift and mask the recovery requirement.
//! M1's boot only opens the pool + applies migrations; bootstrap of
//! `node_state` rows is deferred to a later task with explicit
//! reconciliation against `shifts` / `fiscal_documents`.
//!
//! W9 (per `docs/superpowers/specs/2026-05-10-m3a-w9-boot-reconciliation-design.md`)
//! extends boot to a fail-closed pre-flight pipeline:
//!   1. parent dir create (existing M1).
//!   2. singleton lock acquire (W9 — moved here from main.rs's per-command
//!      caller to consolidate boot pipeline; lifetime = App lifetime).
//!   3. pool open + migrations (existing M1 via `db::open_pool`).
//!   4. `PRAGMA quick_check(1)` integrity probe — fail-closed on any
//!      non-"ok" result with ZERO writes to any table (per W0-3 §4.2
//!      step 3; writing into a corrupt DB compounds corruption).
//!
//! The `App::reconcile_pending` method (per-FN decision tree per W0-3
//! §4) is stubbed in W9.1; W9.2 + W9.3 land helpers + dispatch.

use crate::config::AppConfig;
use crate::runtime::singleton::PidLock;
use crate::services::reconciliation::boot_phase::ReconciliationSummary;
use sqlx::SqlitePool;
use std::sync::Arc;

/// Typed boot failure surface.
///
/// Variants map to BSD sysexits via [`BootError::exit_code`] for the
/// `prro` binary to surface specific operator-actionable exit codes
/// (per W9 freeze §5.5).
///
/// `sqlx::Error` is intentionally not `Clone`/`PartialEq`; tests use
/// `match` patterns to assert variant shape (per freeze §10.2 LOW 1
/// fix).
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("DB integrity check failed: {reason}")]
    IntegrityCheckFailed { reason: String },

    /// M3b W7b update (2026-05-16): post-merge, only `GoingOnline`
    /// mode triggers this fail-fast at boot.  `Offline` /
    /// `GoingOffline` modes no longer abort boot — boot reconciliation
    /// processes their docs through the W7b post-sign dispatcher
    /// (`services::write_path::dispatch::dispatch_post_sign`).  This
    /// variant name is preserved for ABI continuity but the
    /// operator-facing message reflects the new semantic.
    #[error(
        "FN {fiscal_number} is in GOING_ONLINE mode — W9 backlog drain owns this FN's reconciliation; \
         re-run boot once the drain has completed and node_state.mode is Online or Offline again"
    )]
    OfflineModeRefusal { fiscal_number: String },

    #[error("database error during boot: {0}")]
    Database(#[from] sqlx::Error),

    /// Config file IO failure (W9.1 review LOW 3 fix — symmetric
    /// sysexits mapping so missing config and corrupt DB give
    /// distinct operator-actionable exit codes).
    #[error("config file read failed: {0}")]
    ConfigRead(#[from] std::io::Error),

    /// Config file parse failure (W9.1 review LOW 3 fix).  Stored
    /// as String because `AppConfig::from_toml` returns
    /// `anyhow::Result` and `anyhow::Error` is not `Error + Send +
    /// Sync` in the thiserror derive context without explicit
    /// shimming.
    #[error("config file parse failed: {0}")]
    ConfigParse(String),

    /// W9.4 cycle-2 MED-B fix: preserves per-FN attribution + source
    /// error context when a `run_boot_reconciliation` call surfaces
    /// a non-sqlx anyhow chain (e.g. terminal-state contract bail,
    /// audit insert failure inside `with_immediate`).  Earlier code
    /// stringified through `BootError::Internal`, losing the
    /// `fiscal_number` tag operators need for triage.
    #[error("reconcile_pending({fiscal_number}): {source}")]
    ReconciliationFailed {
        fiscal_number: String,
        #[source]
        source: anyhow::Error,
    },

    #[error("internal boot error: {0}")]
    Internal(String),
}

impl BootError {
    /// BSD sysexits-compatible exit code (per freeze §5.5 + W9.1
    /// review LOW 3 fix adding config-error variants).
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::IntegrityCheckFailed { .. } => 65, // EX_DATAERR
            Self::OfflineModeRefusal { .. } => 78,   // EX_CONFIG
            Self::Database(_) => 71,                 // EX_OSERR
            Self::ConfigRead(_) => 66,               // EX_NOINPUT
            Self::ConfigParse(_) => 65,              // EX_DATAERR (config IS data)
            Self::ReconciliationFailed { .. } => 70, // EX_SOFTWARE — per-FN internal
            Self::Internal(_) => 70,                 // EX_SOFTWARE
        }
    }
}

/// **M3b W12 Post-Closure Hardening Phase 4 / REC-2 (2026-05-24)** —
/// outcome of [`App::drain_offline_backlog_scheduled`].  Caller (M3+
/// runtime ticker / supervisor) pattern-matches:
///   - [`Self::Ran`] — drain executed; inner `DrainSummary` carries
///     full per-doc state (advanced / held / failures).  Caller
///     logs / aggregates per existing pattern.  (Also a register that is
///     not `GOING_ONLINE`: `DrainSummary::not_going_online`.)
///   - [`Self::SkippedBackoff`] — drain skipped due to per-FN backoff
///     window not yet elapsed.  `next_eligible` is the earliest
///     `Instant` at which the next tick на цій FN is eligible to
///     fire — caller may use для sleep scheduling.
#[derive(Debug)]
pub enum ScheduledDrainOutcome {
    Ran(crate::services::offline_sync::backlog_drain::DrainSummary),
    SkippedBackoff { next_eligible: std::time::Instant },
}

/// Application root.
///
/// **Singleton-lock lifetime semantics (W9.1 review NIT 2):**
/// `App` is `Clone`; all clones share the same `Arc<Inner>`, which
/// owns the `PidLock`.  The OS advisory lock is released only when
/// the LAST `App` clone drops (`Arc` refcount → 0).  Long-lived
/// clones held in disconnected threads will keep the lock past the
/// intended scope.  Conventionally, `App` is constructed once in
/// `main.rs::boot_or_exit` and passed by reference / cloned only
/// into short-lived task scopes that drop at shutdown.
#[derive(Clone)]
pub struct App {
    inner: Arc<Inner>,
}

struct Inner {
    config: AppConfig,
    db: SqlitePool,
    /// W2 / HIGH-AUDIT-01 — secure pool holding the `operators` table
    /// (cashier EDS-key registry).  Lives in `var/secure.db` per
    /// `DatabaseCfg.secure_db_path`; opened with `chmod 0o600` and
    /// physically isolated from `db` per the external audit finding.
    ///
    /// W2 PR-B: pool is opened at boot so the secure file is created
    /// + migrated alongside the main DB; the consumer that turns
    ///   `operators` rows into a `BindingsRegistry` lives in W7
    ///   (supervisor wiring).  No production code path reads from
    ///   `db_secure` in this PR; the field exists so the admin CLI
    ///   (`add-operator`) and W7 can share the same pool handle the
    ///   boot owner already locked + migrated.
    db_secure: SqlitePool,
    /// Singleton process lock — held for App lifetime.  Dropped on App
    /// drop, releasing the OS advisory lock.  Per freeze NIT 1 fix:
    /// field has no underscore prefix because it IS load-bearing via
    /// RAII (the field's Drop is the unlock mechanism).  Suppress
    /// dead_code lint because the field is never read directly.
    #[allow(dead_code)]
    singleton: PidLock,
    /// M3a hardening pass 2 — structural enforcement of ADR-M3-A10
    /// (`docs/superpowers/specs/2026-05-12-adr-m3-a10-global-single-writer.md`).
    /// The ADR mandates "runtime enforces global-single-writer" + "one
    /// tokio worker"; prior to this field the invariant was convention-
    /// only.  `App: Clone` allows multiple handles, and
    /// `reconcile_pending_with` is `pub`, so two parallel calls could
    /// each CAS Signed → Sending + fire `send_chk` between the 4-pre
    /// and 4-b envelopes.  The mutex serialises every boot-recovery
    /// dispatcher call so the per-row CAS + `BEGIN IMMEDIATE` envelope
    /// guarantees compose with a top-level App-scoped serialisation.
    ///
    /// `tokio::sync::Mutex` (not `std::sync::Mutex`) because the
    /// critical section spans `.await` points across many short
    /// per-FN envelopes — holding a `std::sync::Mutex` across `.await`
    /// would block the runtime under contention.  Mutex held for the
    /// duration of one `reconcile_pending_inner` call; concurrent
    /// callers serialise without panicking.
    reconcile_mutex: tokio::sync::Mutex<()>,
    /// **M3b W12 Post-Closure Hardening Phase 4 / REC-2 (2026-05-24)** —
    /// per-FN exponential backoff state.  Keyed by `fiscal_number`;
    /// entry created on first Hold outcome via
    /// [`drain_offline_backlog_scheduled`] post-drain update.  Reset
    /// to fresh on any non-Hold outcome.
    ///
    /// In-memory only — backoff resets on App restart (pragmatic
    /// design: if process restarted, ticker dispatch starts fresh).
    /// Persistent counter for Tier-1/2 escalation lives on
    /// `fiscal_documents.consecutive_holds` (DDL 018, REC-1) —
    /// THIS backoff is purely tick-scheduler concern, separate from
    /// the per-doc accumulation feeding Tier triggers.
    ///
    /// `tokio::sync::Mutex` (NOT std::sync) because the critical
    /// section may cross `.await` points if helper logic grows;
    /// short-held — only HashMap insert / lookup / update.
    backoff_state: tokio::sync::Mutex<
        std::collections::HashMap<String, crate::services::offline_sync::backoff::BackoffState>,
    >,
    /// bd `PRRO_GATE-65ft` — the registers this process's own interrupt sent `OFFLINE`
    /// ([`App::interrupt_drain`]) and no scheduled drain has run for since. In memory beside
    /// `backoff_state`: a restart clears both. Read by [`App::take_moved_since_interrupt`].
    interrupted_offline: tokio::sync::Mutex<std::collections::HashSet<String>>,
    /// When the holds of ordered offlines end, by this run's monotonic clock
    /// ([`App::offline_holds`]).
    offline_holds: crate::services::offline_sync::offline_hold::Deadlines,
    /// **RS-3 A4 (2026-06-08)** — the per-`fiscal_number` runtime
    /// serialization gate.  The live write-path worker (A2) and the
    /// stale-`PROCESSING` reaper (B1) hold this across the WHOLE per-FN
    /// `fiscalize` future (invariant #2 at the runtime level), while each
    /// nested `with_immediate` write-tx stays short and IO-free (invariant
    /// #1).  Lives inside the shared `Arc<Inner>` so every `App` clone (the
    /// axum per-request `IngressState`, the supervisor loops) gates against
    /// ONE instance.  Distinct from `reconcile_mutex` (App-wide drain/reconcile
    /// gate) — see [`crate::runtime::fn_gate::FnWriteGate`].
    fn_write_gate: crate::runtime::fn_gate::FnWriteGate,
    /// The registers whose lost code-request answer is worth asking about before the next online
    /// document ([`App::unsettled_codes`]).
    unsettled_codes: crate::runtime::fn_gate::UnsettledCodesMarks,
    /// The registers to ask the tax service about out of turn ([`App::registration_wishes`]).
    registration_wishes: crate::runtime::fn_gate::RegistrationWishes,
    /// The write paths running detached from the request that started them
    /// ([`App::write_path_tasks`]).
    write_path_tasks: tokio_util::task::TaskTracker,
    /// The self-update controller of the serving process (`update::controller`), attached by
    /// `main` before the supervisor starts; unset for every other command and in tests.
    updates: std::sync::OnceLock<Arc<crate::update::controller::UpdateController>>,
    /// Listener fronts bound by the process that runs this app and outlive it
    /// (`runtime::ingress::fronts`): the supervisor serves through them instead of binding its
    /// own listeners. Unset for every other caller — the supervisor binds as it always did.
    listener_fronts: std::sync::OnceLock<Arc<crate::runtime::ingress::fronts::ListenerFronts>>,
}

impl App {
    pub async fn boot(config: AppConfig) -> Result<Self, BootError> {
        // (1) Parent dir create (existing M1 behaviour).
        if let Some(parent) = config.database.db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    BootError::Internal(format!("creating db parent dir {}: {e}", parent.display()))
                })?;
            }
        }

        // (2) Singleton lock — sync `pub fn` (file-descriptor advisory
        // lock; per freeze HIGH 3 fix, no `.await`).  Returns
        // `anyhow::Result<PidLock>`; wrap into BootError::Internal.
        let singleton = crate::runtime::singleton::acquire(&config.database.db_path)
            .map_err(|e| BootError::Internal(format!("singleton lock: {e}")))?;
        Self::boot_locked(config, singleton).await
    }

    /// [`App::boot`] with the process lock already held by the caller (the serving process
    /// takes it BEFORE it reads the self-update state, and keeps it through the start — so a
    /// second instance never touches that state; `update::serve`). The lock becomes the
    /// app's own.
    pub async fn boot_locked(config: AppConfig, singleton: PidLock) -> Result<Self, BootError> {
        if let Some(parent) = config.database.db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    BootError::Internal(format!("creating db parent dir {}: {e}", parent.display()))
                })?;
            }
        }

        // (3a) M3a hardening pass 3 — pre-migration integrity probe
        //      for existing DBs.  Per Finding 2 of the second deep
        //      review: `sqlx::migrate!` re-applies on corrupted DBs
        //      and can silently overwrite the corrupted region (the
        //      4 `#[ignore]`d fixtures in `app_boot_quick_check_failure.rs`
        //      were blocked by exactly this).  Two-phase open:
        //        (a) Existing DB → probe-only open WITHOUT migrate
        //            → `PRAGMA quick_check(1)` → close.  If
        //            quick_check fails, return
        //            `BootError::IntegrityCheckFailed` BEFORE any
        //            migration runs against the corrupted file; no
        //            domain writes (audit_log / node_state / shifts)
        //            can land on a broken DB.
        //        (b) Fresh DB → skip Phase A (file is empty / absent;
        //            quick_check on header-only file would either
        //            fail spuriously or pass trivially); fall through
        //            to the standard create+migrate path at (3b).
        //      Singleton lock (step 2) already prevents another
        //      process from racing this two-phase open.
        let db_path = &config.database.db_path;
        let db_exists = db_path.try_exists().unwrap_or(false)
            && std::fs::metadata(db_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false);
        if db_exists {
            // Phase A.  Attempt probe-open; if that itself fails on
            // an EXISTING file (which we just verified above), the
            // most likely cause is structural damage that prevents
            // SQLite from even initialising the pager.  Surface as
            // `IntegrityCheckFailed` — same fail-closed semantics as
            // a malformed-row quick_check result.  Transient I/O
            // errors are extremely rare on a local SQLite file we
            // already metadata'd one syscall ago; if they happen,
            // the operator will retry boot.
            let probe = match crate::db::open_pool_no_migrate(db_path).await {
                Ok(p) => p,
                Err(open_err) => {
                    let sqlx_err_opt = open_err.downcast::<sqlx::Error>();
                    let reason = match &sqlx_err_opt {
                        Ok(e) => format!("probe pool open failed: {e}"),
                        Err(other) => format!("probe pool open failed: {other}"),
                    };
                    tracing::error!(
                        target: "prro::boot",
                        phase = "pre_migrate_open",
                        quick_check = %reason,
                        "DB_INTEGRITY_CHECK_FAILED"
                    );
                    return Err(BootError::IntegrityCheckFailed { reason });
                }
            };
            // Run quick_check + map SQLite corruption-class errors
            // to `IntegrityCheckFailed`.  When the file's btree
            // pages are damaged but the header still parses,
            // `connect_with` succeeds but `PRAGMA quick_check(1)`
            // returns `SQLITE_CORRUPT` (code 11) at query execution
            // rather than completing with a malformed-row report.
            // Both shapes must produce the same operator-facing
            // signal: the DB is broken; do NOT migrate.
            let quick_check_result = sqlx::query_scalar::<_, String>("PRAGMA quick_check(1)")
                .fetch_all(&probe)
                .await;
            // Close the probe pool BEFORE returning OR re-opening
            // with migrate.  We don't want two pools racing the WAL
            // lock, and we don't want a leaked probe handle on the
            // fail path either.
            probe.close().await;
            let reason = match quick_check_result {
                Ok(rows) => match rows.as_slice() {
                    [s] if s == "ok" => None,
                    [first, ..] => Some(first.clone()),
                    [] => Some(String::from("quick_check returned zero rows")),
                },
                // Any sqlx error at quick_check time on an existing
                // DB indicates the file is damaged enough that
                // SQLite couldn't complete the structural check.
                // Same fail-closed treatment as a malformed-row
                // result: surface as IntegrityCheckFailed and abort
                // before migrations can write into the file.
                Err(err) => Some(format!("quick_check query failed: {err}")),
            };
            if let Some(reason) = reason {
                tracing::error!(
                    target: "prro::boot",
                    phase = "pre_migrate",
                    quick_check = %reason,
                    "DB_INTEGRITY_CHECK_FAILED"
                );
                // Critical: return BEFORE any migration runs.  No
                // domain writes touch the corrupted file.
                return Err(BootError::IntegrityCheckFailed { reason });
            }
        }

        // (3b) Pool open + migrations (sqlx::migrate! inside `open_pool`).
        //      `open_pool` returns `anyhow::Error`; if the underlying cause
        //      is `sqlx::Error` preserve that as `BootError::Database`
        //      (W9.1 review LOW 1 fix — type-information preservation).
        //      Otherwise fall back to `BootError::Internal`.
        let db = crate::db::open_pool(&config.database.db_path)
            .await
            .map_err(|e| match e.downcast::<sqlx::Error>() {
                Ok(sqlx_err) => BootError::Database(sqlx_err),
                Err(other) => BootError::Internal(format!("open_pool: {other}")),
            })?;

        // (4) Defence-in-depth post-migrate `PRAGMA quick_check(1)`.
        //     For existing DBs this is redundant with Phase A (3a);
        //     for fresh DBs this is the first opportunity to validate
        //     that sqlx::migrate! produced a structurally sound file.
        //     `query_scalar` + `fetch_all` defensive against
        //     zero-row corruption shapes (cycle-7 LOW 1 fix).
        let rows: Vec<String> = sqlx::query_scalar("PRAGMA quick_check(1)")
            .fetch_all(&db)
            .await?;
        let reason = match rows.as_slice() {
            [s] if s == "ok" => None,
            [first, ..] => Some(first.clone()),
            [] => Some(String::from("quick_check returned zero rows")),
        };
        if let Some(reason) = reason {
            tracing::error!(
                target: "prro::boot",
                phase = "post_migrate",
                quick_check = %reason,
                "DB_INTEGRITY_CHECK_FAILED"
            );
            return Err(BootError::IntegrityCheckFailed { reason });
        }

        // (4b) W2 / HIGH-AUDIT-01 — open the secure pool AFTER the main
        //      pool's quick_check passes but BEFORE the App is handed
        //      to recovery.  Secure pool failure aborts boot fail-closed:
        //      operating without an operators store means every handler
        //      returns 503; better to refuse to start than to silently
        //      run un-bindable.  Same map_err split as `open_pool` so
        //      sqlx errors keep their `BootError::Database` shape.
        if let Some(parent) = config.database.secure_db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    BootError::Internal(format!(
                        "creating secure db parent dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let db_secure = crate::db::open_secure_pool(&config.database.secure_db_path)
            .await
            .map_err(|e| match e.downcast::<sqlx::Error>() {
                Ok(sqlx_err) => BootError::Database(sqlx_err),
                Err(other) => BootError::Internal(format!("open_secure_pool: {other}")),
            })?;

        Ok(Self {
            inner: Arc::new(Inner {
                config,
                db,
                db_secure,
                singleton,
                reconcile_mutex: tokio::sync::Mutex::new(()),
                backoff_state: tokio::sync::Mutex::new(std::collections::HashMap::new()),
                interrupted_offline: tokio::sync::Mutex::new(std::collections::HashSet::new()),
                offline_holds: Default::default(),
                fn_write_gate: crate::runtime::fn_gate::FnWriteGate::new(),
                unsettled_codes: Default::default(),
                registration_wishes: Default::default(),
                write_path_tasks: tokio_util::task::TaskTracker::new(),
                updates: std::sync::OnceLock::new(),
                listener_fronts: std::sync::OnceLock::new(),
            }),
        })
    }

    /// Attach the self-update controller (once; a second attach is ignored). The supervisor
    /// confirms a pending update through it before the boot reconciliation, runs its loop,
    /// and hands it to the control channel and the admin page.
    pub fn attach_updates(&self, controller: Arc<crate::update::controller::UpdateController>) {
        let _ = self.inner.updates.set(controller);
    }

    /// The attached self-update controller, if any.
    pub fn updates(&self) -> Option<&Arc<crate::update::controller::UpdateController>> {
        self.inner.updates.get()
    }

    /// Hand the supervisor listener fronts bound by the process that runs this app (once; a
    /// second attach is ignored). The supervisor serves through them, and its stop waits until
    /// no request can reach it any more ([`crate::runtime::ingress::fronts::ListenerFronts::
    /// quiesced`]); it empties their slots when it returns.
    pub fn attach_listener_fronts(
        &self,
        fronts: Arc<crate::runtime::ingress::fronts::ListenerFronts>,
    ) {
        let _ = self.inner.listener_fronts.set(fronts);
    }

    /// The attached listener fronts, if any.
    pub fn listener_fronts(&self) -> Option<Arc<crate::runtime::ingress::fronts::ListenerFronts>> {
        self.inner.listener_fronts.get().cloned()
    }

    /// The counted ends of the holds of ordered offlines — the one set of this run, for everybody
    /// who asks whether a hold stands (`offline_sync::offline_hold`).
    pub fn offline_holds(&self) -> &crate::services::offline_sync::offline_hold::Deadlines {
        &self.inner.offline_holds
    }

    /// "The ledger became quiet": resolves each time a shift reached `CLOSED`, by any path,
    /// after its transaction committed ([`crate::db::ledger_signal`]). A general signal — a
    /// listener judges the ledger itself.
    pub fn ledger_quiet(&self) -> crate::db::ledger_signal::LedgerQuiet {
        crate::db::ledger_signal::subscribe()
    }

    /// The write paths an ingress request started and that run DETACHED from it
    /// (`runtime::ingress::inline_binding`): a client that leaves mid-request must not
    /// cancel a document already on its way to the tax service. Graceful shutdown waits
    /// for every one of them (invariant #9: `runtime::supervisor::supervise_task_set`
    /// closes and awaits this tracker under the same shutdown grace as the loops).
    pub fn write_path_tasks(&self) -> &tokio_util::task::TaskTracker {
        &self.inner.write_path_tasks
    }

    /// RS-3 A4 — acquire the per-`fiscal_number` write-path serialization
    /// gate.  The live write-path worker (A2) and the stale-`PROCESSING`
    /// reaper (B1) call this and hold the returned guard across the ENTIRE
    /// per-FN `fiscalize` (invariant #2); the gate is a `tokio::sync::Mutex`
    /// held OUTSIDE every `with_immediate` write-tx (invariant #1).  See the
    /// `runtime::fn_gate` module docs for the design + the A2/B1 forward
    /// contracts.
    pub async fn acquire_fn_gate(&self, fiscal_number: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.inner.fn_write_gate.acquire(fiscal_number).await
    }

    /// Everything that keeps a document of the register from being on its way while it is moved to
    /// the final mode (`services::deregistered::deregister_tx`): the reconcile mutex (the drain and
    /// the start), then the register's write lease (everything else) — in that order, the order
    /// every holder of both takes them in. Hold BOTH until the transaction has committed; the
    /// lease goes into it.
    pub async fn deregistration_gates(
        &self,
        fiscal_number: &str,
    ) -> (
        crate::services::reconciliation::ReconcileGuard<'_>,
        tokio::sync::OwnedMutexGuard<()>,
    ) {
        let reconcile = crate::services::reconciliation::ReconcileGuard::from_app_mutex(
            self.inner.reconcile_mutex.lock().await,
        );
        (reconcile, self.acquire_fn_gate(fiscal_number).await)
    }

    /// The in-memory marks of the registers whose lost code-request answer is worth asking the tax
    /// service about before the next online document (a hint; the ledger is the truth — see
    /// [`UnsettledCodesMarks`](crate::runtime::fn_gate::UnsettledCodesMarks)). Set by the request
    /// that lost its answer and by the start; read by the write path.
    pub fn unsettled_codes(&self) -> &crate::runtime::fn_gate::UnsettledCodesMarks {
        &self.inner.unsettled_codes
    }

    /// The registers some call was answered "not registered" about: the registration check asks
    /// about them at its next pass
    /// ([`RegistrationWishes`](crate::runtime::fn_gate::RegistrationWishes)).
    pub fn registration_wishes(&self) -> &crate::runtime::fn_gate::RegistrationWishes {
        &self.inner.registration_wishes
    }

    /// `dps` as every call this App makes for `fiscal_number` goes through it: the same channel,
    /// answer for answer, filing the wish above on a `-13`
    /// ([`RegistrationWatch`](crate::services::registration_watch::RegistrationWatch)). The ONE
    /// place it is put on; its callers are listed in `tests/registration_check.rs`.
    pub fn watch_registration<'a>(
        &'a self,
        fiscal_number: &'a str,
        dps: &'a dyn crate::transports::dps::channel::DpsChannel,
    ) -> crate::services::registration_watch::RegistrationWatch<'a> {
        crate::services::registration_watch::RegistrationWatch::new(
            dps,
            self.registration_wishes(),
            fiscal_number,
        )
    }

    /// Per-FN decision tree (W0-3 §4.3, 6 branches).
    ///
    /// Iterates `fiscal_number_config::list_all` sequentially (ordered
    /// by `fiscal_number` ascending — deterministic for tests).  For
    /// each FN, delegates to
    /// `services::reconciliation::boot_phase::run_boot_reconciliation`.
    ///
    /// **Returns** [`ReconciliationSummary`] aggregating per-FN branch
    /// counts + per-DocState dispatch histogram (W9.4 M1 fix per
    /// freeze §2.1).  Operator / test consumers read the summary
    /// directly instead of re-querying `audit_log`.
    ///
    /// **OFFLINE refusal (freeze §3.4 + §13.3).**  If any FN returns
    /// `BranchOutcome::OfflineRefusal`, this method fails-fast on the
    /// FIRST such FN encountered and returns
    /// `BootError::OfflineModeRefusal { fiscal_number }`.  The audit
    /// row `NODE_STATE_BOOT_OFFLINE_REFUSAL` was already emitted by
    /// `run_boot_reconciliation` before returning the outcome.  Partial
    /// progress for FNs already processed BEFORE the refusal is
    /// committed (each per-FN `with_immediate` envelope is atomic);
    /// the summary that would have been returned is discarded.
    ///
    /// **Ctx-needy dispatch deferral on this entry.**  Per-DocState
    /// dispatches that require `DpsChannel` / `SigningContext`
    /// (PREPARED / SIGNED / SENT / ERROR_RETRYABLE) emit
    /// `BOOT_DISPATCH_DEFERRED` audit and leave the doc in its source
    /// state when invoked through `reconcile_pending` (ctx-free entry).
    /// Runtime composition lands via [`reconcile_pending_with`] —
    /// that entry point accepts a [`ReconciliationRuntime`] resolver
    /// that the dispatcher consults per FN to drive the ctx-needy
    /// arms forward.  Use this entry only for ctx-free recovery
    /// (e.g. test harnesses or operator probes that do not need to
    /// touch DPS / crypto); production boot should call
    /// [`reconcile_pending_with`] with the operator-bound runtime.
    ///
    /// [`reconcile_pending_with`]: Self::reconcile_pending_with
    /// [`ReconciliationRuntime`]: crate::services::reconciliation::ReconciliationRuntime
    pub async fn reconcile_pending(&self) -> Result<ReconciliationSummary, BootError> {
        self.reconcile_pending_inner(None, None).await
    }

    /// Runtime-composed boot reconciliation.  Accepts a
    /// [`ReconciliationRuntime`] resolver that the dispatcher calls
    /// per FN to obtain the `DpsChannel` / `SigningContext` /
    /// `CheckSignBlob` bundle ([`RuntimeView`]) for each FN.
    ///
    /// **Per-FN resolver contract (M3a hardening pass 1).**  Inside
    /// [`reconcile_pending_inner`], for each FN under recovery,
    /// `deps.resolve(&fn_id)` is invoked BEFORE
    /// `run_boot_reconciliation`.  The dispatcher threads
    /// `Option<&RuntimeView>` (not `Option<&ReconciliationRuntime>`)
    /// through the dispatch tree.  `resolve` returning `None` for an
    /// FN with ctx-needy pending docs falls through to the legacy
    /// ctx-free path (emits `BOOT_DISPATCH_DEFERRED`); recovery
    /// NEVER substitutes foreign identity.
    ///
    /// **Dispatch surface.**  Under this entry (M3b W7b updated
    /// 2026-05-16):
    ///   - PREPARED → `dispatch_prepared_via_chain` (snapshot
    ///     envelope + `stage_sign::run` → **W7b post-sign
    ///     dispatcher**: Online → `stage_send::run` (M3a online
    ///     ladder unchanged); Offline | GoingOffline →
    ///     `stage_offline_ack::run` (pipeline terminates at
    ///     `OFFLINE_LOCAL_ACK`); Blocked | StopMode |
    ///     CryptoDegraded | GoingOnline → typed dispatcher refusal
    ///     `WRITE_PATH_DISPATCH_REFUSED`).  Drift between
    ///     `fiscal_documents` and `ingress_inbox` emits
    ///     `BOOT_PREPARED_REPLAY_DRIFT` CRITICAL and holds.
    ///   - SIGNED → **W7b post-sign dispatcher** (same routing as
    ///     PREPARED post-stage_sign; covers crash-recovery of docs
    ///     that crashed between sign and send in a prior tick).
    ///   - SENT → `dispatch_sent_via_probe` (3-way `last_chk`
    ///     classification: Match → KVT1, Mismatch → RM, NotFound →
    ///     RMR + node STOP — issuance-ambiguous escalation, CS-3 S7-1 F2;
    ///     the old two-tick Sent → ErrorRetryable redrive was retired by R6).
    ///   - ERROR_RETRYABLE → `dispatch_error_retryable_by_class`
    ///     reads durable `retry_class` from `transport_trace` and
    ///     routes: TransientRetry → `stage_send::run`;
    ///     FnConfigError / WrapperBug / OperatorEscalation /
    ///     MacRecovery / TerminalReject → CAS to
    ///     RequiresManualReconciliation; ProbeRequired and None →
    ///     hold without state change.  (TransientRetry retry is
    ///     NOT gated by the W7b dispatcher — it is a resume of an
    ///     in-progress online send, not a post-sign decision.)
    ///
    /// Per ADR-M3-A10: under the global-single-writer invariant, this
    /// call holds the dispatcher task for the duration of one boot
    /// pass; concurrent invocation across the same `App` instance is
    /// not supported.
    ///
    /// [`reconcile_pending`]: Self::reconcile_pending
    /// [`reconcile_pending_inner`]: Self::reconcile_pending_inner
    /// [`ReconciliationRuntime`]: crate::services::reconciliation::ReconciliationRuntime
    /// [`RuntimeView`]: crate::services::reconciliation::RuntimeView
    pub async fn reconcile_pending_with<'a>(
        &self,
        deps: crate::services::reconciliation::ReconciliationRuntime<'a>,
    ) -> Result<ReconciliationSummary, BootError> {
        self.reconcile_pending_inner(Some(&deps), None).await
    }

    /// [`reconcile_pending_with`] over the registers of `only` — the set the service
    /// started with — instead of every row of `fiscal_number_config`. A register added by a
    /// settings command after that set was read is left to the registry watch loop, which
    /// gives it the same per-register boot work when it brings it up
    /// (`runtime::registry_reload`).
    ///
    /// [`reconcile_pending_with`]: Self::reconcile_pending_with
    pub async fn reconcile_pending_for<'a>(
        &self,
        deps: crate::services::reconciliation::ReconciliationRuntime<'a>,
        only: &std::collections::HashSet<String>,
    ) -> Result<ReconciliationSummary, BootError> {
        self.reconcile_pending_inner(Some(&deps), Some(only)).await
    }

    async fn reconcile_pending_inner(
        &self,
        deps: Option<&crate::services::reconciliation::ReconciliationRuntime<'_>>,
        only: Option<&std::collections::HashSet<String>>,
    ) -> Result<ReconciliationSummary, BootError> {
        use crate::db::repositories::fiscal_number_config;
        use crate::services::reconciliation::boot_phase;

        // M3a hardening pass 2 — structural enforcement of ADR-M3-A10
        // (global-single-writer).  Acquire the App-scoped recon mutex
        // BEFORE any state read or per-FN dispatch.  Two concurrent
        // `reconcile_pending_with` calls on the same `App` (or on
        // distinct `Arc<Inner>` clones) serialise here instead of
        // racing each other through the per-row CAS + per-FN
        // `BEGIN IMMEDIATE` envelopes.  Mutex is `tokio::sync::Mutex`
        // because the critical section spans `.await` points across
        // many short per-FN envelopes; held for the duration of one
        // recon call (caller is the dispatcher task, single-task by
        // construction in production).
        //
        // **M3b W2 — module-level enforcement.**  Wrap the
        // `MutexGuard` in a `ReconcileGuard` lock-token immediately
        // after acquisition.  `run_boot_reconciliation` (below) requires
        // a `&ReconcileGuard<'_>` as its first parameter, closing the
        // pre-W2 bypass where direct callers could skip the mutex.
        // The token's lifetime is bound to the `MutexGuard`, so the
        // mutex is released exactly when `_recon_guard` drops at the
        // end of this function.  See `services::reconciliation::guard`.
        let _recon_guard = crate::services::reconciliation::ReconcileGuard::from_app_mutex(
            self.inner.reconcile_mutex.lock().await,
        );

        let pool = self.db();

        // **M3b W12 Post-Closure Hardening Phase 3 / REC-3 (2026-05-24)** —
        // boot orphan-trace scanner: closes any `transport_trace` rows
        // allocated by Envelope 1c-pre but never completed (process
        // crashed mid-DPS-call: SIGKILL / OOM / power loss).  Per-row
        // atomic close + audit emit; 60s TTL guards against false-
        // positive close of legitimate in-flight calls на graceful-
        // shutdown boundary.  Runs BEFORE per-FN reconciliation loop
        // so trace state is clean before any drain pass.
        let orphans_closed = boot_phase::close_orphan_transport_traces(pool, 60)
            .await
            .map_err(|e| BootError::ReconciliationFailed {
                fiscal_number: "<boot-orphan-scanner>".to_string(),
                source: e,
            })?;
        if orphans_closed > 0 {
            tracing::info!(
                orphans_closed,
                "boot orphan-trace scanner closed transport_trace rows"
            );
        }

        let mut fns = fiscal_number_config::list_all(pool)
            .await
            .map_err(BootError::Database)?;
        // Only the registers the service started with, when the caller names them.
        if let Some(only) = only {
            fns.retain(|fn_cfg| only.contains(&fn_cfg.fiscal_number));
        }
        // PR-B (RS-4, spec §B-1.4) — boot stale-tip guard master switch.
        let tip_guard_enabled = self.inner.config.backup.tip_guard_enabled;
        let mut summary = ReconciliationSummary::default();

        // CS-3 S7-1 · A3 — boot-first delivery-reservation pass (§7.1/§7.2). GLOBAL and pre-loop:
        // it normalises crashed `CALL_STARTED` reservations, applies recorded `OUTCOME_OBSERVED +
        // PENDING_APPLY` ones, and reconstructs any FN whose `node_state` was lost, BEFORE the per-FN
        // dispatch runs.  No wire I/O (invariant #1); runs under the recon mutex.  LIVE since the
        // S7-1 cutover (#336): every online send mints a reservation, so this resolves real rows.
        // Ordering is LOAD-BEARING (S7-P4-BOOT order-swap canary): running it after the loop would let
        // the loop resume a crashed `Sending` doc to `ErrorRetryable` before the STOP flip.
        let res_pass =
            crate::services::reconciliation::reservation_boot_pass::run(&_recon_guard, pool)
                .await
                .map_err(|e| match e.downcast::<sqlx::Error>() {
                    Ok(sqlx_err) => BootError::Database(sqlx_err),
                    Err(other) => BootError::ReconciliationFailed {
                        fiscal_number: "<boot-reservation-pass>".to_string(),
                        source: other,
                    },
                })?;
        if res_pass.is_active() {
            tracing::info!(
                normalized = res_pass.normalized,
                applied = res_pass.applied,
                held = res_pass.held,
                reconstructed = res_pass.reconstructed,
                dropped = res_pass.dropped,
                "boot-first reservation pass resolved crashed/pending delivery reservations"
            );
        }

        // bd `PRRO_GATE-e69` step 3 — a register that was selling offline over a resting drain
        // hold (an interrupted drain) gets the classic stop back BEFORE the per-register loop,
        // so boot only ever sees the stop it preserves (branch f): no `Sending → ErrorRetryable`
        // over the hold, no stuck-document alarm. Boot cannot know whether the tax service can
        // be asked; the resolver's first pass that cannot ask interrupts the drain again. No wire
        // I/O, short transactions, under the recon mutex. Review round R6 — the ORDER: first its
        // documents not issued yet (a sale the process died in the middle of) are settled as for
        // any offline register, while it is still `OFFLINE` (`settle_unissued_before_stop`); the
        // stop after.
        for fn_cfg in &fns {
            let held_offline =
                crate::services::offline_sync::drain_interrupt::hold_rests_offline_now(
                    pool,
                    &fn_cfg.fiscal_number,
                )
                .await
                .map_err(BootError::Database)?;
            if held_offline {
                let view = deps.and_then(|r| r.resolve(&fn_cfg.fiscal_number));
                boot_phase::settle_unissued_before_stop(
                    &_recon_guard,
                    pool,
                    &fn_cfg.fiscal_number,
                    view.as_ref(),
                    &mut summary,
                )
                .await
                .map_err(|e| match e.downcast::<sqlx::Error>() {
                    Ok(sqlx_err) => BootError::Database(sqlx_err),
                    Err(other) => BootError::ReconciliationFailed {
                        fiscal_number: fn_cfg.fiscal_number.clone(),
                        source: other,
                    },
                })?;
            }
            crate::services::offline_sync::drain_interrupt::restore_stop(
                pool,
                &fn_cfg.fiscal_number,
                "boot",
            )
            .await
            .map_err(|source| BootError::ReconciliationFailed {
                fiscal_number: fn_cfg.fiscal_number.clone(),
                source,
            })?;
        }

        for fn_cfg in &fns {
            self.reconcile_one_fn(&_recon_guard, fn_cfg, deps, tip_guard_enabled, &mut summary)
                .await?;
        }

        // X1 (Phase-3 U1) — ledger-pin runtime guard, ONCE after the per-FN
        // loop: the post-recovery quiescent boundary (the recon mutex is still
        // held, so no writer can race the scan).  Runtime path only
        // (`deps == Some`): under the ctx-free boot gate ctx-needy docs are
        // legitimately deferred to the runtime pass (`BOOT_DISPATCH_DEFERRED`)
        // — deferred is not stuck, and flagging them would be a false alarm.
        // The guard is a DETECTOR (audit CRITICAL + summary count) — it never
        // transitions a doc and never fails the boot (Frozen #9).
        if deps.is_some() {
            for fn_cfg in &fns {
                self.stuck_doc_guard_one_fn(&_recon_guard, fn_cfg, &mut summary)
                    .await?;
            }
        }
        Ok(summary)
    }

    /// The boot reconciliation work of ONE register (fiscal number), in the order a start
    /// performs it: `boot_phase::run_boot_reconciliation` → the register's profile binding
    /// (`profile_bindings::ensure`, fill-only) → the `OfflineRefusal` decision (refuse, or defer
    /// a `GoingOnline` register to the drain loop on the runtime path) → `summary.record` → the
    /// boot stale-tip guard (runtime path only, skipped when this pass already had an answered
    /// DPS exchange for the register).
    ///
    /// This is the body of the first per-register loop of [`reconcile_pending_inner`], which
    /// runs it for every register AFTER the two GLOBAL passes (orphan-trace scanner, boot
    /// delivery-reservation pass) and BEFORE [`stuck_doc_guard_one_fn`].  It MUST be called under
    /// the App reconcile mutex — `recon_guard` is the token that proves it (ADR-M3-A10, M3b W2) —
    /// exactly as that loop does.  Errors are the ones the loop propagates, including the early
    /// `BootError::OfflineModeRefusal`; on `Err` `summary` may already hold this register's
    /// record, and the loop discards it.
    ///
    /// [`reconcile_pending_inner`]: Self::reconcile_pending_inner
    /// [`stuck_doc_guard_one_fn`]: Self::stuck_doc_guard_one_fn
    pub(crate) async fn reconcile_one_fn(
        &self,
        recon_guard: &crate::services::reconciliation::ReconcileGuard<'_>,
        fn_cfg: &crate::db::repositories::fiscal_number_config::FnConfig,
        deps: Option<&crate::services::reconciliation::ReconciliationRuntime<'_>>,
        tip_guard_enabled: bool,
        summary: &mut ReconciliationSummary,
    ) -> Result<(), BootError> {
        use crate::db::models::enums::NodeMode;
        use crate::services::reconciliation::boot_phase::{self, BranchOutcome};

        let pool = self.db();

        // A register the tax service no longer holds: the start does nothing with it — no repair,
        // no question. (One whose state row was lost is found out below, by the rebuild.)
        if crate::services::deregistered::is_deregistered(pool, &fn_cfg.fiscal_number)
            .await
            .map_err(BootError::Database)?
        {
            summary.record(&BranchOutcome::PreservedDeregistered);
            return Ok(());
        }

        // M3a hardening pass 1: resolve per-FN RuntimeView BEFORE
        // dispatching.  `ReconciliationRuntime::resolve` returns
        // `Some(view)` only when the caller's resolver acknowledges
        // a binding for this specific FN; `None` falls through to
        // the ctx-free path (emits `BOOT_DISPATCH_DEFERRED` for any
        // ctx-needy pending docs).  Recovery NEVER substitutes
        // foreign identity — see `runtime::ReconciliationRuntime`
        // doc-comment.
        let per_fn_view = deps.and_then(|r| r.resolve(&fn_cfg.fiscal_number));
        // bd `PRRO_GATE-ch3j` — a request for offline codes whose process died inside the call is
        // recorded as one whose answer was lost, BEFORE anything below reads the tax service's tip
        // (the recheck of a block and the tip guard, which settle it). Ledger only, under the
        // register's write lease (after the reconcile mutex — the one lock order). The mark is
        // brought in line at the end of this function.
        {
            let _lease = self.acquire_fn_gate(&fn_cfg.fiscal_number).await;
            crate::services::offline_sync::offline_code_replenish::a_dead_request_is_a_lost_answer(
                pool,
                &fn_cfg.fiscal_number,
            )
            .await
            .map_err(BootError::Database)?;
        }
        // A register version 0.2.5 left BLOCKED for a suspicion about its registration is let out:
        // a suspicion blocks nothing now. Ledger only, before the boot work that preserves a block;
        // on the runtime path only, whose drain loop owns the `GOING_ONLINE` it may leave.
        if deps.is_some() {
            crate::services::registration_check::lift_block_of_older_version(
                self,
                &fn_cfg.fiscal_number,
            )
            .await
            .map_err(|e| match e.downcast::<sqlx::Error>() {
                Ok(sqlx_err) => BootError::Database(sqlx_err),
                Err(other) => BootError::ReconciliationFailed {
                    fiscal_number: fn_cfg.fiscal_number.clone(),
                    source: other,
                },
            })?;
        }
        // A register the boot tip guard BLOCKED on a tip MISMATCH is asked about once more at
        // every start, BEFORE its boot reconciliation (operator decision 2026-12-09: the block
        // must lift by itself on a restart when the tax service confirms our tip). Lifted →
        // the normal boot work below follows (the guard after it reports `TIP_GUARD_OK`);
        // kept → it stays BLOCKED and boot preserves it. Every other register (not blocked,
        // blocked for another reason, …) gets no wire call and no audit row; an unreachable
        // tax service leaves the block and does not fail the start (offline-first). Runtime
        // path only, and off with the guard's kill-switch (`tip_guard_enabled = false`).
        if tip_guard_enabled {
            if let Some(view) = per_fn_view.as_ref() {
                crate::services::reconciliation::tip_block::recheck_at_boot(
                    recon_guard,
                    pool,
                    &fn_cfg.fiscal_number,
                    view,
                )
                .await
                .map_err(|e| match e.downcast::<sqlx::Error>() {
                    Ok(sqlx_err) => BootError::Database(sqlx_err),
                    Err(other) => BootError::ReconciliationFailed {
                        fiscal_number: fn_cfg.fiscal_number.clone(),
                        source: other,
                    },
                })?;
            }
        }
        // MED-B fix (cycle-2): route per-FN failures through
        // ReconciliationFailed which preserves `fiscal_number`
        // attribution + `source` anyhow::Error chain.  Only raw
        // sqlx::Error downcasts to Database (existing pattern).
        let outcome = boot_phase::run_boot_reconciliation(
            recon_guard,
            pool,
            &fn_cfg.fiscal_number,
            per_fn_view.as_ref(),
        )
        .await
        .map_err(|e| match e.downcast::<sqlx::Error>() {
            Ok(sqlx_err) => BootError::Database(sqlx_err),
            Err(other) => BootError::ReconciliationFailed {
                fiscal_number: fn_cfg.fiscal_number.clone(),
                source: other,
            },
        })?;
        // The register's backend / transport binding. `run_boot_reconciliation` has
        // just made sure the `node_state` row exists (branch a) — give it the binding
        // if it has none. Fill-only: an existing binding is never changed here
        // (`profile_bindings::ensure`). Covers a fresh register and one provisioned
        // before the binding was written at all.
        crate::db::repositories::profile_bindings::ensure(
            pool,
            &fn_cfg.fiscal_number,
            fn_cfg.fiscal_mode,
        )
        .await
        .map_err(|e| match e.downcast::<sqlx::Error>() {
            Ok(sqlx_err) => BootError::Database(sqlx_err),
            Err(other) => BootError::ReconciliationFailed {
                fiscal_number: fn_cfg.fiscal_number.clone(),
                source: other,
            },
        })?;
        // F7 (RS-1 multi-FN spine-brick fix, 2026-05-30).  An FN in
        // `GoingOnline` at boot surfaces as `OfflineRefusal` —
        // boot_phase's deliberate "defer this FN to the W9 drain
        // loop" signal (see boot_phase branch (d)).  Under the
        // ctx-free boot-gate (`deps == None`, e.g. `App::boot`)
        // there is no runtime drain loop, so this stays fail-closed:
        // refuse boot (legacy M3a contract).  Under the RS-1 runtime
        // path (`deps == Some`, the supervisor's reconcile-once) the
        // drain loop is spawned right after this pass and OWNS the
        // GoingOnline FN's recovery — so failing the whole reconcile
        // on the first such FN would deny the runtime to ALL the
        // other (healthy) FNs and is self-perpetuating across
        // restarts.  Instead: record it as a deferred refusal
        // (`branch_d_offline_refusal`, the field reserved for exactly
        // this non-fail-fast variant) and CONTINUE.  Narrowed to
        // `GoingOnline` (the only OfflineRefusal trigger today) so a
        // future non-GoingOnline refusal is not silently swallowed.
        if let BranchOutcome::OfflineRefusal { observed_mode } = &outcome {
            let runtime_defers_to_drain =
                deps.is_some() && matches!(observed_mode, NodeMode::GoingOnline);
            if !runtime_defers_to_drain {
                return Err(BootError::OfflineModeRefusal {
                    fiscal_number: fn_cfg.fiscal_number.clone(),
                });
            }
            tracing::info!(
                fiscal_number = %fn_cfg.fiscal_number,
                observed_mode = observed_mode.as_str(),
                "boot reconcile: GoingOnline FN deferred to drain loop \
                 (not fatal under the RS-1 runtime supervisor)"
            );
        }
        summary.record(&outcome);
        if outcome == BranchOutcome::PreservedDeregistered {
            return Ok(());
        }

        // PR-B (RS-4, spec §B) — boot stale-tip guard.  Runs per FN AFTER
        // `run_boot_reconciliation` (the arm-ups have driven the tail to
        // its final state), ONLY on the runtime path (`deps == Some` →
        // `per_fn_view == Some`; the ctx-free `App::boot` gate never blocks
        // here).  It verifies the ledger's last ACK tip against DPS and
        // BLOCKS the node on divergence (stale restore / foreign
        // fiscalisation) — see spec §0.  Touches ONLY `node_state.mode`
        // (existing W10.3 setter); NO document-state transition, NO resend;
        // the `lastChk` wire call is outside any transaction (invariant #1).
        // A genuine guard failure (DB / structural breach) aborts boot
        // fail-closed; transient probe failures are deferred INSIDE the
        // guard (offline-first) and surface as `Ok(ProbeDeferred)`.
        if let Some(view) = per_fn_view.as_ref() {
            // Trigger-gate (architect ruling on the trigger-scope escalation,
            // 2026-06-11).  Run the guard ONLY when this boot made no
            // answered DPS exchange for the FN: after a `send_chk` re-drive
            // or a `dispatch_sent_via_probe` arm, a tip-guard `lastChk` is
            // uninformative by construction (it would return the doc we just
            // submitted / the arm already ran the same comparison).  The
            // guard's information is non-zero exactly where the boot did not
            // touch the wire — an all-ACK restore or a passively-held
            // restored KVT1/KVT2.  See
            // `boot_phase::DispatchHistogram::answered_wire_contact`.
            if outcome.answered_wire_contact() {
                tracing::debug!(
                    fiscal_number = %fn_cfg.fiscal_number,
                    "tip guard skipped: boot already exchanged with DPS this pass"
                );
            } else {
                let tip_outcome = boot_phase::run_boot_tip_guard(
                    recon_guard,
                    pool,
                    &fn_cfg.fiscal_number,
                    view,
                    tip_guard_enabled,
                )
                .await
                .map_err(|e| match e.downcast::<sqlx::Error>() {
                    Ok(sqlx_err) => BootError::Database(sqlx_err),
                    Err(other) => BootError::ReconciliationFailed {
                        fiscal_number: fn_cfg.fiscal_number.clone(),
                        source: other,
                    },
                })?;
                if let boot_phase::TipGuardOutcome::Blocked { expected, observed } = &tip_outcome {
                    tracing::info!(
                        fiscal_number = %fn_cfg.fiscal_number,
                        expected_server_fiscal_no = %expected,
                        dps_last_chk_id = %observed,
                        "boot tip-guard: STALE LEDGER — node BLOCKED (will not trade until operator resolves)"
                    );
                }
            }
        }
        // A lost code-request answer the start did not settle (its guard's question unanswered,
        // skipped, or shown the old tip inside the gap) is worth asking about before the next
        // online document: the mark lives in memory, so the start takes it from the ledger.
        crate::services::offline_sync::offline_code_replenish::mark_from_the_ledger(
            pool,
            self.unsettled_codes(),
            &fn_cfg.fiscal_number,
        )
        .await;
        Ok(())
    }

    /// The boot stuck-document guard (X1, ledger-pin runtime guard) of ONE register (fiscal
    /// number): a DETECTOR (audit CRITICAL for each stuck non-terminal document, and the
    /// register's count added to `summary.stuck_non_terminal_docs`); it never transitions a
    /// document.
    ///
    /// This is the body of the second per-register loop of [`reconcile_pending_inner`], which
    /// runs it (runtime path only, `deps == Some`) for every register AFTER every register has
    /// been through [`reconcile_one_fn`] — the post-recovery quiescent boundary.  It MUST be
    /// called under the App reconcile mutex — `_recon_guard` is the token that proves it — exactly
    /// as that loop does, so no writer can race the scan.
    ///
    /// [`reconcile_pending_inner`]: Self::reconcile_pending_inner
    /// [`reconcile_one_fn`]: Self::reconcile_one_fn
    pub(crate) async fn stuck_doc_guard_one_fn(
        &self,
        _recon_guard: &crate::services::reconciliation::ReconcileGuard<'_>,
        fn_cfg: &crate::db::repositories::fiscal_number_config::FnConfig,
        summary: &mut ReconciliationSummary,
    ) -> Result<(), BootError> {
        use crate::services::reconciliation::boot_phase;

        let pool = self.db();
        let stuck = boot_phase::run_stuck_doc_guard(pool, &fn_cfg.fiscal_number)
            .await
            .map_err(|e| match e.downcast::<sqlx::Error>() {
                Ok(sqlx_err) => BootError::Database(sqlx_err),
                Err(other) => BootError::ReconciliationFailed {
                    fiscal_number: fn_cfg.fiscal_number.clone(),
                    source: other,
                },
            })?;
        summary.stuck_non_terminal_docs += stuck;
        Ok(())
    }

    /// The boot work of ONE register brought up while the service runs (hot add,
    /// `runtime::registry_reload`): takes the App reconcile mutex exactly as
    /// [`reconcile_pending_inner`] does, then runs [`reconcile_one_fn`] on the runtime path
    /// (a single-register [`ReconciliationRuntime`] over `view`, with the boot's
    /// `tip_guard_enabled`) and then [`stuck_doc_guard_one_fn`], and returns the summary.
    ///
    /// It does NOT run the two GLOBAL passes of the boot (the orphan-trace scanner and the boot
    /// delivery-reservation pass). That is sound only for a FRESH register — one with no
    /// `node_state` row, no document, no shift and no delivery reservation, so there is nothing
    /// of it for those passes to find. The CALLER guarantees freshness; a register with history
    /// must go through a full start.
    ///
    /// [`reconcile_pending_inner`]: Self::reconcile_pending_inner
    /// [`reconcile_one_fn`]: Self::reconcile_one_fn
    /// [`stuck_doc_guard_one_fn`]: Self::stuck_doc_guard_one_fn
    /// [`ReconciliationRuntime`]: crate::services::reconciliation::ReconciliationRuntime
    pub async fn bring_up_fn(
        &self,
        fn_cfg: &crate::db::repositories::fiscal_number_config::FnConfig,
        view: crate::services::reconciliation::RuntimeView<'_>,
    ) -> Result<ReconciliationSummary, BootError> {
        let recon_guard = crate::services::reconciliation::ReconcileGuard::from_app_mutex(
            self.inner.reconcile_mutex.lock().await,
        );
        let tip_guard_enabled = self.inner.config.backup.tip_guard_enabled;
        // This register's view only: recovery never substitutes a foreign identity.
        let fiscal_number = fn_cfg.fiscal_number.clone();
        let deps = crate::services::reconciliation::ReconciliationRuntime::with_resolver(
            move |fn_id: &str| (fn_id == fiscal_number).then_some(view),
        );
        let mut summary = ReconciliationSummary::default();
        self.reconcile_one_fn(
            &recon_guard,
            fn_cfg,
            Some(&deps),
            tip_guard_enabled,
            &mut summary,
        )
        .await?;
        self.stuck_doc_guard_one_fn(&recon_guard, fn_cfg, &mut summary)
            .await?;
        Ok(summary)
    }

    /// W9b §2.1 (a) — App-owned entry for the offline backlog drain
    /// orchestrator.  Acquires the App reconcile mutex (W2 enforcement
    /// per ADR-M3-A10 + spec §9 OQ-5) and delegates to the pure-
    /// function entry [`backlog_drain::drain`].
    ///
    /// **Mutex scope**: the App reconcile mutex is held for the ENTIRE
    /// drain — per spec §9 OQ-5 operator pin (2026-05-20).  The mutex
    /// is the LOGICAL App-level guard; the inner drain does NOT wrap
    /// the per-doc loop in a single SQLite write transaction (per-doc
    /// DB tx scopes live INSIDE `stage_send::run` /
    /// `apply_w12_confirmation` / `commit_finalize_envelope`).
    /// Concurrent invocation across the same `App` instance serializes
    /// without panic; pilot UX cost (10+s block on large backlog) is
    /// accepted as the correctness tradeoff against double-advance /
    /// mis-finalize races with `boot_phase` reconciliation.
    ///
    /// `deps` is the per-FN [`RuntimeView`] bundle (`dps`,
    /// `signing_ctx`, `fn_sign`).  Boot-recovery callers should
    /// construct a [`ReconciliationRuntime`] resolver and call
    /// `.resolve(fn_id)` to obtain the view BEFORE invoking this
    /// entry; pilot single-operator-single-FN deployments can pass
    /// a static view directly.
    ///
    /// [`backlog_drain::drain`]: crate::services::offline_sync::backlog_drain::drain
    /// [`RuntimeView`]: crate::services::reconciliation::RuntimeView
    /// [`ReconciliationRuntime`]: crate::services::reconciliation::ReconciliationRuntime
    pub async fn drain_offline_backlog_with<'a>(
        &self,
        fiscal_number: &str,
        deps: &crate::services::reconciliation::RuntimeView<'a>,
    ) -> Result<crate::services::offline_sync::backlog_drain::DrainSummary, BootError> {
        self.drain_under_reconcile_mutex(
            fiscal_number,
            deps,
            None,
            crate::services::offline_sync::backlog_drain::SkipRows::Every,
        )
        .await
        .map(|summary| summary.unwrap_or_else(|| Self::no_drain_ran(fiscal_number)))
    }

    /// The summary of a drain that did not run because of a suspicion about the registration.
    fn no_drain_ran(
        fiscal_number: &str,
    ) -> crate::services::offline_sync::backlog_drain::DrainSummary {
        crate::services::offline_sync::backlog_drain::DrainSummary::new(
            fiscal_number.to_string(),
            0,
        )
    }

    /// The reconcile-mutex / guard minting shared by the explicit entry
    /// ([`Self::drain_offline_backlog_with`] → `backlog_drain::drain`, every
    /// skip recorded) and the scheduled one
    /// ([`Self::drain_offline_backlog_scheduled`] →
    /// `backlog_drain::drain_on_schedule`, the same skip not recorded twice
    /// in a row for a register).
    ///
    /// `None` — no drain ran: the tax service said the register is not registered
    /// (`registration_check::suspicion_stands`). The drain mints the session's END past the write
    /// path's guard and sends, so it asks here. Under the reconcile mutex, without which no reading
    /// is recorded. The supervisor's drain does not come this far under a suspicion: it takes the
    /// register back offline first (`supervisor::drain_register`).
    async fn drain_under_reconcile_mutex<'a>(
        &self,
        fiscal_number: &str,
        deps: &crate::services::reconciliation::RuntimeView<'a>,
        keys: Option<&crate::runtime::bindings::OperatorBindings>,
        skip_rows: crate::services::offline_sync::backlog_drain::SkipRows,
    ) -> Result<Option<crate::services::offline_sync::backlog_drain::DrainSummary>, BootError> {
        use crate::services::offline_sync::backlog_drain::{self, SkipRows};
        let watched = self.watch_registration(fiscal_number, deps.dps);
        let deps = &deps.through(&watched);
        // NIT-C7-R1 hardening (2026-05-21): mint the W2 lock-token from
        // the App reconcile mutex.  Token lifetime ties to the
        // MutexGuard — dropping the token releases the mutex.  Drain
        // requires the token in its signature so direct callers cannot
        // bypass the App-level serialization (symmetric to
        // `boot_phase::run_boot_reconciliation` gating).
        //
        // M1 review item 5 (M1-05/M1-H2 ruling, 2026-06-11) — LOAD-BEARING
        // mode-partition: drain takes `reconcile_mutex`; the online-convergence
        // tick takes the SEPARATE `fn_write_gate` (see
        // `online_convergence::converge_one_doc`).  They reuse the SAME
        // SENT/KVT1 arms (`dispatch_sent_via_probe`, `confirm_drain_doc`) under
        // NON-overlapping locks; correctness rests on the mode-partition
        // (drain ⇒ `GoingOnline`, convergence ⇒ `Online`, mutually exclusive)
        // + per-row CAS, NOT a shared lock.  Unifying both under `fn_gate`
        // (fn_gate.rs forward-contract #4) is DEFERRED to A2.4 integration.
        let mutex_guard = self.inner.reconcile_mutex.lock().await;
        let recon_guard =
            crate::services::reconciliation::ReconcileGuard::from_app_mutex(mutex_guard);
        if crate::services::registration_check::suspicion_stands(self.db(), fiscal_number)
            .await
            .map_err(BootError::Database)?
        {
            return Ok(None);
        }
        let summary = match skip_rows {
            SkipRows::Every => {
                backlog_drain::drain(&recon_guard, self.db(), deps, fiscal_number).await
            }
            SkipRows::NotRepeated => {
                let signers = keys.map(|keys| backlog_drain::DrainSigners { app: self, keys });
                backlog_drain::drain_on_schedule(
                    &recon_guard,
                    self.db(),
                    deps,
                    signers,
                    fiscal_number,
                )
                .await
            }
        };
        summary.map(Some)
    }

    /// **M3b W12 Post-Closure Hardening Phase 4 / REC-2 (2026-05-24)** —
    /// scheduled drain entry з per-FN exponential backoff gating.
    /// Wraps [`drain_offline_backlog_with`] з:
    /// 1. Pre-call: check backoff window for `fiscal_number` — if
    ///    `Instant::now() < state.next_eligible` → return
    ///    `ScheduledDrainOutcome::SkippedBackoff { next_eligible }`
    ///    без invoking drain (saves DPS wire-call + log noise).  One
    ///    exception (bd `PRRO_GATE-65ft`): a register our own interrupt
    ///    sent `OFFLINE` and somebody has moved to `GOING_ONLINE` since is
    ///    drained ONCE inside the window — it must not rest where every
    ///    sale is refused with nobody allowed to drain it
    ///    ([`Self::take_moved_since_interrupt`]).
    /// 2. Post-call: inspect [`DrainSummary`] для Hold-class outcomes
    ///    (held_at_kvt1 + held_at_sent + er_redrive_queued > 0, or the
    ///    drain looked and may send nothing) — if
    ///    yes, transition backoff state via `backoff::on_hold` (counter
    ///    increment + push next_eligible).  Else (Acked / drain
    ///    advance / no-op) → `backoff::on_advance` (reset counter +
    ///    immediate eligibility).  A register not `GOING_ONLINE` ran no
    ///    drain → the backoff state is left as it is.
    ///
    /// Backoff schedule per [`backoff::compute_backoff_window`]:
    /// `min(2^consecutive_holds * 30s, 30min)`.  Cap protects from
    /// runaway scheduling; per-FN isolation prevents global Circuit
    /// Breaker anti-pattern (memory `feedback_offline_transition_
    /// strategy`).
    ///
    /// Caller (M3+ runtime ticker / supervisor) invokes this on the
    /// scheduled drain interval; backoff transparently filters out
    /// wasted retries on persistently-Hold-ing FNs.
    ///
    /// [`DrainSummary`]: crate::services::offline_sync::backlog_drain::DrainSummary
    pub async fn drain_offline_backlog_scheduled<'a>(
        &self,
        fiscal_number: &str,
        deps: &crate::services::reconciliation::RuntimeView<'a>,
    ) -> Result<ScheduledDrainOutcome, BootError> {
        self.drain_scheduled(fiscal_number, deps, None).await
    }

    /// [`Self::drain_offline_backlog_scheduled`] handed the register's keys (`keys`, the binding
    /// `deps` was built from) — the supervisor's entry. With them the drain looks before it sends
    /// and may re-chain and re-sign the undelivered tail, each document with the key of the cashier
    /// who signed it (`backlog_drain::DrainSigners`); everything else is the same.
    pub async fn drain_offline_backlog_scheduled_with_keys<'a>(
        &self,
        fiscal_number: &str,
        deps: &crate::services::reconciliation::RuntimeView<'a>,
        keys: &crate::runtime::bindings::OperatorBindings,
    ) -> Result<ScheduledDrainOutcome, BootError> {
        self.drain_scheduled(fiscal_number, deps, Some(keys)).await
    }

    /// The one body of the two scheduled entries above.
    async fn drain_scheduled<'a>(
        &self,
        fiscal_number: &str,
        deps: &crate::services::reconciliation::RuntimeView<'a>,
        keys: Option<&crate::runtime::bindings::OperatorBindings>,
    ) -> Result<ScheduledDrainOutcome, BootError> {
        use crate::services::offline_sync::backoff;
        use std::time::Instant;

        let now = Instant::now();
        // Pre-call backoff check: short-held lock during HashMap read.
        let window_until = {
            let map = self.inner.backoff_state.lock().await;
            backoff::check_eligibility(&map, fiscal_number, now)
        };
        match window_until {
            Some(until) => {
                if !self.take_moved_since_interrupt(fiscal_number).await? {
                    return Ok(ScheduledDrainOutcome::SkippedBackoff {
                        next_eligible: until,
                    });
                }
            }
            // A run in its own time: the interrupt before it is over. Left in the set, it would let
            // the NEXT window — a hold's of this very run — be passed over once.
            None => {
                self.inner
                    .interrupted_offline
                    .lock()
                    .await
                    .remove(fiscal_number);
            }
        }

        // Run drain (W2 mutex acquired inside drain_under_reconcile_mutex) — the
        // scheduled form: the same skip row is not recorded twice in a row.
        let Some(summary) = self
            .drain_under_reconcile_mutex(
                fiscal_number,
                deps,
                keys,
                crate::services::offline_sync::backlog_drain::SkipRows::NotRepeated,
            )
            .await?
        else {
            // No drain ran: the back-off state is left as it is, like a tick the mode gate skipped.
            return Ok(ScheduledDrainOutcome::Ran(Self::no_drain_ran(
                fiscal_number,
            )));
        };

        // Post-call backoff state update based on summary shape. A tick the mode gate skipped ran no
        // drain: the state stays exactly as it is. (Reset by it, an OFFLINE register between two
        // failed drains would lose its count every time its window passed.)
        if summary.not_going_online() {
            return Ok(ScheduledDrainOutcome::Ran(summary));
        }
        let any_hold = summary.held_at_kvt1() > 0
            || summary.held_at_sent() > 0
            || summary.er_redrive_queued() > 0
            // Looked before the first send and may send nothing: a failed tick too.
            || summary.nothing_may_be_sent();
        {
            let now_post = Instant::now();
            let mut map = self.inner.backoff_state.lock().await;
            let entry = map
                .entry(fiscal_number.to_string())
                .or_insert_with(|| backoff::BackoffState::fresh(now_post));
            if any_hold {
                backoff::on_hold(entry, now_post);
            } else {
                backoff::on_advance(entry, now_post);
            }
        }

        Ok(ScheduledDrainOutcome::Ran(summary))
    }

    /// bd `PRRO_GATE-65ft` — asked only of a scheduled drain its back-off window would skip: did
    /// our own interrupt send `fiscal_number` `OFFLINE`, and has somebody moved it to
    /// `GOING_ONLINE` since (a person's "go online", a hold's completion — whoever wrote the row;
    /// the probe never does inside the window)? `true` uses the mark up: one drain per
    /// interrupt. The mark is read BEFORE the mode: it is set after the interrupt's transaction, so
    /// a `GOING_ONLINE` read here is a move made after the interrupt, never the mode before it.
    /// One pool read, outside any transaction; none for a register without the mark.
    async fn take_moved_since_interrupt(&self, fiscal_number: &str) -> Result<bool, BootError> {
        if !self
            .inner
            .interrupted_offline
            .lock()
            .await
            .contains(fiscal_number)
        {
            return Ok(false);
        }
        let node = crate::db::repositories::node_state::get(self.db(), fiscal_number)
            .await
            .map_err(BootError::Database)?;
        if node.map(|n| n.mode) != Some(crate::db::models::enums::NodeMode::GoingOnline) {
            return Ok(false);
        }
        Ok(self
            .inner
            .interrupted_offline
            .lock()
            .await
            .remove(fiscal_number))
    }

    /// B1 v1 — run one online-convergence tick for `fiscal_number` UNDER the A4
    /// per-FN write-path gate.  Holding [`Self::acquire_fn_gate`] across the
    /// whole tick serialises it against the live inline fiscalize for that FN
    /// (invariant #2 — executes the A4 forward contract documented on
    /// `acquire_fn_gate`).  The reused arms' wire calls run under the gate,
    /// which is fine: the gate is a `tokio::sync::Mutex`, NOT a SQL transaction,
    /// so invariant #1 (no wire/crypto inside a `with_immediate`) is untouched
    /// — the arms keep their `last_chk` calls strictly between committed
    /// envelopes.
    pub async fn converge_online_for_fn<'a>(
        &self,
        fiscal_number: &str,
        view: &crate::services::reconciliation::RuntimeView<'a>,
    ) -> anyhow::Result<crate::services::reconciliation::online_convergence::TickSummary> {
        let _gate = self.acquire_fn_gate(fiscal_number).await;
        let watched = self.watch_registration(fiscal_number, view.dps);
        crate::services::reconciliation::online_convergence::run_tick_for_fn(
            self.db(),
            &view.through(&watched),
            fiscal_number,
        )
        .await
    }

    /// bd `PRRO_GATE-6bj` step 2 — one held-send resolution attempt for `fiscal_number` UNDER the A4
    /// per-FN write-path gate, the same way [`Self::converge_online_for_fn`] takes it: the probe,
    /// the `Accepted` completion and the convergence of that document all run while no sale of the
    /// register can land in between. The gate is a `tokio::sync::Mutex`, not a SQL transaction, so
    /// the `lastChk` calls stay outside every `with_immediate` (invariant #1). Shared by the
    /// supervisor's held-probe loop and `prro admin check-held`.
    pub async fn resolve_held_for_fn<'a>(
        &self,
        fiscal_number: &str,
        view: &crate::services::reconciliation::RuntimeView<'a>,
    ) -> anyhow::Result<Option<crate::services::reconciliation::held_resolution::HeldResolution>>
    {
        let _gate = self.acquire_fn_gate(fiscal_number).await;
        // The hold of a register the tax service no longer holds is for ever: nothing resolves it.
        if crate::services::deregistered::is_deregistered(self.db(), fiscal_number).await? {
            return Ok(None);
        }
        let watched = self.watch_registration(fiscal_number, view.dps);
        crate::services::reconciliation::held_resolution::resolve_held_for_fn(
            self.db(),
            &view.through(&watched),
            fiscal_number,
        )
        .await
    }

    /// bd `PRRO_GATE-e69` step 3 — the supervisor's interrupt of a drain
    /// (`offline_sync::drain_interrupt::interrupt`), ALWAYS under the register's write lease
    /// (review round R2: a sale's offline gates run before its acquire, under the lease, and rely
    /// on nothing moving the register INTO `OFFLINE` meanwhile). For the drain's report also
    /// under the App reconcile mutex the drain runs under, taken FIRST — the one order: no path
    /// takes the reconcile mutex while holding a register's lease (the mutex is taken only by the
    /// boot reconciliation, `bring_up_fn` (before the reload takes any lease), the drain entries
    /// and here). No wire call. An interrupt carried out marks the register for
    /// [`Self::take_moved_since_interrupt`], whatever its cause, still under the lease.
    pub async fn interrupt_drain(
        &self,
        fiscal_number: &str,
        cause: crate::services::offline_sync::drain_interrupt::Cause,
    ) -> anyhow::Result<
        Result<
            crate::services::offline_sync::drain_interrupt::Interrupted,
            crate::services::offline_sync::drain_interrupt::NotInterrupted,
        >,
    > {
        use crate::services::offline_sync::drain_interrupt::{self, Cause};
        let _recon = match cause {
            Cause::LastChkUnreachable
            | Cause::AnswerBehind
            | Cause::NothingMayBeSent
            | Cause::NotRegistered => Some(self.inner.reconcile_mutex.lock().await),
            Cause::HeldLastChkUnreachable | Cause::HeldConnectionDown => None,
        };
        let _gate = self.acquire_fn_gate(fiscal_number).await;
        // Over a resting ONLINE document the register is moved by its own entry (bd
        // `PRRO_GATE-hdgz`): there may be no offline session yet, and it must be allowed offline.
        let over_an_online_document = cause == Cause::HeldLastChkUnreachable
            && drain_interrupt::online_hold_rests(self.db(), fiscal_number).await?;
        let outcome = if over_an_online_document {
            drain_interrupt::sell_over_online_hold(
                self.db(),
                &crate::services::time_budget::SystemClock,
                self.config().offline.enforcement_toggles(),
                fiscal_number,
                cause,
            )
            .await?
        } else {
            drain_interrupt::interrupt(self.db(), fiscal_number, cause).await?
        };
        if outcome.is_ok() {
            self.inner
                .interrupted_offline
                .lock()
                .await
                .insert(fiscal_number.to_string());
        }
        Ok(outcome)
    }

    /// Integration tests: `elapsed` passes for `fiscal_number`'s drain back-off — its next
    /// eligible moment moves `elapsed` earlier (the held count is kept), as if that much time had
    /// gone by. Nothing else of the App is touched.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn advance_drain_backoff_for_testing(
        &self,
        fiscal_number: &str,
        elapsed: std::time::Duration,
    ) {
        let mut map = self.inner.backoff_state.lock().await;
        if let Some(state) = map.get_mut(fiscal_number) {
            if let Some(earlier) = state.next_eligible.checked_sub(elapsed) {
                state.next_eligible = earlier;
            }
        }
    }

    /// bd `PRRO_GATE-e69` step 3, review round R3 — is `fiscal_number`'s scheduled drain due
    /// (no back-off window open: [`Self::drain_offline_backlog_scheduled`] would run it now)? The
    /// supervisor's return-online probe tick leaves a register alone while it is not: leaving
    /// `OFFLINE` (where it sells) for `GOING_ONLINE` (where it does not) is of no use before the
    /// drain may run. One read of the back-off state; nothing written.
    pub async fn drain_due(&self, fiscal_number: &str) -> bool {
        let map = self.inner.backoff_state.lock().await;
        crate::services::offline_sync::backoff::check_eligibility(
            &map,
            fiscal_number,
            std::time::Instant::now(),
        )
        .is_none()
    }

    /// T3 (RULING 3.4) — the UNCONDITIONAL shift-limit auto-Z for one FN.
    ///
    /// Reads the 24h shift budget against the injected `clock` (the SAME seam the
    /// admission gate + all budgets use). When the open shift has reached the
    /// boundary, makes a DURABLE Z attempt REGARDLESS of any enforcement toggle:
    /// a synthetic `Z_REPORT` inbox row is minted (deterministic idempotency key
    /// for crash-safety) and driven through the real write path
    /// (`inline::run` → `run_z_dispatch`) under the held FN lease — so an ONLINE
    /// shift gets the normal Z dispatch and an OFFLINE shift gets the Pattern-C
    /// local Z (the T2 close-reserve guarantees a code), and a Z FAILURE routes
    /// through the existing Z failure paths (edges 4/12 → RequiresManual
    /// Reconciliation), NEVER silent continuation (RULING 3.4).
    ///
    /// Returns the [`AutoZOutcome`]: `NotDue` (under 24h / no closable shift),
    /// `Issued` (the Z reached OFFLINE_LOCAL_ACK / ACK), or `Escalated` (the Z
    /// attempt failed and the FN was escalated / left for recovery — durable, not
    /// silent). Idempotent: a re-tick after a successful Z sees the shift closed →
    /// `NotDue`; a re-tick with the Z still resting resolves the existing row.
    pub async fn auto_z_close_over_limit_for_fn(
        &self,
        fiscal_number: &str,
        clock: &dyn crate::services::time_budget::Clock,
        view: &crate::services::reconciliation::RuntimeView<'_>,
    ) -> anyhow::Result<crate::services::write_path::AutoZOutcome> {
        let gate = self.acquire_fn_gate(fiscal_number).await;
        crate::services::write_path::run_auto_z_if_over_limit(
            self.db(),
            self.db_secure(),
            &self.watch_registration(fiscal_number, view.dps),
            view.signing_ctx,
            view.fn_sign,
            &gate,
            fiscal_number,
            clock,
            self.unsettled_codes(),
        )
        .await
    }

    pub fn config(&self) -> &AppConfig {
        &self.inner.config
    }

    pub fn db(&self) -> &SqlitePool {
        &self.inner.db
    }

    /// W2 / HIGH-AUDIT-01 — handle to the **secure** SQLite pool
    /// (holds only the `operators` table; physically isolated from
    /// `db`).  Used by the admin CLI's `add-operator` command and,
    /// in W7, by the supervisor that builds
    /// [`crate::runtime::bindings::BindingsRegistry`] at startup.
    /// Production code MUST NOT mix this pool with `db` in a single
    /// `with_immediate` envelope (cross-DB transactions are not a
    /// thing in SQLite).
    pub fn db_secure(&self) -> &SqlitePool {
        &self.inner.db_secure
    }

    /// M3b W8b — App-owned return-online probe wiring seam.
    ///
    /// Spawns the periodic return-online probe loop bound to this
    /// App's pool + config.  This is the **App runtime boundary**:
    /// composition root supplies the transport channel + per-FN
    /// signer blobs via [`ReturnOnlineProbeDeps`]; App owns
    /// enumeration, clamp/audit, and lifecycle.
    ///
    /// Composed responsibilities (W8b deliverables):
    /// 1. Read `self.config().offline.clamped_probe_interval_seconds()`.
    /// 2. Emit `RETURN_ONLINE_PROBE_INTERVAL_CLAMPED` WARN audit when
    ///    the operator-supplied value was outside `[5, 3600]`.
    /// 3. Enumerate **ALL** configured FNs via
    ///    `fiscal_number_config::list_all` (NOT only
    ///    `(Offline | GoingOffline)` — the tick-level skip in the W8a
    ///    primitive filters `Online` / `GoingOnline` cheaply BEFORE
    ///    the wire call, and a boot-time mode filter would orphan
    ///    FNs that start `Online` and later transition to `Offline`).
    /// 4. Join each enumerated FN with `deps.fn_signs`.  FNs present
    ///    in `fiscal_number_config` but absent from `fn_signs` emit
    ///    a `RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER` WARN audit
    ///    and are excluded from `Vec<ProbeSpec>`; the loop spawns
    ///    with the surviving FNs only.  Graceful skip (NOT fail-fast)
    ///    keeps the probe multi-FN-resilient against single-FN
    ///    config drift.
    /// 5. Spawn the W8a primitive `spawn_probe_loop` with
    ///    `Arc::new(self.db().clone())` (sqlx::SqlitePool is itself
    ///    internally Arc-shared; double-wrap is harmless — primitive
    ///    signature cleanup is out of W8b scope).
    /// 6. Return the `JoinHandle`.  Caller owns the
    ///    `watch::Sender<bool>` (built outside) and the
    ///    `JoinHandle`; App does NOT track either.
    ///
    /// **Production wiring intentionally deferred.**  M1 `main.rs`
    /// remains idle.  The first production caller of this method is
    /// a future runtime-composition task where the concrete DPS
    /// channel (and any future channel router) is constructed.
    /// This separation lets W8b ship the App-side seam without
    /// committing to a specific DPS transport implementation; the
    /// project's planned two-channel DPS architecture (direct DPS +
    /// WebCheck-compatible channel) is unaffected by this method's
    /// shape.
    ///
    /// Errors: DB-level only (`fiscal_number_config::list_all` failure
    /// or audit-append failure).  Wrapped in `anyhow::Error` because
    /// the failure modes are heterogeneous and not part of
    /// [`BootError`].
    ///
    /// Empty FN list: spawns the loop with an empty
    /// `Vec<ProbeSpec>`.  The loop ticks but does no per-FN work;
    /// cost is one `tokio::time::interval`.  Avoids changing the
    /// return type to `Option<JoinHandle>` for the cold-boot case.
    pub async fn spawn_return_online_probe(
        &self,
        deps: crate::services::offline_sync::return_online_probe::ReturnOnlineProbeDeps,
        shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        use crate::config::{PROBE_INTERVAL_MAX_SECONDS, PROBE_INTERVAL_MIN_SECONDS};
        use crate::db::models::enums::Severity;
        use crate::db::repositories::{audit_log, fiscal_number_config};
        use crate::services::offline_sync::return_online_probe::{self, ProbeSpec};

        let pool = self.db();

        // (1) Clamp interval + WARN audit if operator-supplied value
        //     was outside the safe bounds.  Audit payload carries both
        //     raw and clamped values so operators can diagnose the
        //     misconfiguration source.  entity_type = "app",
        //     entity_id = "" — app-wide config event, not FN-scoped.
        let (clamped_seconds, was_clamped) =
            self.inner.config.offline.clamped_probe_interval_seconds();
        if was_clamped {
            let raw = self
                .inner
                .config
                .offline
                .return_online_probe_interval_seconds;
            let payload = serde_json::json!({
                "raw_seconds": raw,
                "clamped_seconds": clamped_seconds,
                "min_seconds": PROBE_INTERVAL_MIN_SECONDS,
                "max_seconds": PROBE_INTERVAL_MAX_SECONDS,
            });
            audit_log::append(
                pool,
                "app",
                "",
                "RETURN_ONLINE_PROBE_INTERVAL_CLAMPED",
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
        }

        // (2) Enumerate ALL configured FNs.  Boot-time mode filter
        //     would orphan late `Online -> Offline` transitions; the
        //     tick-level skip filters `Online` / `GoingOnline`
        //     cheaply.  See module-level doc on the W8a primitive.
        let fns = fiscal_number_config::list_all(pool).await?;

        // (3) Join with `deps.fn_signs`; emit WARN audit + skip per
        //     FN missing a signer blob.  Anchor the audit on
        //     `fiscal_number_config` (config-layer drift, not runtime
        //     mode drift — see W8b operator decision).
        let mut specs: Vec<ProbeSpec> = Vec::with_capacity(fns.len());
        for fn_cfg in &fns {
            match deps.fn_signs.get(&fn_cfg.fiscal_number) {
                Some(fn_sign) => {
                    specs.push(ProbeSpec {
                        fiscal_number: fn_cfg.fiscal_number.clone(),
                        fn_sign: fn_sign.clone(),
                    });
                }
                None => {
                    let payload = serde_json::json!({
                        "fiscal_number": &fn_cfg.fiscal_number,
                        "reason": "missing_fn_sign",
                        "configured_fn": true,
                    });
                    audit_log::append(
                        pool,
                        "fiscal_number_config",
                        &fn_cfg.fiscal_number,
                        "RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER",
                        Severity::Warning,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                }
            }
        }

        // (4) Spawn the W8a primitive loop.  `Arc::new(self.db().clone())`
        //     — sqlx::SqlitePool is itself internally Arc-shared; the
        //     double-wrap is harmless.  Primitive signature cleanup
        //     (SqlitePool by value instead of Arc<SqlitePool>) is out
        //     of W8b scope; tracked as future cleanup.
        let interval = std::time::Duration::from_secs(clamped_seconds);
        let handle = return_online_probe::spawn_loop(
            std::sync::Arc::new(pool.clone()),
            Some(self.clone()),
            deps.dps,
            specs,
            interval,
            shutdown_rx,
        );
        Ok(handle)
    }
}
