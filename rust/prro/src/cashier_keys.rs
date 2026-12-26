//! A cashier's key renewed, and a cashier removed — ONE implementation, two entrances: the
//! command line (`prro admin renew-operator-key` / `remove-operator`, next to
//! `add-operator`) and the admin page's cashier page (`admin_ui::cashier_keys`). No restart:
//! the database is changed here and the service's registry watch
//! (`runtime::registry_reload`) re-reads the cashiers, exactly as after `add-operator`.
//!
//! ## What the tax service allows (live experiments on its test server, 2026-12-12)
//!
//! * Inside a shift every document except its close must be signed by the key that OPENED
//!   it (`-2 there can be only one signatory within a shift`). A Z closing the shift is
//!   accepted from another registered signer.
//! * A renewed key is a NEW signer (another certificate): the owner registers it at the tax
//!   service (form 5-ПРРО, filed for the business entity) — the gateway cannot, and does not
//!   check it.
//!
//! ## Renewing a key: staged first, switched later
//!
//! [`stage_next_key`] opens the new key with the loader the service uses, checks that its
//! certificate is valid now and that it is issued to the SAME person (the tax number in the
//! certificate subject, [`person_tax_number`], equals the cashier's `operator_id` — the
//! cashier's tax number, as the operator ruled), and stores it on the cashier's row as the
//! NEXT key (migration 047; the password encoded exactly as the current one is).
//!
//! [`switch_if_due`] makes it the current key — the old row deactivated and kept for the
//! audit trail, a new active row with the staged key — at the first moment this cashier has
//! NO shift opened by him open on the register ([`has_open_shift_opened_by`]):
//!
//! * at staging, when he has none (the admin page; the command line when no service runs —
//!   beside a running service the command line only stages, and the service switches);
//! * by the service's registry watch, every few seconds ([`switch_all_due`]) — so right
//!   after his shift is closed;
//! * at the latest at his next shift open, BEFORE the shift-open document is signed
//!   ([`opener_key_at_shift_open`]).
//!
//! The staged key is loaded and checked FIRST — file read and crypto, outside every
//! transaction (frozen invariant #1); then, holding the register's write lease when the
//! service runs (invariant #2), the shift is looked at again and one short `BEGIN IMMEDIATE`
//! transaction of the secure database flips the rows (a compare-and-set on the staged key
//! that was loaded). If the staged key cannot be loaded (file gone, password, certificate
//! expired meanwhile, another person), nothing is switched, the old key keeps working, a
//! Critical audit row says why (once per new reason) and the reason stays on the row
//! (`next_problem`) for the cashier page to show.
//!
//! ## Database first, memory follows — and never a shift opened with a stale key
//!
//! The database is what a restart loads. The service's registry follows it at its next look
//! (`registry_reload`), taking a register's changed keys only while the register's shift is
//! closed. Between the two a SHIFT_OPEN could be signed with the key the registry still
//! holds while the database already names another — and after a restart the shift would be
//! continued with the database's key: `-2`. [`opener_key_at_shift_open`] closes that gap: a
//! shift is opened only with the key of the row in force in the database; otherwise the
//! request is refused before anything is minted (`CASHIER_KEY_CHANGING`, repeat in a few
//! seconds) or, for a removed cashier, `CASHIER_NOT_REGISTERED`.
//!
//! ## Removing a cashier
//!
//! [`remove_cashier`] deactivates the cashier's row (kept), refused while he has an open
//! shift he opened on the register (the shift would be orphaned) and refused for the
//! register's LAST active cashier (a register without a cashier would keep its last key in
//! the running service — the registry keeps a binding whose key no longer loads). The primary
//! removed, the earliest-added remaining cashier becomes the primary, in the same
//! transaction, and the outcome says who.

use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::SqlitePool;
use zeroize::Zeroizing;

use crate::admin::{open_operator_key, AdminError, KeyRefusal};
use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, operators};
use crate::runtime::bindings::{OperatorBindings, OperatorKeyLoader};
use crate::runtime::coding::Coding;
use crate::App;

/// Audit events of this module.
pub mod events {
    pub const STAGED: &str = "ADMIN_OPERATOR_NEXT_KEY_STAGED";
    pub const SWITCHED: &str = "CASHIER_KEY_SWITCHED";
    pub const SWITCH_FAILED: &str = "CASHIER_KEY_SWITCH_FAILED";
    pub const REMOVED: &str = "ADMIN_OPERATOR_REMOVED";
}

/// What every output that stages a key tells the owner.
pub const REGISTER_AT_TAX_SERVICE: &str = "the new key must be registered at the tax service \
     (form 5-ПРРО) by the owner before the cashier's first shift with it — the gateway does \
     not do it and does not check it";

// ───────────────────────────── whose key ─────────────────────────────

/// The holder's tax number from a certificate subject (RFC 4514 form, as
/// `parse_cert_basic_fields` writes it): the `serialNumber` attribute with the semantic
/// identifier of a natural person's tax number, `TINUA-<number>` (ETSI EN 319 412-1, as the
/// Ukrainian qualified CAs issue them), or `PASUA-<passport>` for a person who has no tax
/// number. `None` — the subject names neither.
pub fn person_tax_number(subject_dn: &str) -> Option<String> {
    subject_dn
        .split([',', '+'])
        .filter_map(|part| part.split_once('='))
        .filter(|(k, _)| {
            let k = k.trim();
            k.eq_ignore_ascii_case("serialNumber") || k == "2.5.4.5"
        })
        .find_map(|(_, v)| {
            let v = v.trim();
            let upper = v.to_ascii_uppercase();
            ["TINUA-", "PASUA-"]
                .iter()
                .find(|p| upper.starts_with(*p))
                .map(|p| v[p.len()..].trim().to_string())
                .filter(|n| !n.is_empty())
        })
}

/// [`person_tax_number`] of a DER certificate's subject.
pub fn cert_person_tax_number(cert_der: &[u8]) -> Option<String> {
    let fields = prro_crypto::cms::envelope::parse_cert_basic_fields(cert_der).ok()?;
    person_tax_number(&fields.subject_dn)
}

/// Is the certificate issued to the cashier `operator_id`? `Err` says why not.
fn same_person(cert_der: &[u8], operator_id: &str) -> Result<(), Refusal> {
    match cert_person_tax_number(cert_der) {
        None => Err(Refusal::PersonUnknown),
        Some(n) if n == operator_id.trim() => Ok(()),
        Some(_) => Err(Refusal::AnotherPerson),
    }
}

/// A key whose certificate names its holder's tax number, and it is not the tax number of the
/// cashier the key is being registered for. Both numbers are kept; only their last four
/// digits are ever shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnotherPersonsKey {
    holder: String,
    cashier: String,
}

impl AnotherPersonsKey {
    /// The certificate holder's tax number, its last four digits.
    pub fn holder_last4(&self) -> String {
        last4(&self.holder)
    }

    /// The cashier's tax number, its last four digits.
    pub fn cashier_last4(&self) -> String {
        last4(&self.cashier)
    }
}

/// The last four characters of a tax number — all a refusal shows of it.
pub fn last4(tax_number: &str) -> String {
    let n = tax_number.chars().count();
    tax_number.chars().skip(n.saturating_sub(4)).collect()
}

/// THE holder check of a cashier's registration with a key — of every entrance, through
/// [`crate::admin::register_operator`] (`prro admin add-operator`, also as a migration tool
/// calls it, and the admin page's "Додати касира"): where the certificate names its holder's
/// tax number ([`cert_person_tax_number`]), it is the cashier's `operator_id`. A certificate
/// that names none passes — there is nothing to compare. (A renewal is stricter: [`same_person`]
/// refuses a certificate that names none.)
pub fn key_holder_is_cashier(cert_der: &[u8], operator_id: &str) -> Result<(), AnotherPersonsKey> {
    let cashier = operator_id.trim();
    match cert_person_tax_number(cert_der) {
        Some(holder) if holder != cashier => Err(AnotherPersonsKey {
            holder,
            cashier: cashier.to_string(),
        }),
        _ => Ok(()),
    }
}

// ───────────────────────────── refusals ─────────────────────────────

/// Why a renewal or a removal was refused. Nothing was changed.
#[derive(Debug)]
pub enum Refusal {
    EmptyArgument(&'static str),
    EmptyPassword,
    /// The register is not one of this gateway's.
    RegisterUnknown,
    /// The cashier is not an active operator of the register.
    NotACashierHere,
    /// The new key: not usable, or expired.
    Key(KeyRefusal),
    /// The new key's certificate does not name its holder's tax number.
    PersonUnknown,
    /// The new key's certificate is issued to another person.
    AnotherPerson,
    /// The new key is the key the cashier has now.
    SameKey,
    /// Removal: the cashier has a shift open that he opened on this register.
    OpenShift {
        fiscal_number: String,
    },
    /// Removal: he is the register's last active cashier.
    LastCashier {
        fiscal_number: String,
    },
    /// Primary change: he is the register's primary already.
    AlreadyPrimary,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::EmptyArgument(what) => write!(f, "--{what} MUST be a non-empty value"),
            Refusal::EmptyPassword => write!(f, "the key password MUST be a non-empty string"),
            Refusal::RegisterUnknown => write!(f, "the register is not in fiscal_number_config"),
            Refusal::NotACashierHere => write!(
                f,
                "no active operator with this INN on the register (add-operator registers one)"
            ),
            Refusal::Key(KeyRefusal::NotUsable(e)) => {
                write!(f, "the new key cannot be opened ({})", e.reason())
            }
            Refusal::Key(KeyRefusal::Expired { valid_to }) => write!(
                f,
                "the new key's certificate expired on {}",
                valid_to.to_rfc3339_opts(SecondsFormat::Secs, true)
            ),
            Refusal::PersonUnknown => write!(
                f,
                "the new key's certificate does not name its holder's tax number — the gateway \
                 cannot check that it is this cashier's key"
            ),
            Refusal::AnotherPerson => write!(
                f,
                "the new key's certificate is issued to another person, not to this cashier"
            ),
            Refusal::SameKey => write!(f, "the new key is the key this cashier already has"),
            Refusal::OpenShift { fiscal_number } => write!(
                f,
                "the cashier has a shift open on register {fiscal_number} that he opened — \
                 removing him would orphan it; close the shift (Z) first"
            ),
            Refusal::LastCashier { fiscal_number } => write!(
                f,
                "the cashier is the last active cashier of register {fiscal_number} — the \
                 register would be left without one; add another cashier first"
            ),
            Refusal::AlreadyPrimary => {
                write!(f, "this cashier is the register's primary already")
            }
        }
    }
}

/// A renewal / removal that did not happen.
#[derive(Debug)]
pub enum ChangeError {
    Refused(Refusal),
    Infra(String),
}

impl From<ChangeError> for AdminError {
    fn from(e: ChangeError) -> Self {
        match e {
            ChangeError::Refused(r) => AdminError::CashierChangeRefused(r.to_string()),
            ChangeError::Infra(s) => AdminError::Infrastructure(s),
        }
    }
}

fn infra(what: &str, e: impl std::fmt::Display) -> ChangeError {
    ChangeError::Infra(format!("{what}: {e}"))
}

fn refused(r: Refusal) -> ChangeError {
    ChangeError::Refused(r)
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

async fn audit(
    pool_main: &SqlitePool,
    fiscal_number: &str,
    event: &str,
    severity: Severity,
    actor: Option<&str>,
    payload: serde_json::Value,
) -> Result<(), ChangeError> {
    audit_log::append(
        pool_main,
        "operator",
        fiscal_number,
        event,
        severity,
        actor,
        Some(&payload.to_string()),
    )
    .await
    .map(|_| ())
    .map_err(|e| infra("audit append", e))
}

async fn register_known(pool_main: &SqlitePool, fiscal_number: &str) -> Result<(), ChangeError> {
    match crate::db::repositories::fiscal_number_config::get(pool_main, fiscal_number).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(refused(Refusal::RegisterUnknown)),
        Err(e) => Err(infra("read fiscal_number_config", e)),
    }
}

/// The register's write lease around a switch, a removal or the return-online probe's move.
pub enum Lease<'a> {
    /// Inside the service: take the register's lease (`App::acquire_fn_gate`).
    Take(&'a App),
    /// The caller holds it already (the write path at a shift open), or no service runs on
    /// the database (the command line holds the process lock).
    Held,
}

impl Lease<'_> {
    pub(crate) async fn hold(
        &self,
        fiscal_number: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        match self {
            Lease::Take(app) => Some(app.acquire_fn_gate(fiscal_number).await),
            Lease::Held => None,
        }
    }
}

/// A row `s` of the register that is a DETACHED shift in manual reconciliation (design "a new
/// shift during a long outage": a shift closed offline, not yet delivered, that is not the
/// register's current one, stopped by a drain reject): `REQUIRES_MANUAL_RECONCILIATION` and not
/// `node_state.current_shift_id`. The current shift in that state is counted already through the
/// projection, so for a register without a detached shift the guards answer exactly as before. A
/// detached shift in `CLOSING_LOCAL_PENDING_DRAIN` is in the state lists already.
const DETACHED_IN_MANUAL_RECONCILIATION: &str = "s.state = 'REQUIRES_MANUAL_RECONCILIATION' \
     AND s.shift_id IS NOT (SELECT n.current_shift_id FROM node_state n \
                            WHERE n.fiscal_number = s.fiscal_number)";

/// Has `operator_id` a shift open on `fiscal_number` that he opened? The register's current
/// shift when it is not closed — a current shift the ledger cannot name counts as his, to
/// stay on the safe side — any shift of his in an opening, open or closing state, and any
/// DETACHED shift of his in manual reconciliation ([`DETACHED_IN_MANUAL_RECONCILIATION`]).
pub async fn has_open_shift_opened_by(
    pool_main: &SqlitePool,
    fiscal_number: &str,
    operator_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, bool>(&format!(
        "SELECT EXISTS (SELECT 1 FROM shifts \
                         WHERE fiscal_number = ?1 AND opened_by_cashier_id = ?2 \
                           AND state IN ('CREATED', 'OPENING', 'OPENED_LOCAL_PENDING_DRAIN', \
                                         'OPENED', 'CLOSING_LOCAL_PENDING_DRAIN', 'CLOSING')) \
             OR EXISTS (SELECT 1 FROM node_state n \
                          LEFT JOIN shifts s ON s.shift_id = n.current_shift_id \
                         WHERE n.fiscal_number = ?1 AND n.shift_state <> 'CLOSED' \
                           AND (s.shift_id IS NULL OR s.opened_by_cashier_id = ?2)) \
             OR EXISTS (SELECT 1 FROM shifts s \
                         WHERE s.fiscal_number = ?1 AND s.opened_by_cashier_id = ?2 \
                           AND {DETACHED_IN_MANUAL_RECONCILIATION})"
    ))
    .bind(fiscal_number)
    .bind(operator_id)
    .fetch_one(pool_main)
    .await
}

// ───────────────────────────── staging ─────────────────────────────

/// What [`stage_next_key`] is given. `Debug` redacts the cashier and the password.
pub struct RenewInput {
    pub fiscal_number: String,
    /// The cashier — his tax number, as he was registered (`add-operator --inn`).
    pub operator_id: String,
    pub key_path: String,
    pub password: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for RenewInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenewInput")
            .field("fiscal_number", &self.fiscal_number)
            .field("operator_id", &"<redacted>")
            .field("key_path", &self.key_path)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// What [`stage_next_key`] stored. Public data only.
#[derive(Debug, Clone)]
pub struct Staged {
    pub fiscal_number: String,
    /// The new certificate (DER), for the page to show.
    pub cert_der: Vec<u8>,
    /// Its end of validity (`None` only for a test loader's stand-in session).
    pub valid_to: Option<DateTime<Utc>>,
}

/// Stage the next key of a cashier (module docs). Does not switch: the caller runs
/// [`switch_if_due`] next, with the lease it has.
pub async fn stage_next_key(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    loader: &dyn OperatorKeyLoader,
    input: RenewInput,
    now: DateTime<Utc>,
    actor: Option<&str>,
) -> Result<Staged, ChangeError> {
    let fiscal_number = input.fiscal_number.trim().to_string();
    let operator_id = input.operator_id.trim().to_string();
    let key_path = input.key_path.trim().to_string();
    for (value, what) in [
        (&fiscal_number, "fn"),
        (&operator_id, "inn"),
        (&key_path, "key-path"),
    ] {
        if value.is_empty() {
            return Err(refused(Refusal::EmptyArgument(what)));
        }
    }
    if input.password.is_empty() || input.password.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(refused(Refusal::EmptyPassword));
    }
    register_known(pool_main, &fiscal_number).await?;
    let row = operators::find_active_operator(pool_secure, &fiscal_number, &operator_id)
        .await
        .map_err(|e| infra("read operators", e))?
        .ok_or(refused(Refusal::NotACashierHere))?;

    // The new key, through the service's own loader; valid now; the same person.
    let ctx = open_operator_key(loader, &operator_id, &key_path, &input.password, now)
        .await
        .map_err(|r| refused(Refusal::Key(r)))?;
    let cert_der = ctx.session.cert_der().to_vec();
    let valid_to = ctx.session.cert_valid_to();
    drop(ctx);
    same_person(&cert_der, &operator_id).map_err(refused)?;
    // Not the key he has now (when the current one still opens; else nothing to compare).
    if let Ok(current_pw) = Coding::decode(&row.key_pass_enc) {
        if let Ok(current) = loader
            .load(&operator_id, Path::new(&row.key_path), &current_pw)
            .await
        {
            if current.session.cert_der() == cert_der.as_slice() {
                return Err(refused(Refusal::SameKey));
            }
        }
    }

    let pass_enc = Coding::encode(&input.password).map_err(|_| refused(Refusal::EmptyPassword))?;
    let staged = operators::stage_next_key(
        pool_secure,
        row.id,
        &key_path,
        &pass_enc,
        &rfc3339(now),
        valid_to.map(rfc3339).as_deref(),
    )
    .await
    .map_err(|e| infra("stage the next key", e))?;
    if !staged {
        return Err(refused(Refusal::NotACashierHere));
    }
    audit(
        pool_main,
        &fiscal_number,
        events::STAGED,
        Severity::Info,
        actor,
        serde_json::json!({
            "operator_id": operator_id,
            "key_path": key_path,
            "valid_to": valid_to.map(rfc3339),
        }),
    )
    .await?;
    Ok(Staged {
        fiscal_number,
        cert_der,
        valid_to,
    })
}

// ───────────────────────────── the switch ─────────────────────────────

/// What [`switch_if_due`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// No key is staged for the cashier (or another call switched it first).
    NothingStaged,
    /// He has a shift open on the register that he opened: the old key stays until it is
    /// closed.
    Waiting,
    /// The staged key is the current one now.
    Switched { valid_to: Option<DateTime<Utc>> },
    /// The staged key could not be loaded: nothing switched, the old key keeps working.
    KeyFailed { problem: String },
}

/// Why a staged key cannot be switched to — a stable text stored in `next_problem` and put in
/// the audit row (the page words it for people).
async fn load_staged(
    loader: &dyn OperatorKeyLoader,
    operator_id: &str,
    staged: &operators::StagedKey,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, String> {
    let password =
        Coding::decode(&staged.key_pass_enc).map_err(|_| "PasswordUnreadable".to_string())?;
    let ctx = loader
        .load(operator_id, Path::new(&staged.key_path), &password)
        .await
        .map_err(|e| e.reason().to_string())?;
    let valid_to = ctx.session.cert_valid_to();
    if let Some(t) = valid_to {
        if t <= now {
            return Err(format!("Expired {}", rfc3339(t)));
        }
    }
    same_person(ctx.session.cert_der(), operator_id).map_err(|r| match r {
        Refusal::AnotherPerson => "AnotherPerson".to_string(),
        _ => "PersonUnknown".to_string(),
    })?;
    Ok(valid_to)
}

/// Make the staged key of `operator_id` on `fiscal_number` his current key if he has no shift
/// open that he opened there (module docs). The key is loaded before the lease is taken and
/// outside every transaction; under the lease the shift is looked at again and the rows are
/// flipped in one short transaction.
#[allow(clippy::too_many_arguments)]
pub async fn switch_if_due(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    loader: &dyn OperatorKeyLoader,
    fiscal_number: &str,
    operator_id: &str,
    now: DateTime<Utc>,
    lease: Lease<'_>,
    actor: Option<&str>,
) -> Result<SwitchOutcome, ChangeError> {
    let Some(row) = operators::find_active_operator(pool_secure, fiscal_number, operator_id)
        .await
        .map_err(|e| infra("read operators", e))?
    else {
        return Ok(SwitchOutcome::NothingStaged);
    };
    let Some(staged) = operators::staged_key(pool_secure, row.id)
        .await
        .map_err(|e| infra("read the staged key", e))?
    else {
        return Ok(SwitchOutcome::NothingStaged);
    };
    // Cheap look first: no key is loaded while his shift is open.
    if has_open_shift_opened_by(pool_main, fiscal_number, operator_id)
        .await
        .map_err(|e| infra("read shifts", e))?
    {
        return Ok(SwitchOutcome::Waiting);
    }
    // File read + crypto: before the lease and outside every transaction (invariant #1).
    let valid_to = match load_staged(loader, operator_id, &staged, now).await {
        Ok(v) => v,
        Err(problem) => {
            if staged.problem.as_deref() != Some(problem.as_str()) {
                operators::set_next_problem(pool_secure, row.id, Some(&problem))
                    .await
                    .map_err(|e| infra("record the problem", e))?;
                audit(
                    pool_main,
                    fiscal_number,
                    events::SWITCH_FAILED,
                    Severity::Critical,
                    actor,
                    serde_json::json!({
                        "operator_id": operator_id,
                        "key_path": staged.key_path,
                        "problem": problem,
                        "detail": "the staged key cannot be loaded; nothing was switched and \
                                   the current key keeps working",
                    }),
                )
                .await?;
            }
            return Ok(SwitchOutcome::KeyFailed { problem });
        }
    };
    // Under the register's lease: no shift open can slip in between the look and the flip.
    let _lease = lease.hold(fiscal_number).await;
    if has_open_shift_opened_by(pool_main, fiscal_number, operator_id)
        .await
        .map_err(|e| infra("read shifts", e))?
    {
        return Ok(SwitchOutcome::Waiting);
    }
    let Some(_new_id) = operators::switch_to_next_key(pool_secure, row.id, &staged)
        .await
        .map_err(|e| infra("switch the key", e))?
    else {
        return Ok(SwitchOutcome::NothingStaged);
    };
    audit(
        pool_main,
        fiscal_number,
        events::SWITCHED,
        Severity::Info,
        actor,
        serde_json::json!({
            "operator_id": operator_id,
            "old_key_path": row.key_path,
            "new_key_path": staged.key_path,
            "valid_to": valid_to.map(rfc3339),
        }),
    )
    .await?;
    Ok(SwitchOutcome::Switched { valid_to })
}

/// The service's registry watch, every tick: try every staged key whose cashier has no open
/// shift of his own (module docs), each under its register's lease. A key that failed is
/// tried again only after `retry_failed_after` (its last try in `tried`), so a key that does
/// not load is not re-read every few seconds. Errors are logged, never raised.
pub async fn switch_all_due(
    app: &App,
    loader: &dyn OperatorKeyLoader,
    tried: &mut std::collections::HashMap<i64, std::time::Instant>,
    retry_failed_after: std::time::Duration,
) -> usize {
    let staged = match operators::list_staged(app.db_secure()).await {
        Ok(s) => s,
        Err(error) => {
            tracing::warn!(target: "prro::cashier_keys", %error, "could not read the staged keys");
            return 0;
        }
    };
    tried.retain(|id, _| staged.iter().any(|(row, _)| row.id == *id));
    let mut switched = 0;
    for (row, key) in staged {
        if key.problem.is_some()
            && tried
                .get(&row.id)
                .is_some_and(|t| t.elapsed() < retry_failed_after)
        {
            continue;
        }
        tried.insert(row.id, std::time::Instant::now());
        match switch_if_due(
            app.db(),
            app.db_secure(),
            loader,
            &row.fiscal_number,
            &row.operator_id,
            Utc::now(),
            Lease::Take(app),
            None,
        )
        .await
        {
            Ok(SwitchOutcome::Switched { .. }) => switched += 1,
            Ok(_) => {}
            Err(error) => tracing::warn!(
                target: "prro::cashier_keys",
                fiscal_number = %row.fiscal_number,
                operators_row_id = row.id,
                ?error,
                "a staged key could not be switched to"
            ),
        }
    }
    // A primary change staged while a shift was open, applied once it is closed.
    match operators::registers_with_staged_primary(app.db_secure()).await {
        Ok(registers) => {
            for fiscal_number in registers {
                match apply_staged_primary(
                    app.db(),
                    app.db_secure(),
                    &fiscal_number,
                    Lease::Take(app),
                )
                .await
                {
                    Ok(true) => switched += 1,
                    Ok(false) => {}
                    Err(error) => tracing::warn!(
                        target: "prro::cashier_keys",
                        fiscal_number = %fiscal_number,
                        ?error,
                        "a staged primary change could not be applied"
                    ),
                }
            }
        }
        Err(error) => {
            tracing::warn!(target: "prro::cashier_keys", %error, "could not read the staged primaries")
        }
    }
    switched
}

// ───────────────────────────── the register's primary ─────────────────────────────
//
// The primary's key signs whatever no cashier is named for — boot recovery, the offline drain,
// the held-document probe, the online convergence, the automatic Z, the return-online probe,
// the offline-code request, the cashiers' roles refresh — and builds every request's signed
// register identity (`fn_sign`). Changed while a shift is open, it would change who signs
// inside that shift; so the change is then STAGED (`next_primary`, migration 047) and
// applied once the register's shift is closed, at the same points as a staged key.

/// Audit events of the primary change.
pub mod primary_events {
    pub const STAGED: &str = "ADMIN_PRIMARY_OPERATOR_STAGED";
    pub const CHANGED: &str = "PRIMARY_OPERATOR_CHANGED";
    pub const CANCELLED: &str = "ADMIN_PRIMARY_OPERATOR_STAGE_CANCELLED";
}

/// Is a shift of the register not closed — whoever opened it? The register's state, any of
/// its shifts in an opening, open or closing state, and any DETACHED shift in manual
/// reconciliation ([`DETACHED_IN_MANUAL_RECONCILIATION`]). Also the guard of the service's
/// registry watch (`runtime::registry_reload`), so both agree.
pub async fn register_shift_open(
    pool_main: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, bool>(&format!(
        "SELECT EXISTS (SELECT 1 FROM node_state \
                         WHERE fiscal_number = ?1 AND shift_state <> 'CLOSED') \
             OR EXISTS (SELECT 1 FROM shifts \
                         WHERE fiscal_number = ?1 \
                           AND state IN ('CREATED', 'OPENING', 'OPENED_LOCAL_PENDING_DRAIN', \
                                         'OPENED', 'CLOSING_LOCAL_PENDING_DRAIN', 'CLOSING')) \
             OR EXISTS (SELECT 1 FROM shifts s \
                         WHERE s.fiscal_number = ?1 AND {DETACHED_IN_MANUAL_RECONCILIATION})"
    ))
    .bind(fiscal_number)
    .fetch_one(pool_main)
    .await
}

/// What [`set_primary`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrimaryOutcome {
    /// He is the primary now; `previous` was.
    Changed { previous: String },
    /// A shift is open (or the service applies it): he becomes the primary once it is closed.
    Staged,
}

async fn primary_audit(
    pool_main: &SqlitePool,
    fiscal_number: &str,
    event: &str,
    actor: Option<&str>,
    payload: serde_json::Value,
) -> Result<(), ChangeError> {
    audit(
        pool_main,
        fiscal_number,
        event,
        Severity::Info,
        actor,
        payload,
    )
    .await
}

/// Make the ACTIVE cashier `operator_id` the primary of `fiscal_number`: at once when the
/// register has no open shift, else staged until it is closed. `stage_only` — always stage
/// (the command line beside the running service, which cannot take the register's lease:
/// the service applies it within seconds under its lease).
pub async fn set_primary(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fiscal_number: &str,
    operator_id: &str,
    lease: Lease<'_>,
    stage_only: bool,
    actor: Option<&str>,
) -> Result<PrimaryOutcome, ChangeError> {
    let fiscal_number = fiscal_number.trim();
    let operator_id = operator_id.trim();
    if fiscal_number.is_empty() {
        return Err(refused(Refusal::EmptyArgument("fn")));
    }
    if operator_id.is_empty() {
        return Err(refused(Refusal::EmptyArgument("inn")));
    }
    register_known(pool_main, fiscal_number).await?;
    let _lease = lease.hold(fiscal_number).await;
    let row = operators::find_active_operator(pool_secure, fiscal_number, operator_id)
        .await
        .map_err(|e| infra("read operators", e))?
        .ok_or(refused(Refusal::NotACashierHere))?;
    if row.is_primary {
        return Err(refused(Refusal::AlreadyPrimary));
    }
    let open = register_shift_open(pool_main, fiscal_number)
        .await
        .map_err(|e| infra("read shifts", e))?;
    if stage_only || open {
        operators::stage_primary(pool_secure, fiscal_number, row.id)
            .await
            .map_err(|e| infra("stage the primary", e))?;
        primary_audit(
            pool_main,
            fiscal_number,
            primary_events::STAGED,
            actor,
            serde_json::json!({ "operator_id": operator_id, "shift_open": open }),
        )
        .await?;
        return Ok(PrimaryOutcome::Staged);
    }
    let previous = operators::set_primary_now(pool_secure, fiscal_number, row.id)
        .await
        .map_err(|e| infra("set the primary", e))?
        .ok_or(refused(Refusal::NotACashierHere))?;
    primary_audit(
        pool_main,
        fiscal_number,
        primary_events::CHANGED,
        actor,
        serde_json::json!({ "operator_id": operator_id, "previous": previous }),
    )
    .await?;
    Ok(PrimaryOutcome::Changed { previous })
}

/// Cancel the staged primary change of `fiscal_number`. `Ok(false)` — none was staged.
pub async fn cancel_primary_change(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fiscal_number: &str,
    lease: Lease<'_>,
    actor: Option<&str>,
) -> Result<bool, ChangeError> {
    let fiscal_number = fiscal_number.trim();
    register_known(pool_main, fiscal_number).await?;
    let _lease = lease.hold(fiscal_number).await;
    let staged = operators::staged_primary(pool_secure, fiscal_number)
        .await
        .map_err(|e| infra("read operators", e))?;
    let Some((_, operator_id)) = staged else {
        return Ok(false);
    };
    if !operators::cancel_staged_primary(pool_secure, fiscal_number)
        .await
        .map_err(|e| infra("cancel the primary change", e))?
    {
        return Ok(false);
    }
    primary_audit(
        pool_main,
        fiscal_number,
        primary_events::CANCELLED,
        actor,
        serde_json::json!({ "operator_id": operator_id }),
    )
    .await?;
    Ok(true)
}

/// Apply the staged primary change of `fiscal_number` if its shift is closed (under the
/// lease). `Ok(true)` — applied.
pub async fn apply_staged_primary(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fiscal_number: &str,
    lease: Lease<'_>,
) -> Result<bool, ChangeError> {
    if operators::staged_primary(pool_secure, fiscal_number)
        .await
        .map_err(|e| infra("read operators", e))?
        .is_none()
    {
        return Ok(false);
    }
    let _lease = lease.hold(fiscal_number).await;
    if register_shift_open(pool_main, fiscal_number)
        .await
        .map_err(|e| infra("read shifts", e))?
    {
        return Ok(false);
    }
    // Looked at again under the lease.
    let Some((id, operator_id)) = operators::staged_primary(pool_secure, fiscal_number)
        .await
        .map_err(|e| infra("read operators", e))?
    else {
        return Ok(false);
    };
    let Some(previous) = operators::set_primary_now(pool_secure, fiscal_number, id)
        .await
        .map_err(|e| infra("set the primary", e))?
    else {
        return Ok(false);
    };
    primary_audit(
        pool_main,
        fiscal_number,
        primary_events::CHANGED,
        None,
        serde_json::json!({ "operator_id": operator_id, "previous": previous, "staged": true }),
    )
    .await?;
    Ok(true)
}

// ───────────────────────────── at a shift open ─────────────────────────────

/// May a SHIFT_OPEN of `cashier` be signed with the key `binding` holds?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenerKey {
    /// Yes: the binding's key is the row in force in the database.
    Current,
    /// No: the database names another key for him (renewed, just switched) and the service
    /// has not taken it yet — repeat in a few seconds.
    Changing,
    /// No: he is no longer an active cashier of the register.
    NotRegistered,
}

/// The shift-open hook — called by the write path holding the register's lease, after the
/// signer is chosen and BEFORE anything is minted or signed (module docs): a key staged for
/// the opener is switched to now when it is due, and the shift is opened only with the key of
/// the row in force in the database. A database that cannot be read refuses (`Changing`):
/// the restart truth cannot be checked.
pub async fn opener_key_at_shift_open(
    app: &App,
    loader: &dyn OperatorKeyLoader,
    binding: &OperatorBindings,
    fiscal_number: &str,
    cashier: &str,
    now: DateTime<Utc>,
) -> OpenerKey {
    let secure = app.db_secure();
    let row = match operators::find_active_operator(secure, fiscal_number, cashier).await {
        Ok(Some(row)) => row,
        Ok(None) => return OpenerKey::NotRegistered,
        Err(error) => {
            tracing::error!(target: "prro::cashier_keys", fiscal_number, %error, "shift open: could not read the cashier's row");
            return OpenerKey::Changing;
        }
    };
    let row = match operators::staged_key(secure, row.id).await {
        Ok(None) => row,
        Ok(Some(_)) => {
            // Due now: he is opening a shift, so none of his is open. The lease is held by
            // the caller.
            if let Err(error) = switch_if_due(
                app.db(),
                secure,
                loader,
                fiscal_number,
                cashier,
                now,
                Lease::Held,
                None,
            )
            .await
            {
                tracing::error!(target: "prro::cashier_keys", fiscal_number, ?error, "shift open: the staged key could not be switched to");
            }
            match operators::find_active_operator(secure, fiscal_number, cashier).await {
                Ok(Some(row)) => row,
                Ok(None) => return OpenerKey::NotRegistered,
                Err(_) => return OpenerKey::Changing,
            }
        }
        Err(_) => return OpenerKey::Changing,
    };
    // The register's primary signs inside the shift too (the automatic Z, the drain, …):
    // a primary change staged while the last shift was open is applied now — the register's
    // shift is closed, he is opening one — and the shift is opened only under the primary in
    // force in the database.
    if let Err(error) = apply_staged_primary(app.db(), secure, fiscal_number, Lease::Held).await {
        tracing::error!(target: "prro::cashier_keys", fiscal_number, ?error, "shift open: the staged primary could not be applied");
    }
    let db_primary = match operators::find_by_fiscal_number(secure, fiscal_number).await {
        Ok(primary) => primary.map(|p| p.operator_id),
        Err(_) => return OpenerKey::Changing,
    };
    if binding.operator_row_id(cashier) == Some(row.id)
        && db_primary.as_deref() == Some(binding.primary_operator_id())
    {
        OpenerKey::Current
    } else {
        OpenerKey::Changing
    }
}

// ───────────────────────────── removal ─────────────────────────────

/// What [`remove_cashier`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub fiscal_number: String,
    /// The cashier (`operator_id`) who became the register's primary, when the removed one
    /// was it.
    pub new_primary: Option<String>,
}

/// Remove (deactivate) a cashier of a register (module docs).
pub async fn remove_cashier(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fiscal_number: &str,
    operator_id: &str,
    lease: Lease<'_>,
    actor: Option<&str>,
) -> Result<Removed, ChangeError> {
    let fiscal_number = fiscal_number.trim();
    let operator_id = operator_id.trim();
    if fiscal_number.is_empty() {
        return Err(refused(Refusal::EmptyArgument("fn")));
    }
    if operator_id.is_empty() {
        return Err(refused(Refusal::EmptyArgument("inn")));
    }
    register_known(pool_main, fiscal_number).await?;
    // Under the register's lease: no shift of his can be opened between the look and the
    // deactivation.
    let _lease = lease.hold(fiscal_number).await;
    let rows = operators::list_all(pool_secure)
        .await
        .map_err(|e| infra("read operators", e))?;
    let mut active: Vec<_> = rows
        .into_iter()
        .filter(|r| r.is_active && r.fiscal_number == fiscal_number)
        .collect();
    let Some(pos) = active.iter().position(|r| r.operator_id == operator_id) else {
        return Err(refused(Refusal::NotACashierHere));
    };
    let row = active.remove(pos);
    if has_open_shift_opened_by(pool_main, fiscal_number, operator_id)
        .await
        .map_err(|e| infra("read shifts", e))?
    {
        return Err(refused(Refusal::OpenShift {
            fiscal_number: fiscal_number.to_string(),
        }));
    }
    if active.is_empty() {
        return Err(refused(Refusal::LastCashier {
            fiscal_number: fiscal_number.to_string(),
        }));
    }
    let promote = if row.is_primary {
        // The cashier staged to become the primary, else the earliest-added one.
        let staged = operators::staged_primary(pool_secure, fiscal_number)
            .await
            .map_err(|e| infra("read operators", e))?;
        active.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        staged
            .filter(|(id, _)| active.iter().any(|r| r.id == *id))
            .or_else(|| active.first().map(|r| (r.id, r.operator_id.clone())))
    } else {
        None
    };
    let done = operators::deactivate(pool_secure, row.id, promote.as_ref().map(|(id, _)| *id))
        .await
        .map_err(|e| infra("deactivate the cashier", e))?;
    if !done {
        return Err(refused(Refusal::NotACashierHere));
    }
    let new_primary = promote.map(|(_, op)| op);
    audit(
        pool_main,
        fiscal_number,
        events::REMOVED,
        Severity::Info,
        actor,
        serde_json::json!({
            "operator_id": operator_id,
            "key_path": row.key_path,
            "was_primary": row.is_primary,
            "new_primary": new_primary,
        }),
    )
    .await?;
    Ok(Removed {
        fiscal_number: fiscal_number.to_string(),
        new_primary,
    })
}

// ───────────────────────────── the command line ─────────────────────────────

fn read_config(config_path: &Path) -> Result<crate::config::AppConfig, AdminError> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    crate::config::AppConfig::from_toml(&text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))
}

/// What `prro admin renew-operator-key` did.
#[derive(Debug)]
pub struct RenewReport {
    pub staged: Staged,
    /// `None` — the service runs beside the command: it switches by itself.
    pub switch: Option<SwitchOutcome>,
}

/// `prro admin renew-operator-key`: stage, then — when no service runs on the database —
/// switch at once if due. Beside a running service only the staging is done here: the
/// service switches within seconds, under its register lease.
pub async fn run_renew_operator_key(
    config_path: &Path,
    operator_id: String,
    key_path: String,
    fiscal_number: String,
) -> Result<RenewReport, AdminError> {
    use std::io::IsTerminal;
    let cfg = read_config(config_path)?;
    let pools = crate::admin::open_for_settings(&cfg).await?;
    let is_tty = std::io::stdin().is_terminal();
    let mut prompter = if is_tty {
        crate::admin::StdinPasswordPrompter::tty()
    } else {
        crate::admin::StdinPasswordPrompter::stdin_pipe()
    };
    let password = crate::admin::acquire_password(&mut prompter, is_tty)?;
    let loader = crate::runtime::key_loader::JksOperatorKeyLoader;
    let staged = stage_next_key(
        &pools.main,
        &pools.secure,
        &loader,
        RenewInput {
            fiscal_number: fiscal_number.clone(),
            operator_id: operator_id.clone(),
            key_path,
            password,
        },
        Utc::now(),
        None,
    )
    .await?;
    let switch = if pools.beside_service {
        None
    } else {
        Some(
            switch_if_due(
                &pools.main,
                &pools.secure,
                &loader,
                &fiscal_number,
                &operator_id,
                Utc::now(),
                Lease::Held,
                None,
            )
            .await?,
        )
    };
    pools.secure.close().await;
    pools.main.close().await;
    Ok(RenewReport { staged, switch })
}

/// The lines `prro admin renew-operator-key` prints: (stdout, stderr).
pub fn renew_report_lines(r: &RenewReport) -> (String, Vec<String>) {
    let switched = match &r.switch {
        None => "by-service".to_string(),
        Some(SwitchOutcome::Switched { .. }) => "yes".to_string(),
        Some(SwitchOutcome::Waiting) => "after-shift-close".to_string(),
        Some(SwitchOutcome::NothingStaged) => "no".to_string(),
        Some(SwitchOutcome::KeyFailed { problem }) => format!("failed:{problem}"),
    };
    let out = format!(
        "ADMIN_OPERATOR_NEXT_KEY_STAGED OK fiscal_number={} valid_to={} switched={switched}",
        r.staged.fiscal_number,
        r.staged
            .valid_to
            .map(rfc3339)
            .unwrap_or_else(|| "-".to_string()),
    );
    let mut err = vec![format!("note: {REGISTER_AT_TAX_SERVICE}")];
    err.push(match &r.switch {
        None => "the gateway is running: it switches the cashier to the new key by itself \
                 within a few seconds once he has no open shift on this register"
            .to_string(),
        Some(SwitchOutcome::Waiting) => "the cashier has an open shift on this register: the \
                 old key signs it to its end; the service switches to the new key after it is \
                 closed, at the latest at his next shift open"
            .to_string(),
        Some(SwitchOutcome::KeyFailed { problem }) => format!(
            "the staged key could not be loaded now ({problem}); nothing was switched, the old \
             key keeps working"
        ),
        Some(_) => "the cashier signs with the new key from now on".to_string(),
    });
    (out, err)
}

/// What `prro admin set-primary-operator` did.
#[derive(Debug)]
pub enum PrimaryReport {
    Changed {
        previous: String,
    },
    /// Staged: `shift_open` — the register's shift is open; else the running service applies
    /// it within seconds.
    Staged {
        shift_open: bool,
    },
    Cancelled {
        was_staged: bool,
    },
}

/// `prro admin set-primary-operator` (`--cancel`: cancel the staged change). Beside a
/// running service the change is always staged and the service applies it under the
/// register's lease within seconds (or after the open shift is closed).
pub async fn run_set_primary_operator(
    config_path: &Path,
    fiscal_number: String,
    operator_id: Option<String>,
    cancel: bool,
) -> Result<PrimaryReport, AdminError> {
    let cfg = read_config(config_path)?;
    let pools = crate::admin::open_for_settings(&cfg).await?;
    let report = if cancel {
        let was_staged = cancel_primary_change(
            &pools.main,
            &pools.secure,
            &fiscal_number,
            Lease::Held,
            None,
        )
        .await?;
        PrimaryReport::Cancelled { was_staged }
    } else {
        let operator_id = operator_id.ok_or_else(|| {
            AdminError::CashierChangeRefused("--inn is required (or --cancel)".into())
        })?;
        match set_primary(
            &pools.main,
            &pools.secure,
            &fiscal_number,
            &operator_id,
            Lease::Held,
            pools.beside_service,
            None,
        )
        .await?
        {
            PrimaryOutcome::Changed { previous } => PrimaryReport::Changed { previous },
            PrimaryOutcome::Staged => PrimaryReport::Staged {
                shift_open: register_shift_open(&pools.main, &fiscal_number)
                    .await
                    .unwrap_or(true),
            },
        }
    };
    pools.secure.close().await;
    pools.main.close().await;
    Ok(report)
}

/// The line `prro admin set-primary-operator` prints.
pub fn primary_report_line(fiscal_number: &str, r: &PrimaryReport) -> String {
    match r {
        PrimaryReport::Changed { previous } => format!(
            "ADMIN_PRIMARY_OPERATOR OK fiscal_number={fiscal_number} applied=now previous={previous}"
        ),
        PrimaryReport::Staged { shift_open: true } => format!(
            "ADMIN_PRIMARY_OPERATOR OK fiscal_number={fiscal_number} applied=after-shift-close"
        ),
        PrimaryReport::Staged { shift_open: false } => format!(
            "ADMIN_PRIMARY_OPERATOR OK fiscal_number={fiscal_number} applied=by-service"
        ),
        PrimaryReport::Cancelled { was_staged } => format!(
            "ADMIN_PRIMARY_OPERATOR CANCELLED fiscal_number={fiscal_number} was_staged={was_staged}"
        ),
    }
}

/// `prro admin remove-operator`. Beside a running service the register's lease cannot be
/// taken from here: the check and the deactivation are two statements apart (see the
/// runbook); the service's shift-open check refuses a removed cashier's shift open in any case.
pub async fn run_remove_operator(
    config_path: &Path,
    operator_id: String,
    fiscal_number: String,
) -> Result<Removed, AdminError> {
    let cfg = read_config(config_path)?;
    let pools = crate::admin::open_for_settings(&cfg).await?;
    let removed = remove_cashier(
        &pools.main,
        &pools.secure,
        &fiscal_number,
        &operator_id,
        Lease::Held,
        None,
    )
    .await?;
    pools.secure.close().await;
    pools.main.close().await;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tax_number_is_read_from_the_subject_serial_number() {
        let dn = "CN=Іваненко Іван,SN=Іваненко,serialNumber=TINUA-1234567890,C=UA";
        assert_eq!(person_tax_number(dn).as_deref(), Some("1234567890"));
        assert_eq!(
            person_tax_number("CN=X,2.5.4.5=tinua-3333333333").as_deref(),
            Some("3333333333")
        );
        assert_eq!(
            person_tax_number("CN=X+serialNumber=PASUA-АБ123456").as_deref(),
            Some("АБ123456")
        );
        // A serial number without the person's semantic identifier is not a tax number.
        assert_eq!(person_tax_number("CN=X,serialNumber=2939012"), None);
        assert_eq!(person_tax_number("CN=X,serialNumber=TINUA-"), None);
        assert_eq!(person_tax_number("CN=X,O=TINUA-1234567890"), None);
        assert_eq!(person_tax_number(""), None);
    }

    #[test]
    fn a_tax_number_shows_its_last_four_digits() {
        assert_eq!(last4("2905117321"), "7321");
        assert_eq!(last4("АБ123456"), "3456");
        assert_eq!(last4("12"), "12");
    }
}
