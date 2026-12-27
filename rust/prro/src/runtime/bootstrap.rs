//! W4-Z0 piece 7 — per-FN config bootstrap on `add-operator`.
//!
//! Per `docs/superpowers/specs/2026-05-26-w4-z0-config-storage-spec.md`
//! §2.  When `prro admin add-operator` registers a cashier on a
//! brand-new FN, seed the per-FN config tables with WebCheck-style
//! defaults so the FN is immediately usable for fiscal operations
//! without additional admin commands.
//!
//! ## Idempotency
//!
//! `bootstrap_fn_defaults` is safe to call repeatedly: it only CREATES
//! the rows the FN does not have at all.  A row that is there — changed
//! by the operator, or removed by them (`is_active = 0`) — is not
//! touched.  This means:
//!
//!   * Re-running `add-operator` for an FN that already has a cashier
//!     (rotation, additional cashiers) changes no existing row: the
//!     operator's customisations are preserved and a default tax group
//!     or payment form they removed stays removed (W3: until 2026-12-26
//!     it was switched on again, inside an open shift too).
//!   * Switching a removed default on again is the explicit command's
//!     job alone (`prro admin bootstrap-defaults` → [`restore_fn_defaults`],
//!     with the shift closed, audited by name).
//!   * If operator pre-customised a tax-group rate via
//!     `prro admin update-tax-rate` BEFORE registering the first
//!     cashier, that customisation survives the bootstrap call.
//!   * Concurrent races between two `add-operator` invocations for
//!     the same FN (operationally bizarre — admin CLI is operator-
//!     serialised) cannot duplicate rows.
//!
//! ## Why bootstrap on add-operator and not on first-receipt
//!
//! Admin CLI is the operator-controlled boundary where it is safe
//! to do meaningful work (no live fiscal pipeline running).  Doing
//! the bootstrap on first-receipt would mean the receipt path
//! depends on a write transaction to secure.db — violating
//! Invariant #1 (no long write tx in the hot path) and complicating
//! the per-FN supervisor.  Admin-CLI-time bootstrap is the right
//! seam.
//!
//! ## What this does NOT touch
//!
//! `driver_tax_mapping` is per-driver (not per-FN) — bootstrapped
//! at driver registration time, not here.  That seam lives in the
//! listener-startup path (W4 supervisor PR, future worklet).

use sqlx::SqlitePool;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BootstrapError {
    #[error("database error during bootstrap: {0}")]
    Db(#[from] sqlx::Error),

    /// Audit Round-3 (2026-05-27): per-row partial failure within
    /// the bootstrap loop.  Round-2 fix made each row's failure
    /// non-fatal (tracing::warn! + continue), but the original
    /// implementation also returned Ok unconditionally — which
    /// SWALLOWED partial failures from `add_operator`'s audit
    /// emission.  Now we aggregate row failures here so the caller
    /// (`add_operator`) sees an `Err` and emits the Critical
    /// `ADMIN_FN_DEFAULTS_BOOTSTRAP_FAILED` audit row while
    /// continuing with operator registration.
    #[error("bootstrap partial failure: {count} row(s) failed; first = {first_summary}")]
    PartialFailure {
        count: usize,
        first_summary: String,
        failures: Vec<RowFailure>,
    },
}

/// Per-row failure context for `BootstrapError::PartialFailure`.
/// Carried up to `add_operator` so the audit_log payload can name
/// the exact (table, identifier, cause) triple for forensic recovery.
#[derive(Debug, Clone)]
pub struct RowFailure {
    pub table: &'static str, // "tax_groups" / "payment_methods" / "fn_outgress_profile" / "fn_integration_flags"
    pub identifier: String, // human-readable row identifier (tx_num=1 letter=А, pay_index=2 name=Visa, etc.)
    pub cause: String,      // sqlx error message
}

impl RowFailure {
    fn summary(&self) -> String {
        format!("{}({}): {}", self.table, self.identifier, self.cause)
    }
}

/// Seed the per-FN config defaults the FN does not have at all; an
/// existing row — a removed one included — is not touched.  Idempotent.
/// Called when a register or a cashier is added.
///
/// Creates:
///   * 11 `tax_groups` rows (А=20%, Б=0%, В=7%, ГА=20+5,
///     ГБ=0+5, ДА=20+7.5, ДБ=0+7.5, Е=0, Ж=0, З=0, К=14%)
///   * 4 `payment_methods` rows (1=Готівка cash, 2=Картка,
///     3=Кредит, 4=Сертифікат)
///   * 1 `fn_outgress_profile` row (FSCO_ZZD)
///   * 1 `fn_integration_flags` row (useecheckmegovua = '0')
pub async fn bootstrap_fn_defaults(
    pool_secure: &SqlitePool,
    fn_id: &str,
) -> Result<(), BootstrapError> {
    // Audit Round-3 (2026-05-27): each seed_* function returns its
    // per-row failures (typed `Vec<RowFailure>`).  We aggregate them
    // across the 4 seed functions and surface as a single
    // `BootstrapError::PartialFailure` so the caller's audit
    // emission fires for ANY partial failure (was previously
    // swallowed by per-row try/log/continue inside each seed_*).
    let mut failures: Vec<RowFailure> = Vec::new();
    failures.extend(seed_tax_groups(pool_secure, fn_id).await?);
    failures.extend(seed_payment_methods(pool_secure, fn_id).await?);
    failures.extend(seed_outgress_profile(pool_secure, fn_id).await?);
    failures.extend(seed_integration_flags(pool_secure, fn_id).await?);
    all_or_partial(failures)
}

fn all_or_partial(failures: Vec<RowFailure>) -> Result<(), BootstrapError> {
    let Some(first) = failures.first() else {
        return Ok(());
    };
    Err(BootstrapError::PartialFailure {
        count: failures.len(),
        first_summary: first.summary(),
        failures,
    })
}

/// What [`restore_fn_defaults`] did.
#[derive(Debug)]
pub struct Restored {
    /// The removed default tax groups it switched on again: `(tx_num, letter)`.
    pub tax_groups: Vec<(i64, String)>,
    /// The removed default payment forms it switched on again: `(pay_index, name)`.
    pub payment_forms: Vec<(i64, String)>,
    /// Whether every default is in force now; a failed row does not stop the others.
    pub outcome: Result<(), BootstrapError>,
}

/// Switch on again the default tax groups and payment forms a person removed — with the values
/// they had, nothing else of the row changes — and create the defaults the FN does not have
/// ([`bootstrap_fn_defaults`]). The explicit command only (`admin_w4_z0::bootstrap_defaults`,
/// which holds the shift closed around it and audits every row named here).
pub async fn restore_fn_defaults(pool_secure: &SqlitePool, fn_id: &str) -> Restored {
    let mut failures = Vec::new();
    let mut tax_groups = Vec::new();
    for (tx_num, letter, ..) in DEFAULT_TAX_GROUPS {
        let switched_on: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(
            "UPDATE tax_groups SET is_active = 1 \
             WHERE fn = ? AND tx_num = ? AND is_active = 0 RETURNING letter",
        )
        .bind(fn_id)
        .bind(*tx_num)
        .fetch_optional(pool_secure)
        .await;
        match switched_on {
            Ok(row) => tax_groups.extend(row.map(|letter| (*tx_num, letter))),
            Err(e) => failures.push(RowFailure {
                table: "tax_groups",
                identifier: format!("tx_num={tx_num} letter={letter}"),
                cause: e.to_string(),
            }),
        }
    }
    let mut payment_forms = Vec::new();
    for (pay_index, name, _) in DEFAULT_PAYMENT_METHODS {
        let switched_on: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(
            "UPDATE payment_methods SET is_active = 1 \
             WHERE fn = ? AND pay_index = ? AND is_active = 0 RETURNING name",
        )
        .bind(fn_id)
        .bind(*pay_index)
        .fetch_optional(pool_secure)
        .await;
        match switched_on {
            Ok(row) => payment_forms.extend(row.map(|name| (*pay_index, name))),
            Err(e) => failures.push(RowFailure {
                table: "payment_methods",
                identifier: format!("pay_index={pay_index} name={name}"),
                cause: e.to_string(),
            }),
        }
    }
    let outcome = match bootstrap_fn_defaults(pool_secure, fn_id).await {
        Err(BootstrapError::PartialFailure { failures: more, .. }) => {
            failures.extend(more);
            all_or_partial(failures)
        }
        Ok(()) => all_or_partial(failures),
        Err(e) => Err(e),
    };
    Restored {
        tax_groups,
        payment_forms,
        outcome,
    }
}

/// WebCheck-derived defaults per `Directorys.cs:346` in the
/// reverse-engineered .NET source.  Each tuple is
/// `(tx_num, letter, dtpr, txpr, txal)`.  `txty` always 0.
const DEFAULT_TAX_GROUPS: &[(i64, &str, f64, f64, i64)] = &[
    (1, "А", 0.0, 20.0, 0),  // ПДВ 20% standard
    (2, "Б", 0.0, 0.0, 0),   // Звільнено від ПДВ
    (3, "В", 0.0, 7.0, 0),   // ПДВ 7% (медичні)
    (4, "ГА", 5.0, 20.0, 2), // ПДВ 20% + акциз 5%
    (5, "ГБ", 5.0, 0.0, 2),  // Звільнено + акциз 5%
    (6, "ДА", 7.5, 20.0, 2), // ПДВ 20% + акциз 7.5%
    (7, "ДБ", 7.5, 0.0, 2),  // Звільнено + акциз 7.5%
    (8, "Е", 0.0, 0.0, 0),   // (reserved)
    (9, "Ж", 0.0, 0.0, 0),   // (reserved)
    (10, "З", 0.0, 0.0, 0),  // (reserved)
    (11, "К", 0.0, 14.0, 0), // ПДВ 14% (special category)
];

async fn seed_tax_groups(
    pool: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<RowFailure>, BootstrapError> {
    // Only a row that is not there at all is created — a removed one
    // (`is_active = 0`) is there.  Per-row failures (another active
    // group has the letter) are collected (not aborted, not swallowed);
    // aggregated at `bootstrap_fn_defaults` for the caller's audit
    // emission.
    let mut failures = Vec::new();
    for (tx_num, letter, dtpr, txpr, txal) in DEFAULT_TAX_GROUPS {
        let result = sqlx::query(
            "INSERT INTO tax_groups \
                (fn, tx_num, letter, dtpr, txpr, txal, txty) \
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, 0 \
             WHERE NOT EXISTS (SELECT 1 FROM tax_groups WHERE fn = ?1 AND tx_num = ?2)",
        )
        .bind(fn_id)
        .bind(*tx_num)
        .bind(*letter)
        .bind(*dtpr)
        .bind(*txpr)
        .bind(*txal)
        .execute(pool)
        .await;

        if let Err(e) = result {
            tracing::warn!(
                target: "prro::runtime::bootstrap",
                fn_id = %fn_id,
                tx_num = *tx_num,
                letter = *letter,
                cause = %e,
                "tax_group seed row failed (likely letter-collision via prior operator \
                 customisation) — continuing with remaining defaults"
            );
            failures.push(RowFailure {
                table: "tax_groups",
                identifier: format!("tx_num={} letter={}", tx_num, letter),
                cause: e.to_string(),
            });
        }
    }
    Ok(failures)
}

/// WebCheck-derived payment defaults per `CreateDB.cs:459`.
/// Tuple: `(pay_index, name, iscash)`.  XML `<M T=...>` is the form's class
/// (cash → T=0, non-cash → T=1), see `convert_payment`.
const DEFAULT_PAYMENT_METHODS: &[(i64, &str, bool)] = &[
    (1, "Готівка", true),
    (2, "Картка", false),
    (3, "Кредит", false),
    (4, "Сертифікат", false),
];

async fn seed_payment_methods(
    pool: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<RowFailure>, BootstrapError> {
    let mut failures = Vec::new();
    for (pay_index, name, iscash) in DEFAULT_PAYMENT_METHODS {
        let result = sqlx::query(
            "INSERT INTO payment_methods \
                (fn, pay_index, name, iscash) \
             SELECT ?1, ?2, ?3, ?4 \
             WHERE NOT EXISTS (SELECT 1 FROM payment_methods WHERE fn = ?1 AND pay_index = ?2)",
        )
        .bind(fn_id)
        .bind(*pay_index)
        .bind(*name)
        .bind(if *iscash { 1_i64 } else { 0 })
        .execute(pool)
        .await;

        if let Err(e) = result {
            tracing::warn!(
                target: "prro::runtime::bootstrap",
                fn_id = %fn_id,
                pay_index = *pay_index,
                name = *name,
                cause = %e,
                "payment_method seed row failed (likely name-collision via prior \
                 operator customisation) — continuing with remaining defaults"
            );
            failures.push(RowFailure {
                table: "payment_methods",
                identifier: format!("pay_index={} name={}", pay_index, name),
                cause: e.to_string(),
            });
        }
    }
    Ok(failures)
}

async fn seed_outgress_profile(
    pool: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<RowFailure>, BootstrapError> {
    // INSERT OR IGNORE — preserves any operator-set EVPZ_DPS choice
    // made before the first cashier was registered.
    let result = sqlx::query(
        "INSERT OR IGNORE INTO fn_outgress_profile (fn, profile) VALUES (?, 'FSCO_ZZD')",
    )
    .bind(fn_id)
    .execute(pool)
    .await;
    let mut failures = Vec::new();
    if let Err(e) = result {
        tracing::warn!(
            target: "prro::runtime::bootstrap",
            fn_id = %fn_id,
            cause = %e,
            "fn_outgress_profile seed failed — continuing with remaining defaults"
        );
        failures.push(RowFailure {
            table: "fn_outgress_profile",
            identifier: "profile=FSCO_ZZD".to_string(),
            cause: e.to_string(),
        });
    }
    Ok(failures)
}

async fn seed_integration_flags(
    pool: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<RowFailure>, BootstrapError> {
    // Per WebCheck UI: Національний чек integration off by default.
    let result = sqlx::query(
        "INSERT OR IGNORE INTO fn_integration_flags (fn, flag_name, flag_value) \
         VALUES (?, 'useecheckmegovua', '0')",
    )
    .bind(fn_id)
    .execute(pool)
    .await;
    let mut failures = Vec::new();
    if let Err(e) = result {
        tracing::warn!(
            target: "prro::runtime::bootstrap",
            fn_id = %fn_id,
            cause = %e,
            "fn_integration_flags useecheckmegovua seed failed — continuing"
        );
        failures.push(RowFailure {
            table: "fn_integration_flags",
            identifier: "flag_name=useecheckmegovua".to_string(),
            cause: e.to_string(),
        });
    }
    Ok(failures)
}
