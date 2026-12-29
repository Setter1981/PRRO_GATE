//! W2 — operator-bindings registry.
//!
//! Per `docs/superpowers/plans/2026-05-25-m4-ingress-plan.md` §3 W2:
//! the registry binds one cashier (EDS key + signing context) to each
//! configured `fiscal_number`.  Built once at boot from the secure
//! `operators` table; consulted at runtime by the per-FN supervisor
//! (W7) and reconciliation (`ReconciliationRuntime::with_resolver`).
//!
//! ## Hot-zone discipline
//!
//! Construction is **boot-only** — outside any `with_immediate`
//! transaction.  Invariant #1 is preserved by construction: the only
//! DB writes performed inside `build_from_db` are audit-log appends
//! (one row per skip / failure), each a single short statement against
//! the main pool's autocommit mode, never inside a long-running tx.
//!
//! ## Cross-DB FK runtime check (HIGH-PR90-01)
//!
//! SQLite cannot enforce foreign keys across attached database files,
//! so `operators.fiscal_number` does not have a SQL-level `REFERENCES
//! fiscal_number_config(fiscal_number)` clause.  The compensating
//! check lives here: every loaded operator row's `fiscal_number` is
//! looked up against the main pool's `fiscal_number_config` table;
//! mismatches emit `OPERATOR_ORPHAN_FN` Critical audit and are skipped
//! from the registry.
//!
//! ## Audit event taxonomy
//!
//! | Event | Severity | Fired when |
//! |---|---|---|
//! | `OPERATOR_KEY_LOAD_FAILED` | Critical | EDS key file missing or password wrong |
//! | `OPERATOR_ORPHAN_FN` | Critical | operators row references FN not in fiscal_number_config |
//! | `OPERATOR_NOT_REGISTERED` | Info | configured FN has no active operators row |
//!
//! All three are non-aborting — boot continues; the registry simply
//! lacks the FN.  Handler then returns 503 + `OPERATOR_NOT_REGISTERED`
//! for any request targeting an unregistered FN (W5 surface).

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::db::repositories::operators;
use crate::runtime::coding::Coding;
use crate::services::write_path::stage_sign::SigningContext;
use crate::transports::dps::channel::DpsChannel;
use async_trait::async_trait;
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// Per-FN bindings — `Arc<DpsChannel>` is shared across all entries
/// (one channel for the whole prro instance).
///
/// A register has one PRIMARY operator and any number of additional ones, each with
/// their own key (migration 022). `sign_ctx` is the PRIMARY's: every path that signs
/// without a cashier in hand — boot reconciliation, the drain, the probes, the automatic
/// shift close — keeps using it. A request that names a cashier is signed with that
/// cashier's key, see [`OperatorBindings::signer_for`].
pub struct OperatorBindings {
    pub dps: Arc<dyn DpsChannel>,
    /// The PRIMARY operator's signing context.
    pub sign_ctx: SigningContext,
    /// `operator_id` of the primary.
    primary_operator_id: String,
    /// Loaded keys of the ADDITIONAL operators, by `operator_id`.
    additional: HashMap<String, SigningContext>,
    /// `operator_id` of every ACTIVE operator of this register other than the primary —
    /// including one whose key failed to load. Deciding "is this cashier registered here"
    /// from the loaded keys alone would let a request naming a cashier with a broken key
    /// fall through to somebody else's.
    registered_additional: std::collections::HashSet<String>,
    /// The `operators` row each LOADED key was built from, by `operator_id`: what the
    /// shift-open check compares with the row in force in the database
    /// (`crate::cashier_keys::opener_key_at_shift_open`) — a key renewed or a cashier removed
    /// since this binding was built must not open a shift.
    row_ids: HashMap<String, i64>,
}

/// Why a named cashier cannot sign on a register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignerSelectError {
    /// The named cashier is not an operator of this register — "no such cashier".
    CashierNotRegistered,
    /// The cashier is registered on the register, but their key did not load at start
    /// (see the `OPERATOR_KEY_LOAD_FAILED` audit row).
    CashierKeyUnavailable,
}

impl OperatorBindings {
    /// The soonest end date among the loaded keys of this register's active cashiers (the
    /// primary and the additional ones); `None` when no loaded key carries one. Read-only —
    /// the telemetry report's `key_expires_in_days`.
    pub fn soonest_key_expiry(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        std::iter::once(&self.sign_ctx)
            .chain(self.additional.values())
            .filter_map(|ctx| ctx.session.cert_valid_to())
            .min()
    }

    /// The signing context for a request.
    ///
    /// - no cashier named → the primary's key;
    /// - the primary, or a loaded additional operator, named → that operator's key;
    /// - a registered operator whose key failed to load → [`SignerSelectError::CashierKeyUnavailable`];
    /// - anyone else → [`SignerSelectError::CashierNotRegistered`] ("no such cashier"), on a
    ///   register with one operator exactly as on one with several: the POS sends the
    ///   cashier's INN, and a document attributed to X is never signed with somebody else's
    ///   key (operator ruling 2026-12-06).
    pub fn signer_for(&self, cashier: Option<&str>) -> Result<&SigningContext, SignerSelectError> {
        let Some(cashier) = cashier else {
            return Ok(&self.sign_ctx);
        };
        if cashier == self.primary_operator_id {
            return Ok(&self.sign_ctx);
        }
        if let Some(ctx) = self.additional.get(cashier) {
            return Ok(ctx);
        }
        if self.registered_additional.contains(cashier) {
            return Err(SignerSelectError::CashierKeyUnavailable);
        }
        Err(SignerSelectError::CashierNotRegistered)
    }

    /// Every operator of this register whose key is loaded — the primary first — with the
    /// DER of their certificate: what the tax service's operator list is matched against
    /// when the cashiers' roles are refreshed (`services::cashier_roles`).
    pub fn loaded_operator_certs(&self) -> Vec<(String, Vec<u8>)> {
        let mut out = vec![(
            self.primary_operator_id.clone(),
            self.sign_ctx.session.cert_der().to_vec(),
        )];
        let mut additional: Vec<_> = self.additional.iter().collect();
        additional.sort_by(|a, b| a.0.cmp(b.0));
        out.extend(
            additional
                .into_iter()
                .map(|(id, ctx)| (id.clone(), ctx.session.cert_der().to_vec())),
        );
        out
    }

    /// `operator_id` of the register's primary operator. The cashier's INN — PII: audit
    /// payloads only, never a log line.
    pub fn primary_operator_id(&self) -> &str {
        &self.primary_operator_id
    }

    /// How many operators of this register have a loaded key (the primary included).
    pub fn loaded_operator_count(&self) -> usize {
        1 + self.additional.len()
    }

    /// The `operators` row the loaded key of `operator_id` was built from; `None` — no key
    /// of this cashier is loaded here.
    pub fn operator_row_id(&self, operator_id: &str) -> Option<i64> {
        self.row_ids.get(operator_id).copied()
    }
}

/// The keys loaded for one register while the registry is being built.
#[derive(Default)]
struct LoadedFn {
    primary: Option<(String, SigningContext)>,
    additional: HashMap<String, SigningContext>,
    row_ids: HashMap<String, i64>,
}

/// Boot-built read-only registry.  Keyed by `fiscal_number`.
pub struct BindingsRegistry {
    // Shared, so that a registry built later can keep a register's binding as it was
    // (`kept_from`); a binding is never edited once its registry is built.
    inner: HashMap<String, Arc<OperatorBindings>>,
    /// The tax-service address each register talks to, where it is known: the main one,
    /// and the registers that talk to another (the TEST registers of a gateway whose main
    /// address is a production one).
    main_endpoint: Option<String>,
    other_endpoints: HashMap<String, String>,
}

impl BindingsRegistry {
    /// Lookup binding for a fiscal_number.  Returns `None` for any FN
    /// that was not registered, key-failed, orphaned, or otherwise
    /// skipped during boot.  Callers MUST treat `None` as "respond
    /// 503 OPERATOR_NOT_REGISTERED" rather than panicking.
    /// Record the address the registers' channel talks to.
    pub fn with_main_endpoint(mut self, endpoint: &str) -> Self {
        self.main_endpoint = Some(endpoint.to_string());
        self
    }

    /// Give `fiscal_numbers` their own tax-service channel, at `endpoint` — the TEST
    /// registers of a gateway whose main address is a production one. A register in the
    /// list that has no binding (no key loaded) only has its address recorded.
    pub fn with_route_for(
        mut self,
        fiscal_numbers: &[String],
        dps: Arc<dyn DpsChannel>,
        endpoint: &str,
    ) -> Self {
        for fiscal_number in fiscal_numbers {
            // Unshared while the registry is being built, so it can still be given its
            // channel.
            if let Some(binding) = self.inner.get_mut(fiscal_number).and_then(Arc::get_mut) {
                binding.dps = Arc::clone(&dps);
            }
            self.other_endpoints
                .insert(fiscal_number.clone(), endpoint.to_string());
        }
        self
    }

    /// The tax-service address `fn_id` talks to, when known.
    pub fn endpoint_of(&self, fn_id: &str) -> Option<&str> {
        self.other_endpoints
            .get(fn_id)
            .or(self.main_endpoint.as_ref())
            .map(String::as_str)
    }

    pub fn get(&self, fn_id: &str) -> Option<&OperatorBindings> {
        self.inner.get(fn_id).map(|binding| binding.as_ref())
    }

    /// This registry with the bindings of `keep` taken from `old` exactly as they are there
    /// (a register `old` does not have is simply not kept), and without the registers of
    /// `leave_out`. What a registry built while the service runs is turned into before it
    /// is published: a register whose change may not take effect yet keeps serving with
    /// what it had (`runtime::registry_reload`).
    pub fn kept_from(
        mut self,
        old: &BindingsRegistry,
        keep: &[String],
        leave_out: &[String],
    ) -> Self {
        for fiscal_number in keep {
            if let Some(binding) = old.inner.get(fiscal_number) {
                self.inner
                    .insert(fiscal_number.clone(), Arc::clone(binding));
            }
        }
        for fiscal_number in leave_out {
            self.inner.remove(fiscal_number);
        }
        self
    }

    /// This registry with only the registers of `registers`. What the service starts with:
    /// the registers of its start set. One added to the tables after that set was read is
    /// not bound here — the watch loop binds it when it brings the register up
    /// (`runtime::registry_reload`), never around its boot work.
    pub fn only(mut self, registers: &std::collections::HashSet<String>) -> Self {
        self.inner
            .retain(|fiscal_number, _| registers.contains(fiscal_number));
        self
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn fns(&self) -> impl Iterator<Item = &str> {
        self.inner.keys().map(|s| s.as_str())
    }
}

/// Failure modes from a key-load attempt.  The variants are exposed
/// (not opaque) so [`BindingsRegistry::build_from_db`] can branch on
/// them when emitting the `reason` field of the
/// `OPERATOR_KEY_LOAD_FAILED` audit event.
#[derive(Debug, Error)]
pub enum KeyLoadFailure {
    #[error("key file not found at {0}")]
    FileNotFound(PathBuf),
    #[error("wrong password for key file {0}")]
    WrongPassword(PathBuf),
    #[error("other key load error: {0}")]
    Other(String),
}

impl KeyLoadFailure {
    /// Stable audit-friendly reason tag — used as the `reason` field
    /// of the `OPERATOR_KEY_LOAD_FAILED` event payload.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::FileNotFound(_) => "FileNotFound",
            Self::WrongPassword(_) => "WrongPassword",
            Self::Other(_) => "Other",
        }
    }
}

/// Loader for cashier EDS keys.  Production impl reads the
/// `.dat`/`.jks` carrier at `key_path` and decrypts with `password`;
/// tests inject a stub returning a deterministic [`SigningContext`].
/// The seam exists so the W2 boot orchestration can land before the
/// production loader (M5 crypto wiring task) is finished.
///
/// # Secret-material discipline (M5 implementor MUST read)
///
/// The `password` parameter arrives as a borrowed `&[u8]` slice that
/// points into a [`Zeroizing<Vec<u8>>`] owned by [`BindingsRegistry::
/// build_from_db`] — the caller wipes the underlying buffer on drop
/// (PR-B audit Round 2 R2-4 closure).  Implementations MUST honor the
/// zeroize discipline at the trait boundary:
///
///   1. **Do NOT clone the slice into a plain `Vec<u8>` / `String`
///      / `Cow<[u8]>` / any other un-zeroized heap buffer.**  Such a
///      copy survives past `load` return without the wipe guarantee,
///      leaving the cashier password recoverable in freed heap pages.
///   2. If a temporary owned copy is unavoidable (e.g., the underlying
///      crypto library requires `Vec<u8>` by value), wrap it
///      immediately in [`zeroize::Zeroizing::new`] so Drop wipes it.
///   3. The returned [`SigningContext`] MUST NOT retain the plaintext
///      password — it should derive the signing key (or a key handle)
///      and discard the password before returning.
///
/// External audit Round 2 R2-4 explicitly flagged the trait boundary
/// as the weakest link in the password chain; this doc-block is the
/// load-bearing reminder for the M5 implementor.
///
/// # `operator_id`
///
/// `operator_id` is the authoritative cashier identity (the cashier's INN
/// / ІПН) from the secure `operators` row.  It is **PII** — the impl MUST
/// NOT log it to process logs (journald/Loki); it may land only in the
/// `audit_log`.  The production loader threads it verbatim into the
/// returned `SigningContext`'s `SigningSession` (no placeholder/fallback)
/// so a downstream consumer never gets a silently-wrong value.
#[async_trait]
pub trait OperatorKeyLoader: Send + Sync {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure>;
}

impl BindingsRegistry {
    /// Build the registry from the secure DB + main DB cross-check.
    ///
    /// Steps (in order):
    ///
    ///   1. Load all `is_active = 1` operator rows from `pool_secure`.
    ///   2. Load all `fiscal_number_config.fiscal_number` rows from
    ///      `pool_main` into a `HashSet` — this set is both the
    ///      cross-DB FK check (step 3a) AND the authoritative list of
    ///      FNs that MUST have an operators row (step 4).  Callers
    ///      do not pass the configured list separately; the main DB
    ///      is the sole source of truth so caller-DB drift is impossible.
    ///   3. For each operator row:
    ///      a. If `fiscal_number` not in the FK set → emit
    ///      `OPERATOR_ORPHAN_FN` Critical audit + skip.
    ///      b. Decode `key_pass_enc` via [`Coding::decode`]; on empty
    ///      → emit `OPERATOR_KEY_LOAD_FAILED` Critical with
    ///      `reason="EmptyEncoded"` + skip.
    ///      c. Call `loader.load(&operator_id, &key_path, &password)`.  On
    ///      [`KeyLoadFailure`] → emit `OPERATOR_KEY_LOAD_FAILED`
    ///      Critical with `reason=<variant>` + skip.
    ///      d. On success → insert into registry.
    ///   4. For each FN in `main_fns` that ended up without a registry
    ///      entry: emit `OPERATOR_NOT_REGISTERED` Info audit.
    ///
    /// Returns `Ok(Self)` even if every operator failed — the empty
    /// registry is operationally valid (every handler will 503).
    /// Returns `Err` only on hard infrastructure errors (DB
    /// unreachable, etc.) where boot cannot continue.
    pub async fn build_from_db(
        pool_secure: &SqlitePool,
        pool_main: &SqlitePool,
        dps: Arc<dyn DpsChannel>,
        loader: &dyn OperatorKeyLoader,
    ) -> anyhow::Result<Self> {
        let rows = operators::list_all(pool_secure).await?;
        let active_rows: Vec<_> = rows.into_iter().filter(|r| r.is_active).collect();

        // Cross-DB FK set: every FN that exists in main's
        // fiscal_number_config.  An operators row whose fiscal_number
        // is NOT here is an orphan.
        let main_fns: std::collections::HashSet<String> =
            sqlx::query("SELECT fiscal_number FROM fiscal_number_config")
                .fetch_all(pool_main)
                .await?
                .into_iter()
                .map(|r| r.get::<String, _>("fiscal_number"))
                .collect();

        let mut inner: HashMap<String, Arc<OperatorBindings>> = HashMap::new();
        // Keys are loaded row by row and assembled into per-register bindings afterwards:
        // a register is bound only if its PRIMARY's key loaded.
        let mut loaded: HashMap<String, LoadedFn> = HashMap::new();
        // Every ACTIVE additional operator per register, loaded or not (see
        // `OperatorBindings::registered_additional`).
        let mut registered_additional: HashMap<String, std::collections::HashSet<String>> =
            HashMap::new();
        for row in &active_rows {
            if !row.is_primary {
                registered_additional
                    .entry(row.fiscal_number.clone())
                    .or_default()
                    .insert(row.operator_id.clone());
            }
        }

        let total_active = active_rows.len();
        let mut skipped_orphan: usize = 0;
        let mut skipped_keyload: usize = 0;

        for row in active_rows {
            // Step 3a — cross-DB FK check.
            //
            // The log lines here are INFO: the audit row beside each is its one entry in the
            // problem journal.
            //
            // PII discipline: a `tracing` line MUST NOT include the raw
            // `operator_id` field.  In the UA PRRO domain `operator_id`
            // is the cashier's INN (Identification Tax Number) — Personal
            // Identifiable Information under Ukrainian privacy law.
            // Process logs (stderr → journald / Loki) are not designed
            // for PII retention, so we log only the surrogate row id +
            // the `fiscal_number` (which is the entity scope key, not
            // personally identifying on its own).  The full payload
            // (including operator_id) still lands in `audit_log`, which
            // IS the appropriate retention surface for that data.
            if !main_fns.contains(&row.fiscal_number) {
                tracing::info!(
                    target: "prro::runtime::bindings",
                    fiscal_number = %row.fiscal_number,
                    operators_row_id = row.id,
                    "OPERATOR_ORPHAN_FN: operators row references FN not in fiscal_number_config; skipping"
                );
                let payload = serde_json::json!({
                    "operator_id": row.operator_id,
                    "key_path": row.key_path,
                })
                .to_string();
                // F3 (2026-05-30): a Critical forensic event whose audit
                // insert FAILS must not be silently swallowed — propagate as a
                // boot failure (DB/disk infra error) so the operator never gets
                // a healthy-looking registry with a missing forensic row.
                audit_log::append(
                    pool_main,
                    "operator",
                    &row.fiscal_number,
                    "OPERATOR_ORPHAN_FN",
                    Severity::Critical,
                    None,
                    Some(&payload),
                )
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "registry: failed to persist Critical OPERATOR_ORPHAN_FN audit for FN {}: {e:?}",
                        row.fiscal_number
                    )
                })?;
                skipped_orphan += 1;
                continue;
            }

            // Step 3b — decode password.
            let password = match Coding::decode(&row.key_pass_enc) {
                Ok(p) => p,
                Err(_) => {
                    tracing::info!(
                        target: "prro::runtime::bindings",
                        fiscal_number = %row.fiscal_number,
                        operators_row_id = row.id,
                        reason = "EmptyEncoded",
                        "OPERATOR_KEY_LOAD_FAILED: empty key_pass_enc BLOB; skipping"
                    );
                    let payload = serde_json::json!({
                        "operator_id": row.operator_id,
                        "key_path": row.key_path,
                        "reason": "EmptyEncoded",
                    })
                    .to_string();
                    // F3 (2026-05-30): propagate a failed Critical audit insert
                    // as a boot failure (see OPERATOR_ORPHAN_FN above).
                    audit_log::append(
                        pool_main,
                        "operator",
                        &row.fiscal_number,
                        "OPERATOR_KEY_LOAD_FAILED",
                        Severity::Critical,
                        None,
                        Some(&payload),
                    )
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "registry: failed to persist Critical OPERATOR_KEY_LOAD_FAILED audit for FN {}: {e:?}",
                            row.fiscal_number
                        )
                    })?;
                    skipped_keyload += 1;
                    continue;
                }
            };

            // Step 3c — call loader.  Pass the authoritative cashier
            // `operator_id` (INN) from the row so it is threaded verbatim
            // into the SigningSession (never a placeholder).
            match loader
                .load(&row.operator_id, Path::new(&row.key_path), &password)
                .await
            {
                Ok(sign_ctx) => {
                    let slot = loaded.entry(row.fiscal_number.clone()).or_default();
                    slot.row_ids.insert(row.operator_id.clone(), row.id);
                    if row.is_primary {
                        slot.primary = Some((row.operator_id.clone(), sign_ctx));
                    } else {
                        slot.additional.insert(row.operator_id.clone(), sign_ctx);
                    }
                }
                Err(e) => {
                    tracing::info!(
                        target: "prro::runtime::bindings",
                        fiscal_number = %row.fiscal_number,
                        operators_row_id = row.id,
                        reason = e.reason(),
                        "OPERATOR_KEY_LOAD_FAILED: loader rejected key; skipping"
                    );
                    let payload = serde_json::json!({
                        "operator_id": row.operator_id,
                        "key_path": row.key_path,
                        "reason": e.reason(),
                    })
                    .to_string();
                    // F3 (2026-05-30): propagate a failed Critical audit insert
                    // as a boot failure (see OPERATOR_ORPHAN_FN above).
                    audit_log::append(
                        pool_main,
                        "operator",
                        &row.fiscal_number,
                        "OPERATOR_KEY_LOAD_FAILED",
                        Severity::Critical,
                        None,
                        Some(&payload),
                    )
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "registry: failed to persist Critical OPERATOR_KEY_LOAD_FAILED audit for FN {}: {e:?}",
                            row.fiscal_number
                        )
                    })?;
                    skipped_keyload += 1;
                }
            }
        }

        // Step 3d — assemble the per-register bindings. A register whose PRIMARY's key did
        // not load gets NO binding, even if additional operators' keys did: an additional
        // operator is never promoted silently (the primary's failure is already in the
        // audit log; the register then shows up as OPERATOR_NOT_REGISTERED below).
        for (fiscal_number, slot) in loaded {
            let LoadedFn {
                primary,
                additional,
                row_ids,
            } = slot;
            match primary {
                Some((primary_operator_id, sign_ctx)) => {
                    inner.insert(
                        fiscal_number.clone(),
                        Arc::new(OperatorBindings {
                            dps: Arc::clone(&dps),
                            sign_ctx,
                            primary_operator_id,
                            additional,
                            registered_additional: registered_additional
                                .remove(&fiscal_number)
                                .unwrap_or_default(),
                            row_ids,
                        }),
                    );
                }
                None => {
                    tracing::info!(
                        target: "prro::runtime::bindings",
                        fiscal_number = %fiscal_number,
                        additional_keys_loaded = additional.len(),
                        "the register's PRIMARY operator has no usable key — the register is \
                         left unbound (an additional operator is never promoted silently)"
                    );
                }
            }
        }

        // Step 4 — emit OPERATOR_NOT_REGISTERED for every FN in
        // fiscal_number_config that ended up without a registry entry
        // (whether by orphan, key-fail, or missing operators row).
        // Iterating over `main_fns` (the authoritative source) instead
        // of a caller-passed list eliminates caller-DB drift.
        let mut not_registered: usize = 0;
        for fn_id in &main_fns {
            if !inner.contains_key(fn_id) {
                // F3 (2026-05-30): OPERATOR_NOT_REGISTERED is Info (a configured
                // FN with no key, no leak) — stays non-fatal, but a failed audit
                // insert is logged rather than silently dropped.
                if let Err(e) = audit_log::append(
                    pool_main,
                    "operator",
                    fn_id,
                    "OPERATOR_NOT_REGISTERED",
                    Severity::Info,
                    None,
                    None,
                )
                .await
                {
                    tracing::warn!(
                        target: "prro::runtime::bindings",
                        fiscal_number = %fn_id,
                        error = ?e,
                        "failed to persist OPERATOR_NOT_REGISTERED audit; continuing"
                    );
                }
                not_registered += 1;
            }
        }

        tracing::info!(
            target: "prro::runtime::bindings",
            registered = inner.len(),
            total_operators_rows = total_active,
            skipped_orphan = skipped_orphan,
            skipped_keyload = skipped_keyload,
            configured_fns_without_operator = not_registered,
            "BindingsRegistry built"
        );

        Ok(Self {
            inner,
            main_endpoint: None,
            other_endpoints: HashMap::new(),
        })
    }
}

/// A view of the registry that can be replaced while the service runs.
///
/// The registry itself stays what it was — built whole, never edited in place. What
/// changes is WHICH registry is current: the write path and the background loops hold a
/// handle and ask it for the current one (once per request, once per tick), so a registry
/// built later (a cashier or a register added without stopping the service) takes effect
/// at the next request and the next tick, and whatever is already in flight finishes with
/// the registry it started with.
#[derive(Clone)]
pub struct RegistryHandle {
    current: tokio::sync::watch::Receiver<Arc<BindingsRegistry>>,
}

impl RegistryHandle {
    /// A handle whose registry never changes — what every caller that builds a registry
    /// once (tests, a service without a reloader) gets.
    pub fn fixed(registry: Arc<BindingsRegistry>) -> Self {
        registry_channel(registry).1
    }

    /// The registry in force now. Cheap; take it once and use that one value for the whole
    /// request or tick.
    pub fn current(&self) -> Arc<BindingsRegistry> {
        Arc::clone(&self.current.borrow())
    }
}

/// The side that replaces the registry.
pub struct RegistryPublisher {
    current: tokio::sync::watch::Sender<Arc<BindingsRegistry>>,
}

impl RegistryPublisher {
    /// Make `registry` the current one for every handle.
    pub fn publish(&self, registry: Arc<BindingsRegistry>) {
        self.current.send_replace(registry);
    }
}

/// A replaceable registry, starting as `initial`: the publisher and a handle (clone it for
/// every reader).
pub fn registry_channel(initial: Arc<BindingsRegistry>) -> (RegistryPublisher, RegistryHandle) {
    let (tx, rx) = tokio::sync::watch::channel(initial);
    (
        RegistryPublisher { current: tx },
        RegistryHandle { current: rx },
    )
}
