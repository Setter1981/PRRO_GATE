//! W4-Z0 piece 8 — admin CLI library functions for per-FN config tables.
//!
//! Per spec §3.  16 commands grouped into 5 families:
//!
//!   * tax_groups (4)       — add / update_rate / remove / list
//!   * payment_methods (4)  — add / update / remove / list
//!   * integration_flags (3)— set / set_national_receipt alias / list
//!   * driver_tax_mapping (3) — add / remove / list
//!   * fn_outgress_profile (2) — set / show
//!
//! Mirrors W2 PR-B `admin::add_operator` style — typed input, typed
//! errors, audit_log emission on mutations.  Read-only commands
//! (list_*, show_*) do NOT emit audit.
//!
//! Audit event taxonomy (Info severity unless noted):
//!   ADMIN_TAX_GROUP_ADDED / UPDATED / REMOVED
//!   ADMIN_PAYMENT_METHOD_ADDED / UPDATED / REMOVED
//!   ADMIN_FLAG_SET
//!   ADMIN_DRIVER_MAPPING_ADDED / REMOVED
//!   ADMIN_OUTGRESS_PROFILE_SET
//!
//! Three-event protocol (W2 PR-B style ATTEMPTED → REGISTERED|FAILED)
//! is NOT applied here — these are smaller-blast-radius config-table
//! commands, not operator+key registration.  Single audit event on
//! successful mutation; failures surface as typed errors at the CLI
//! boundary.  Per spec §3 "audit-log entries per W2 PR-B pattern" is
//! satisfied by the per-mutation Info row; review criteria item 5
//! reaffirms three-event-where-applicable.

use sqlx::SqlitePool;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::str::FromStr;
use thiserror::Error;

use crate::db::repositories::driver_tax_mapping::{
    self as dtm_repo, DriverTaxMapping, DriverTaxMappingRepoError, NewDriverTaxMapping,
};
use crate::db::repositories::fn_integration_flags::{
    self as flags_repo, FnIntegrationFlag, FnIntegrationFlagsRepoError,
};
use crate::db::repositories::fn_outgress_profile::{
    self as profile_repo, FnOutgressProfileRepoError, OutgressProfile,
};
use crate::db::repositories::payment_methods::{
    self as pm_repo, NewPaymentMethod, PaymentMethod, PaymentMethodsRepoError,
};
use crate::db::repositories::tax_groups::{
    self as tg_repo, NewTaxGroup, TaxGroup, TaxGroupsRepoError,
};
use crate::runtime::ingress::firewall::{Firewall, Outcome};
use crate::runtime::page_listeners::{self, NoPort, PageListeners, Reserved};
use crate::services::offline_sync::auto_replenish::{codes_in_force, Settings as CodeSettings};
use crate::services::write_path::tax_summary::{ResolvedTaxGroupBps, SnapshotBuildError};
use crate::xml::cp1251::{document_text, TextFault, TextKind};

/// Typed errors for the W4-Z0 admin command surface.  Distinct from
/// `crate::admin::AdminError` (W2) so the CLI dispatch can map each
/// to its own sysexits code; the variants are similar in spirit but
/// scoped to per-FN config tables.
#[derive(Debug, Error)]
pub enum CfgAdminError {
    #[error("admin(w4-z0): --{0} MUST be a non-empty value")]
    EmptyArgument(&'static str),

    #[error("admin(w4-z0): fiscal_number {0:?} not found in fiscal_number_config")]
    FiscalNumberNotInConfig(String),

    #[error("admin(w4-z0): tax_group already exists: fn={0} tx_num={1}")]
    DuplicateTaxGroup(String, i64),

    #[error("admin(w4-z0): tax_group letter already in use: fn={0} letter={1}")]
    DuplicateActiveLetter(String, String),

    #[error("admin(w4-z0): tax_group not found: fn={0} tx_num={1}")]
    TaxGroupNotFound(String, i64),

    /// The rates or the algorithm would make a tax group no document can carry
    /// ([`ResolvedTaxGroupBps::of_table`]). Nothing written.
    #[error("admin(w4-z0): no document can carry such a tax group: {0}. Nothing was changed")]
    UnusableTaxGroup(#[from] SnapshotBuildError),

    /// A payment form's name no receipt can carry ([`document_text`]). Nothing written.
    #[error("admin(w4-z0): no receipt can carry this payment form name: {0}. Nothing was changed")]
    PaymentNameNotWritable(TextFault),

    #[error("admin(w4-z0): payment_method already exists: fn={0} pay_index={1}")]
    DuplicatePaymentMethod(String, i64),

    #[error("admin(w4-z0): payment_method name already in use: fn={0} name={1}")]
    DuplicatePaymentName(String, String),

    #[error("admin(w4-z0): payment_method not found: fn={0} pay_index={1}")]
    PaymentMethodNotFound(String, i64),

    #[error("admin(w4-z0): invalid pay_index {0} (must be 1..=99; 0 would yield XML T=-1)")]
    InvalidPayIndex(i64),

    #[error("admin(w4-z0): flag not found: fn={0} name={1}")]
    FlagNotFound(String, String),

    #[error("admin(w4-z0): driver_tax_mapping already exists: driver_id={0} driver_number={1}")]
    DuplicateDriverMapping(String, i64),

    #[error("admin(w4-z0): driver_tax_mapping not found: driver_id={0} driver_number={1}")]
    DriverMappingNotFound(String, i64),

    #[error("admin(w4-z0): unknown outgress profile {0:?} (expected FSCO_ZZD or EVPZ_DPS)")]
    UnknownProfile(String),

    #[error("admin(w4-z0): outgress_profile not found: fn={0}")]
    OutgressProfileNotFound(String),

    /// Operator 2026-12-11: a tax rate does not change, and a tax group is not removed,
    /// while the register has a shift that is not closed.
    #[error(
        "admin(w4-z0): fn {0} has a shift that is not closed (state {1}) — a tax group's \
         rates cannot change and a tax group cannot be removed until that shift is closed \
         with a Z report"
    )]
    TaxChangeWithShiftNotClosed(String, String),

    /// Operator 2026-12-20: an existing payment form is not changed (its name or its kind) and
    /// not removed while the register has a shift that is not closed.
    #[error(
        "admin(w4-z0): fn {0} has a shift that is not closed (state {1}) — an existing payment \
         form cannot be changed or removed until that shift is closed with a Z report"
    )]
    PaymentFormChangeWithShiftNotClosed(String, String),

    /// `bootstrap-defaults` switches removed tax groups and payment forms on again: a change of
    /// existing ones, so not while the register has a shift that is not closed.
    #[error(
        "admin(w4-z0): fn {0} has a shift that is not closed (state {1}) — its default tax groups \
         and payment forms cannot be put back until that shift is closed with a Z report"
    )]
    DefaultsWithShiftNotClosed(String, String),

    /// A tax group or a payment form would change under a document that is not finished (the
    /// shift is closed; the obstacle is always a `Document`). Nothing written.
    #[error(
        "admin(w4-z0): the tax rates and payment forms of fn {0} cannot change now: {1}. Nothing \
         was changed"
    )]
    ChangeWithDocumentNotFinished(String, HeaderChangeObstacle),

    #[error(
        "admin(w4-z0): pay_index {1} is a protected D1 slot for RS-2-enabled fn {0:?} — \
         removing/inactivating it would break the frozen-slot policy a running RestHttp \
         listener depends on (CF2)"
    )]
    ProtectedSlotImmutable(String, i64),

    #[error(
        "admin(w4-z0): pay_index {1} on RS-2-enabled fn {0:?} must have iscash={2} (D1 \
         frozen-slot kind) — refusing to set iscash={3} (CF2)"
    )]
    ProtectedSlotKind(String, i64, bool, bool),

    #[error("admin: fiscal_number {0:?} is already registered in fiscal_number_config")]
    DuplicateFiscalNumber(String),

    /// The register's mode and the DPS address the configuration gives that mode are not of
    /// one kind: the service would refuse to START with it ([`add_fn_by`]). Nothing written.
    #[error("admin: register {0} is not added — the gateway would not start with it: {1}")]
    AddressOfOtherKind(String, crate::runtime::environment_guard::EnvironmentError),

    #[error("admin: fiscal_number {0:?} must be exactly 10 digits")]
    InvalidFiscalNumber(String),

    #[error("admin: tax_number {0:?} must be 8 to 12 digits")]
    InvalidTaxNumber(String),

    #[error("admin: vat_payer_inn {0:?} must be exactly 12 digits")]
    InvalidVatPayerInn(String),

    /// The header lacks a requisite, or has a character a document cannot hold
    /// ([`check_register_header`]). Nothing written.
    #[error("admin: {0}")]
    Header(#[from] crate::services::register_header::HeaderRefusal),

    #[error(
        "admin: set-header needs at least one of --name, --point-name, --address, --tax-number, \
         --vat-number"
    )]
    HeaderNothingToChange,

    /// The tax number or the VAT number would change under a shift or a document that still uses
    /// it ([`set_register_header_by`]). Nothing of the request written.
    #[error(
        "admin: HEADER_CHANGE_NEEDS_CLOSED_SHIFT: the tax number and the VAT number of register \
         {0} cannot change now: {1}. Nothing was changed"
    )]
    HeaderChangeNeedsClosedShift(String, HeaderChangeObstacle),

    #[error("admin: offline code range min={0} max={1} is invalid (need 0 <= min <= max)")]
    InvalidOfflineCodeRange(i64, i64),

    /// With such numbers the gateway would never ask for codes by itself. The numbers are the
    /// ones in force: a number the register leaves to the gateway (`0`) is the gateway's.
    #[error(
        "admin: OFFLINE_CODES_BATCH_NOT_ABOVE_MINIMUM: one request brings {batch} offline codes, \
         not more than the minimum of free ones ({min}) — the gateway would never ask for codes \
         by itself. Nothing was changed"
    )]
    OfflineBatchNotAboveMinimum { min: i64, batch: i64 },

    #[error("admin: --fiscal-mode must be `test` or `prod`, got {0:?}")]
    InvalidFiscalMode(String),

    #[error("admin: scheduled Z time {0:?} is not a time of day HH:MM (00:00 to 23:59, Kyiv)")]
    InvalidScheduledZTime(String),

    #[error("admin: --mode must be `carry` or `reset`, got {0:?}")]
    InvalidCashCarryMode(String),

    #[error("admin: --mode must be `ten`, `fifty` or `none`, got {0:?}")]
    InvalidCashRoundingMode(String),

    #[error("admin: --allowed / --whole-bottles must be `yes` or `no`, got {0:?}")]
    InvalidExciseSale(String),

    #[error("admin: set-excise-sale needs --allowed and/or --whole-bottles")]
    ExciseSaleNothingToChange,

    /// No port for the register's page-made listener; nothing was written.
    #[error("admin: the register's listener: {0}")]
    Listener(#[from] NoPort),

    /// The register's payment slots would not let a listener serve it (the start's own check).
    #[error("admin: the register's listener: {0}")]
    ListenerSlots(#[from] crate::runtime::ingress::preflight::D1PreflightError),

    /// Who may call a register is not changed on a deregistered one: its mode is final.
    #[error(
        "admin: fiscal_number {0:?}: {}: {}",
        crate::services::deregistered::REGISTER_DEREGISTERED,
        crate::services::deregistered::REFUSAL
    )]
    RegisterDeregistered(String),

    /// On the network a key is always required. Nothing written.
    #[error(
        "admin: CALLER_KEY_REQUIRED_ON_NETWORK: register {0} answers on the network, and there a \
         caller's key is always required — turn the network off first (`prro admin set-network`). \
         Nothing was changed"
    )]
    KeyRequiredOnNetwork(String),

    #[error(
        "admin: TOO_MANY_CALLER_KEYS: register {0} has {1} live callers' keys, the most there may \
         be — revoke one that is not used any more. No key was made"
    )]
    TooManyCallerKeys(String, usize),

    #[error("admin: CALLER_KEY_NOT_FOUND: register {0} has no live caller's key {1:?}")]
    CallerKeyNotFound(String, String),

    #[error(
        "admin: the label of a caller's key must be 1 to {MAX_LABEL_CHARS} characters, without \
         control characters: which program the key is for"
    )]
    InvalidCallerKeyLabel,

    #[error(
        "admin: ORIGIN_INVALID: {0:?} is not an origin (scheme://host or scheme://host:port): {1}. \
         Nothing was changed"
    )]
    InvalidOrigin(String, &'static str),

    #[error("admin: at most {MAX_ORIGINS} origins may be listed, got {0}. Nothing was changed")]
    TooManyOrigins(usize),

    #[error("admin: `on` or `off`, got {0:?}")]
    NotOnOrOff(String),

    /// A certificate or a key that HTTPS could not be spoken with, or a name none can be made for.
    #[error("admin: TLS_CERTIFICATE_REFUSED: {0}. Nothing was changed")]
    Certificate(#[from] crate::runtime::ingress::tls::Wrong),

    /// The register's own certificate is there and cannot be used; it is never overwritten unasked.
    #[error(
        "admin: TLS_CERTIFICATE_REFUSED: the certificate the register has cannot be used: {0}. \
         `prro admin tls renew` makes a new one, `prro admin tls use-files` installs yours. Nothing \
         was changed"
    )]
    OwnCertificate(#[source] crate::runtime::ingress::tls::Wrong),

    #[error(
        "admin: TLS_CERTIFICATE_REFUSED: the certificate the register has is not for {0} — make one \
         that is (`prro admin tls renew … --name …`) or install your own. Nothing was changed"
    )]
    CertificateLacksNames(String),

    #[error("admin: {}: {1}", .0.display())]
    CertificateFile(std::path::PathBuf, std::io::Error),

    #[error("admin(w4-z0): infrastructure: {0}")]
    Infrastructure(String),
}

/// What stands in the way of a change of a register's tax numbers, tax groups or payment forms.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HeaderChangeObstacle {
    #[error("it has a shift that is not closed (state {state}) — close it with a Z report first")]
    Shift { state: String },
    #[error(
        "its document {document_id} (local number {lnd}, state {state}) is not finished — let \
         it be delivered to the tax service first"
    )]
    Document {
        document_id: String,
        lnd: i64,
        state: String,
    },
}

impl CfgAdminError {
    /// BSD sysexits-aligned process exit code.
    pub fn exit_code(&self) -> i32 {
        match self {
            CfgAdminError::Infrastructure(_) => 66,   // EX_NOINPUT
            CfgAdminError::CertificateFile(..) => 73, // EX_CANTCREAT
            // EX_DATAERR, as every action on a deregistered register (`admin::AdminError`).
            CfgAdminError::RegisterDeregistered(_) => 65,
            _ => 64, // EX_USAGE
        }
    }
}

// ─── Helpers ────────────────────────────────────────────────────────

/// THE question "is the shift closed, so may this setting change?", inside the write transaction of
/// the change: what of `fiscal_number` still uses the settings its documents are built from — a
/// shift that is not closed, or a document not finished (one of
/// `fiscal_documents::TAX_NUMBER_IN_USE_STATES`: the BEGIN of an offline session may wait with no
/// shift at all). `None` — nothing does.
///
/// Asked for the register's tax numbers ([`set_register_header_by`]) and, through
/// [`change_with_shift_closed`], for its tax groups and payment forms.
async fn change_obstacle_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<Option<HeaderChangeObstacle>> {
    use crate::db::repositories::{fiscal_documents, shifts};
    if let Some(state) = shifts::unclosed_shift_state_for_fn(&mut **tx, fiscal_number).await? {
        return Ok(Some(HeaderChangeObstacle::Shift { state }));
    }
    Ok(
        fiscal_documents::first_using_tax_number_tx(tx, fiscal_number)
            .await?
            .map(|(document_id, lnd, state)| HeaderChangeObstacle::Document {
                document_id,
                lnd,
                state,
            }),
    )
}

/// Make `write` — ONE change of a setting in the SECURE database — while no shift of the register
/// is open and none can open.
///
/// * Operator 2026-12-11 ("запрещать, конечно"): a tax group's rates do not change, and a group is
///   not removed, while the register has a shift that is not closed — the receipts of one shift and
///   its Z report stay under one set of rates.
/// * Operator 2026-12-20: the same for an EXISTING payment form (its name, its kind, its removal).
///
/// Adding a NEW group or form changes nothing existing and stays allowed: it does not come here.
///
/// The look ([`change_obstacle_tx`]) and `write` are inside one `BEGIN IMMEDIATE` on the MAIN
/// database: a shift opens, and a document is minted, in a write transaction of that database, so
/// neither happens between the two. `write` is local (no network, no crypto) and its last step is
/// one statement of the secure database; the main transaction writes nothing itself. So a `write`
/// that fails leaves both databases as they were. The lock order is main, then secure; nothing
/// takes them the other way round.
///
/// `shift_open` names the refusal of a shift that is not closed.
async fn change_with_shift_closed<T: Send + 'static>(
    pool_main: &SqlitePool,
    fn_id: &str,
    shift_open: fn(String, String) -> CfgAdminError,
    write: impl std::future::Future<Output = Result<T, CfgAdminError>> + Send + 'static,
) -> Result<T, CfgAdminError> {
    let fiscal_number = fn_id.to_string();
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            match change_obstacle_tx(tx, &fiscal_number).await? {
                Some(HeaderChangeObstacle::Shift { state }) => {
                    Err(shift_open(fiscal_number, state).into())
                }
                Some(document) => Err(CfgAdminError::ChangeWithDocumentNotFinished(
                    fiscal_number,
                    document,
                )
                .into()),
                None => Ok(write.await?),
            }
        })
    })
    .await
    .map_err(|e| match e.downcast::<CfgAdminError>() {
        Ok(refused) => refused,
        Err(other) => {
            CfgAdminError::Infrastructure(format!("change with the shift closed: {other}"))
        }
    })
}

pub(crate) async fn ensure_fn_in_config(
    pool_main: &SqlitePool,
    fn_id: &str,
) -> Result<(), CfgAdminError> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT fiscal_number FROM fiscal_number_config WHERE fiscal_number = ?")
            .bind(fn_id)
            .fetch_optional(pool_main)
            .await
            .map_err(|e| CfgAdminError::Infrastructure(format!("FN existence check: {e}")))?;
    if row.is_none() {
        return Err(CfgAdminError::FiscalNumberNotInConfig(fn_id.to_string()));
    }
    Ok(())
}

/// CF2 — what an admin mutation does to a payment slot, for the
/// protected-slot guard.
enum SlotMutation {
    /// Add the slot, or set its kind — the PROPOSED `iscash`.
    SetKind(bool),
    /// Remove (soft-delete / inactivate) the slot.
    Remove,
}

/// CF2 (RS-2 D1 admin-guard at the MUTATION surface, not startup-only).
///
/// For an FN that has a live RS-2 `RestHttp` listener (`rs2_fns`, derived
/// by [`rs2_fns`]), a protected D1
/// slot (1..=4) is FROZEN: it may not be removed/inactivated, and its
/// `iscash` kind is fixed (slot 1 = cash, slots 2..=4 = cashless).  A
/// non-RS-2 FN, or a free slot (≥5), is unconstrained — the admin is free.
///
/// The slot→kind map is `preflight::protected_slot_required_iscash`, shared
/// with the startup [`preflight_d1_slots`](crate::runtime::ingress::preflight::preflight_d1_slots)
/// so boot and admin can never disagree.  This closes the "payment_methods
/// is mutable while RS-2 serves" hole: a running listener + convert path
/// depend on the frozen slot semantics, so the admin CLI must not be able to
/// flip slot 1 to non-cash, mislabel a cashless slot, or drop a protected
/// slot out from under live ingress.
fn enforce_protected_slot(
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
    mutation: SlotMutation,
) -> Result<(), CfgAdminError> {
    if !rs2_fns.contains(fn_id) {
        return Ok(());
    }
    let Some(required_cash) =
        crate::runtime::ingress::preflight::protected_slot_required_iscash(pay_index)
    else {
        return Ok(());
    };
    match mutation {
        SlotMutation::Remove => Err(CfgAdminError::ProtectedSlotImmutable(
            fn_id.to_string(),
            pay_index,
        )),
        SlotMutation::SetKind(got) if got != required_cash => Err(
            CfgAdminError::ProtectedSlotKind(fn_id.to_string(), pay_index, required_cash, got),
        ),
        SlotMutation::SetKind(_) => Ok(()),
    }
}

/// Best-effort audit emission.  Audit Round-1 fix (2026-05-27):
/// previous implementation returned `Infrastructure` error when
/// `audit_log::append` failed, which caused the whole command to
/// surface as a CLI failure AFTER the config mutation had already
/// landed on `pool_secure`.  System state diverged from audit trail
/// — operator saw "add-tax-group failed" but the row existed.
///
/// Mirror of W2 PR-B `admin::add_operator` `tracing::error!` fallback
/// pattern for the cross-DB audit-failure branch.  The Critical info
/// here is that the mutation already landed; audit-loss is an
/// observability gap, not a functional failure.  Operator can
/// reconcile via `prro admin list-*` (the row exists) — audit-trail
/// gap is captured in process tracing logs for forensics.
///
/// `actor` is who made the change, for the row's `actor` column: `None` for the command
/// line (as it always was), [`crate::admin_ui::AUDIT_ACTOR`] for the admin page. Everything
/// else in the row is the same whoever made the change.
async fn audit_info(
    pool_main: &SqlitePool,
    domain: &str,
    fn_id: &str,
    event_type: &str,
    payload_json: &str,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    if let Err(e) = crate::db::repositories::audit_log::append(
        pool_main,
        domain,
        fn_id,
        event_type,
        crate::db::models::enums::Severity::Info,
        actor,
        Some(payload_json),
    )
    .await
    {
        tracing::error!(
            target: "prro::admin_w4_z0",
            event_type = %event_type,
            entity = %fn_id,
            cause = %e,
            "audit append FAILED post-mutation — config row already \
             landed on pool_secure; audit trail missing for this event"
        );
    }
    Ok(())
}

// ─── tax_groups commands ────────────────────────────────────────────

/// Domain parameters for [`add_tax_group`], bundled to keep the
/// function signature within the `clippy::too_many_arguments` bound.
/// Pure data carrier — no behavior change vs the prior flat-param form.
pub struct AddTaxGroupArgs {
    pub fn_id: String,
    pub tx_num: i64,
    pub letter: String,
    pub dtpr: f64,
    pub txpr: f64,
    pub txal: i64,
}

pub async fn add_tax_group(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    args: AddTaxGroupArgs,
) -> Result<(), CfgAdminError> {
    add_tax_group_by(pool_main, pool_secure, args, None).await
}

/// [`add_tax_group`], audited as made by `actor` (the admin page passes its own name).
pub async fn add_tax_group_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    args: AddTaxGroupArgs,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    let AddTaxGroupArgs {
        fn_id,
        tx_num,
        letter,
        dtpr,
        txpr,
        txal,
    } = args;
    let fn_id = fn_id.as_str();
    let letter = letter.as_str();
    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    if letter.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("letter"));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    ResolvedTaxGroupBps::of_table(tx_num, txpr, dtpr, txal, 0)?;

    match tg_repo::insert(
        pool_secure,
        &NewTaxGroup {
            fn_id: fn_id.to_string(),
            tx_num,
            letter: letter.to_string(),
            dtpr,
            txpr,
            txal,
            txty: 0,
        },
    )
    .await
    {
        Ok(()) => {
            let payload = serde_json::json!({
                "fn": fn_id,
                "tx_num": tx_num,
                "letter": letter,
                "dtpr": dtpr,
                "txpr": txpr,
                "txal": txal,
            })
            .to_string();
            audit_info(
                pool_main,
                "tax_group",
                fn_id,
                "ADMIN_TAX_GROUP_ADDED",
                &payload,
                actor,
            )
            .await?;
            Ok(())
        }
        Err(TaxGroupsRepoError::DuplicateTxNum { fn_id, tx_num }) => {
            Err(CfgAdminError::DuplicateTaxGroup(fn_id, tx_num))
        }
        Err(TaxGroupsRepoError::DuplicateActiveLetter { fn_id, letter }) => {
            Err(CfgAdminError::DuplicateActiveLetter(fn_id, letter))
        }
        Err(e) => Err(CfgAdminError::Infrastructure(format!(
            "tax_groups::insert: {e}"
        ))),
    }
}

/// Update mutable rate fields.  Optional params: only fields that
/// caller passed `Some(_)` get changed; others retain current value.
pub async fn update_tax_rate(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    tx_num: i64,
    dtpr: Option<f64>,
    txpr: Option<f64>,
    txal: Option<i64>,
) -> Result<(), CfgAdminError> {
    update_tax_rate_by(
        pool_main,
        pool_secure,
        fn_id,
        tx_num,
        dtpr,
        txpr,
        txal,
        None,
    )
    .await
}

/// [`update_tax_rate`], audited as made by `actor`.
#[allow(clippy::too_many_arguments)]
pub async fn update_tax_rate_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    tx_num: i64,
    dtpr: Option<f64>,
    txpr: Option<f64>,
    txal: Option<i64>,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    let (secure, register) = (pool_secure.clone(), fn_id.to_string());
    let write = async move {
        let current = tg_repo::find(&secure, &register, tx_num)
            .await
            .map_err(|e| CfgAdminError::Infrastructure(format!("tax_groups::find: {e}")))?
            .ok_or_else(|| CfgAdminError::TaxGroupNotFound(register.clone(), tx_num))?;

        let new_dtpr = dtpr.unwrap_or(current.dtpr);
        let new_txpr = txpr.unwrap_or(current.txpr);
        let new_txal = txal.unwrap_or(current.txal);
        ResolvedTaxGroupBps::of_table(tx_num, new_txpr, new_dtpr, new_txal, current.txty)?;

        tg_repo::update_rates(
            &secure,
            &register,
            tx_num,
            new_dtpr,
            new_txpr,
            new_txal,
            current.txty,
        )
        .await
        .map_err(|e| match e {
            TaxGroupsRepoError::NotFound { fn_id, tx_num } => {
                CfgAdminError::TaxGroupNotFound(fn_id, tx_num)
            }
            other => CfgAdminError::Infrastructure(format!("tax_groups::update_rates: {other}")),
        })?;
        Ok((current, new_dtpr, new_txpr, new_txal))
    };
    let (current, new_dtpr, new_txpr, new_txal) = change_with_shift_closed(
        pool_main,
        fn_id,
        CfgAdminError::TaxChangeWithShiftNotClosed,
        write,
    )
    .await?;

    let payload = serde_json::json!({
        "fn": fn_id, "tx_num": tx_num,
        "dtpr": new_dtpr, "txpr": new_txpr, "txal": new_txal,
        "previous": { "dtpr": current.dtpr, "txpr": current.txpr, "txal": current.txal },
    })
    .to_string();
    audit_info(
        pool_main,
        "tax_group",
        fn_id,
        "ADMIN_TAX_GROUP_UPDATED",
        &payload,
        actor,
    )
    .await?;
    Ok(())
}

pub async fn remove_tax_group(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    tx_num: i64,
) -> Result<(), CfgAdminError> {
    remove_tax_group_by(pool_main, pool_secure, fn_id, tx_num, None).await
}

/// [`remove_tax_group`], audited as made by `actor`.
pub async fn remove_tax_group_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    tx_num: i64,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    let (secure, register) = (pool_secure.clone(), fn_id.to_string());
    let write = async move {
        tg_repo::soft_delete(&secure, &register, tx_num)
            .await
            .map_err(|e| match e {
                TaxGroupsRepoError::NotFound { fn_id, tx_num } => {
                    CfgAdminError::TaxGroupNotFound(fn_id, tx_num)
                }
                other => CfgAdminError::Infrastructure(format!("tax_groups::soft_delete: {other}")),
            })
    };
    change_with_shift_closed(
        pool_main,
        fn_id,
        CfgAdminError::TaxChangeWithShiftNotClosed,
        write,
    )
    .await?;

    let payload = serde_json::json!({ "fn": fn_id, "tx_num": tx_num }).to_string();
    audit_info(
        pool_main,
        "tax_group",
        fn_id,
        "ADMIN_TAX_GROUP_REMOVED",
        &payload,
        actor,
    )
    .await?;
    Ok(())
}

pub async fn list_tax_groups(
    pool_secure: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<TaxGroup>, CfgAdminError> {
    tg_repo::list_active_for_fn(pool_secure, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("tax_groups::list: {e}")))
}

// ─── payment_methods commands ──────────────────────────────────────

pub async fn add_payment_method(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
    name: &str,
    iscash: bool,
) -> Result<(), CfgAdminError> {
    add_payment_method_by(
        pool_main,
        pool_secure,
        rs2_fns,
        fn_id,
        pay_index,
        name,
        iscash,
        None,
    )
    .await
}

/// [`add_payment_method`], audited as made by `actor`.
#[allow(clippy::too_many_arguments)]
pub async fn add_payment_method_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
    name: &str,
    iscash: bool,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    if name.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("name"));
    }
    let name =
        document_text(TextKind::Free, name).map_err(CfgAdminError::PaymentNameNotWritable)?;
    // Audit Round-1 (2026-05-27): pay_index=0 → XML T="-1" semantic error.
    // DB CHECK enforces it too; admin-layer rejection surfaces a typed
    // error instead of generic Infrastructure(CHECK violation).
    if !(1..=99).contains(&pay_index) {
        return Err(CfgAdminError::InvalidPayIndex(pay_index));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    // CF2 — on an RS-2-enabled FN, adding a protected slot (1..=4) is allowed
    // ONLY if its kind matches the D1 frozen-slot policy.
    enforce_protected_slot(rs2_fns, fn_id, pay_index, SlotMutation::SetKind(iscash))?;

    match pm_repo::insert(
        pool_secure,
        &NewPaymentMethod {
            fn_id: fn_id.to_string(),
            pay_index,
            name: name.to_string(),
            iscash,
        },
    )
    .await
    {
        Ok(()) => {
            let payload = serde_json::json!({
                "fn": fn_id, "pay_index": pay_index, "name": name, "iscash": iscash,
            })
            .to_string();
            audit_info(
                pool_main,
                "payment_method",
                fn_id,
                "ADMIN_PAYMENT_METHOD_ADDED",
                &payload,
                actor,
            )
            .await
        }
        Err(PaymentMethodsRepoError::DuplicatePayIndex { fn_id, pay_index }) => {
            Err(CfgAdminError::DuplicatePaymentMethod(fn_id, pay_index))
        }
        Err(PaymentMethodsRepoError::DuplicateActiveName { fn_id, name }) => {
            Err(CfgAdminError::DuplicatePaymentName(fn_id, name))
        }
        Err(e) => Err(CfgAdminError::Infrastructure(format!(
            "payment_methods::insert: {e}"
        ))),
    }
}

pub async fn update_payment_method(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
    name: Option<&str>,
    iscash: Option<bool>,
) -> Result<(), CfgAdminError> {
    update_payment_method_by(
        pool_main,
        pool_secure,
        rs2_fns,
        fn_id,
        pay_index,
        name,
        iscash,
        None,
    )
    .await
}

/// [`update_payment_method`], audited as made by `actor`.
#[allow(clippy::too_many_arguments)]
pub async fn update_payment_method_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
    name: Option<&str>,
    iscash: Option<bool>,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    let name = name
        .map(|name| document_text(TextKind::Free, name).map(Cow::into_owned))
        .transpose()
        .map_err(CfgAdminError::PaymentNameNotWritable)?;
    let (secure, register, rs2_fns) = (pool_secure.clone(), fn_id.to_string(), rs2_fns.clone());
    let write = async move {
        let current = pm_repo::find(&secure, &register, pay_index)
            .await
            .map_err(|e| CfgAdminError::Infrastructure(format!("payment_methods::find: {e}")))?
            .ok_or_else(|| CfgAdminError::PaymentMethodNotFound(register.clone(), pay_index))?;

        let new_name = name.unwrap_or_else(|| current.name.clone());
        let new_iscash = iscash.unwrap_or(current.iscash);

        // CF2 — on an RS-2-enabled FN, a protected slot's `iscash` kind is frozen;
        // refuse a mutation whose RESULT would violate the D1 policy.  A name-only
        // update on a correctly-kinded protected slot keeps `new_iscash` == the
        // required kind and passes.
        enforce_protected_slot(
            &rs2_fns,
            &register,
            pay_index,
            SlotMutation::SetKind(new_iscash),
        )?;

        pm_repo::update(&secure, &register, pay_index, &new_name, new_iscash)
            .await
            .map_err(|e| match e {
                PaymentMethodsRepoError::NotFound { fn_id, pay_index } => {
                    CfgAdminError::PaymentMethodNotFound(fn_id, pay_index)
                }
                PaymentMethodsRepoError::DuplicateActiveName { fn_id, name } => {
                    CfgAdminError::DuplicatePaymentName(fn_id, name)
                }
                other => CfgAdminError::Infrastructure(format!("payment_methods::update: {other}")),
            })?;
        Ok((current, new_name, new_iscash))
    };
    let (current, new_name, new_iscash) = change_with_shift_closed(
        pool_main,
        fn_id,
        CfgAdminError::PaymentFormChangeWithShiftNotClosed,
        write,
    )
    .await?;

    let payload = serde_json::json!({
        "fn": fn_id, "pay_index": pay_index,
        "name": new_name, "iscash": new_iscash,
        "previous": { "name": current.name, "iscash": current.iscash },
    })
    .to_string();
    audit_info(
        pool_main,
        "payment_method",
        fn_id,
        "ADMIN_PAYMENT_METHOD_UPDATED",
        &payload,
        actor,
    )
    .await
}

pub async fn remove_payment_method(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
) -> Result<(), CfgAdminError> {
    remove_payment_method_by(pool_main, pool_secure, rs2_fns, fn_id, pay_index, None).await
}

/// [`remove_payment_method`], audited as made by `actor`.
pub async fn remove_payment_method_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    rs2_fns: &HashSet<String>,
    fn_id: &str,
    pay_index: i64,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    let (secure, register, rs2_fns) = (pool_secure.clone(), fn_id.to_string(), rs2_fns.clone());
    let write = async move {
        // CF2 — a protected D1 slot (1..=4) cannot be removed/inactivated on an
        // FN with a live RS-2 RestHttp listener (the listener depends on it).
        enforce_protected_slot(&rs2_fns, &register, pay_index, SlotMutation::Remove)?;
        pm_repo::soft_delete(&secure, &register, pay_index)
            .await
            .map_err(|e| match e {
                PaymentMethodsRepoError::NotFound { fn_id, pay_index } => {
                    CfgAdminError::PaymentMethodNotFound(fn_id, pay_index)
                }
                other => {
                    CfgAdminError::Infrastructure(format!("payment_methods::soft_delete: {other}"))
                }
            })
    };
    change_with_shift_closed(
        pool_main,
        fn_id,
        CfgAdminError::PaymentFormChangeWithShiftNotClosed,
        write,
    )
    .await?;
    let payload = serde_json::json!({ "fn": fn_id, "pay_index": pay_index }).to_string();
    audit_info(
        pool_main,
        "payment_method",
        fn_id,
        "ADMIN_PAYMENT_METHOD_REMOVED",
        &payload,
        actor,
    )
    .await
}

pub async fn list_payment_methods(
    pool_secure: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<PaymentMethod>, CfgAdminError> {
    pm_repo::list_active_for_fn(pool_secure, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("payment_methods::list: {e}")))
}

// ─── integration_flags commands ────────────────────────────────────

pub async fn set_flag(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    name: &str,
    value: &str,
) -> Result<(), CfgAdminError> {
    set_flag_by(pool_main, pool_secure, fn_id, name, value, None).await
}

/// [`set_flag`], audited as made by `actor`.
pub async fn set_flag_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    name: &str,
    value: &str,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    if name.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("name"));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;

    flags_repo::set_flag(pool_secure, fn_id, name, value)
        .await
        .map_err(|e| match e {
            FnIntegrationFlagsRepoError::Db(e) => {
                CfgAdminError::Infrastructure(format!("flags::set_flag: {e}"))
            }
            other => CfgAdminError::Infrastructure(format!("flags::set_flag: {other}")),
        })?;

    let payload = serde_json::json!({ "fn": fn_id, "name": name, "value": value }).to_string();
    audit_info(
        pool_main,
        "integration_flag",
        fn_id,
        "ADMIN_FLAG_SET",
        &payload,
        actor,
    )
    .await
}

/// Convenience alias for the Національний чек integration toggle.
pub async fn set_national_receipt(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    enabled: bool,
) -> Result<(), CfgAdminError> {
    set_flag(
        pool_main,
        pool_secure,
        fn_id,
        "useecheckmegovua",
        if enabled { "1" } else { "0" },
    )
    .await
}

pub async fn list_flags(
    pool_secure: &SqlitePool,
    fn_id: &str,
) -> Result<Vec<FnIntegrationFlag>, CfgAdminError> {
    flags_repo::list_flags_for_fn(pool_secure, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("flags::list: {e}")))
}

// ─── driver_tax_mapping commands ───────────────────────────────────

pub async fn add_driver_mapping(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    driver_id: &str,
    driver_number: i64,
    canonical_tx_num: i64,
    driver_letter: Option<&str>,
) -> Result<(), CfgAdminError> {
    // Audit Round-4 (2026-05-27): normalize driver_id via the same
    // `DriverId::new` trim/length validation the listener uses, so
    // an operator typing `--driver-id ' maria304 '` (extra YAML-ish
    // whitespace) DOES persist as the same value the supervisor
    // will look up.  Pre-fix path stored the raw string → W4-Z1
    // driver_tax_mapping lookup would silently miss.
    let normalized = crate::db::models::ids::DriverId::new(driver_id)
        .map_err(|_| CfgAdminError::EmptyArgument("driver-id"))?;
    let driver_id = normalized.as_str();

    match dtm_repo::insert(
        pool_secure,
        &NewDriverTaxMapping {
            driver_id: driver_id.to_string(),
            driver_number,
            driver_letter: driver_letter.map(String::from),
            canonical_tx_num,
        },
    )
    .await
    {
        Ok(()) => {
            let payload = serde_json::json!({
                "driver_id": driver_id,
                "driver_number": driver_number,
                "driver_letter": driver_letter,
                "canonical_tx_num": canonical_tx_num,
            })
            .to_string();
            // Use driver_id as audit "fiscal_number" surrogate (driver_tax_mapping
            // is not per-FN; we record the driver scope in the payload).
            audit_info(
                pool_main,
                "driver_mapping",
                driver_id,
                "ADMIN_DRIVER_MAPPING_ADDED",
                &payload,
                None,
            )
            .await
        }
        Err(DriverTaxMappingRepoError::DuplicatePk {
            driver_id,
            driver_number,
        }) => Err(CfgAdminError::DuplicateDriverMapping(
            driver_id,
            driver_number,
        )),
        Err(e) => Err(CfgAdminError::Infrastructure(format!(
            "driver_tax_mapping::insert: {e}"
        ))),
    }
}

/// Update an existing driver-tax-mapping row's canonical_tx_num.
/// Audit Round-1 fix (2026-05-27): admin previously exposed only
/// add/remove/list, but since soft-delete leaves the (driver_id,
/// driver_number) PK occupied, operator could not correct a bad
/// mapping via add-after-remove.  This is the missing UPDATE path.
pub async fn update_driver_mapping(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    driver_id: &str,
    driver_number: i64,
    canonical_tx_num: i64,
) -> Result<(), CfgAdminError> {
    // Audit Round-4: normalize via DriverId::new (see add_driver_mapping).
    let normalized = crate::db::models::ids::DriverId::new(driver_id)
        .map_err(|_| CfgAdminError::EmptyArgument("driver-id"))?;
    let driver_id = normalized.as_str();
    if !(1..=99).contains(&canonical_tx_num) {
        return Err(CfgAdminError::Infrastructure(format!(
            "canonical_tx_num {canonical_tx_num} out of range 1..=99"
        )));
    }

    dtm_repo::update_canonical(pool_secure, driver_id, driver_number, canonical_tx_num)
        .await
        .map_err(|e| match e {
            DriverTaxMappingRepoError::NotFound {
                driver_id,
                driver_number,
            } => CfgAdminError::DriverMappingNotFound(driver_id, driver_number),
            other => CfgAdminError::Infrastructure(format!(
                "driver_tax_mapping::update_canonical: {other}"
            )),
        })?;

    let payload = serde_json::json!({
        "driver_id": driver_id,
        "driver_number": driver_number,
        "canonical_tx_num": canonical_tx_num,
    })
    .to_string();
    audit_info(
        pool_main,
        "driver_mapping",
        driver_id,
        "ADMIN_DRIVER_MAPPING_UPDATED",
        &payload,
        None,
    )
    .await
}

pub async fn remove_driver_mapping(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    driver_id: &str,
    driver_number: i64,
) -> Result<(), CfgAdminError> {
    // Audit Round-4: normalize via DriverId::new.
    let normalized = crate::db::models::ids::DriverId::new(driver_id)
        .map_err(|_| CfgAdminError::EmptyArgument("driver-id"))?;
    let driver_id = normalized.as_str();
    dtm_repo::soft_delete(pool_secure, driver_id, driver_number)
        .await
        .map_err(|e| match e {
            DriverTaxMappingRepoError::NotFound {
                driver_id,
                driver_number,
            } => CfgAdminError::DriverMappingNotFound(driver_id, driver_number),
            other => {
                CfgAdminError::Infrastructure(format!("driver_tax_mapping::soft_delete: {other}"))
            }
        })?;
    let payload = serde_json::json!({
        "driver_id": driver_id, "driver_number": driver_number,
    })
    .to_string();
    audit_info(
        pool_main,
        "driver_mapping",
        driver_id,
        "ADMIN_DRIVER_MAPPING_REMOVED",
        &payload,
        None,
    )
    .await
}

pub async fn list_driver_mappings(
    pool_secure: &SqlitePool,
    driver_id: &str,
) -> Result<Vec<DriverTaxMapping>, CfgAdminError> {
    // Audit Round-4: normalize via DriverId::new so list lookup
    // matches the supervisor-stamped value.
    let normalized = crate::db::models::ids::DriverId::new(driver_id)
        .map_err(|_| CfgAdminError::EmptyArgument("driver-id"))?;
    dtm_repo::list_active_for_driver(pool_secure, normalized.as_str())
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("driver_tax_mapping::list: {e}")))
}

// ─── fn_outgress_profile commands ──────────────────────────────────

pub async fn set_outgress_profile(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    profile_str: &str,
) -> Result<(), CfgAdminError> {
    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    let profile = OutgressProfile::from_str(profile_str)
        .map_err(|_| CfgAdminError::UnknownProfile(profile_str.to_string()))?;
    ensure_fn_in_config(pool_main, fn_id).await?;

    profile_repo::set_profile(pool_secure, fn_id, profile)
        .await
        .map_err(|e| match e {
            FnOutgressProfileRepoError::Db(e) => {
                CfgAdminError::Infrastructure(format!("profile::set_profile: {e}"))
            }
            other => CfgAdminError::Infrastructure(format!("profile::set_profile: {other}")),
        })?;

    let payload = serde_json::json!({ "fn": fn_id, "profile": profile.as_db_str() }).to_string();
    audit_info(
        pool_main,
        "outgress_profile",
        fn_id,
        "ADMIN_OUTGRESS_PROFILE_SET",
        &payload,
        None,
    )
    .await
}

pub async fn show_outgress_profile(
    pool_secure: &SqlitePool,
    fn_id: &str,
) -> Result<OutgressProfile, CfgAdminError> {
    profile_repo::get_profile(pool_secure, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("profile::get: {e}")))?
        .ok_or_else(|| CfgAdminError::OutgressProfileNotFound(fn_id.to_string()))
}

// ─── CLI entry-points (piece 8c) ───────────────────────────────────
//
// `run_*` wrappers read config, acquire singleton lock, open both
// pools, invoke the library function, then close pools.  Mirror of
// W2 PR-B `admin::run_add_operator` pattern.

/// Audit Round-2 (2026-05-27): every W4-Z0 mutating CLI command now
/// acquires the singleton lock from `runtime::singleton::acquire`,
/// matching `admin::run_add_operator` + `admin::run_reset_stop_mode`.
/// Without the lock, a `prro admin add-tax-group` could race
/// `prro serve`'s live secure.db reads (post-W4-Z1) or another
/// admin command, causing config drift between read and use.
///
/// The lock is acquired BEFORE pool open; caller MUST keep the
/// returned `SingletonGuard` alive for the duration of the command.
async fn open_pools_from_config(
    config_path: &Path,
) -> Result<
    (
        crate::runtime::singleton::PidLock,
        SqlitePool,
        SqlitePool,
        HashSet<String>,
    ),
    CfgAdminError,
> {
    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let guard = crate::runtime::singleton::acquire(&cfg.database.db_path)
        .map_err(|e| CfgAdminError::Infrastructure(format!("singleton lock: {e}")))?;
    let pool_main = crate::db::open_pool(&cfg.database.db_path)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("open main pool: {e}")))?;
    let pool_secure = crate::db::open_secure_pool(&cfg.database.secure_db_path)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("open secure pool: {e}")))?;
    // CF2 — the RS-2-enabled FN set (FNs with a RestHttp listener), for the
    // payment-method mutation guard.
    let rs2_fns = rs2_fns(&cfg, &pool_main).await?;
    Ok((guard, pool_main, pool_secure, rs2_fns))
}

/// Open pools + call body + close pools.  Inline form (closures + async
/// move had lifetime issues with `&String` borrows captured into the
/// returned future).
///
/// Audit Round-2 (2026-05-27): the singleton `_guard` returned from
/// `open_pools_from_config` is bound here so it stays alive for the
/// duration of the command body, then drops AFTER pool closure.
/// Drop order: result async block (mutation + audit) → pools close
/// → guard drop releases the lock file.
macro_rules! with_pools {
    // 3-arg — callers that do not need the RS-2-enabled FN set (the set is
    // bound and dropped).
    ($cfg:expr, $main:ident, $secure:ident, $body:block) => {{
        let (_guard, $main, $secure, _rs2_fns) = open_pools_from_config($cfg).await?;
        let result = async $body.await;
        $secure.close().await;
        $main.close().await;
        drop(_guard);
        result
    }};
    // 4-arg (CF2) — exposes the RS-2-enabled FN set (`$rs2`) to the body for
    // the payment-method mutation guard.
    ($cfg:expr, $main:ident, $secure:ident, $rs2:ident, $body:block) => {{
        let (_guard, $main, $secure, $rs2) = open_pools_from_config($cfg).await?;
        let result = async $body.await;
        $secure.close().await;
        $main.close().await;
        drop(_guard);
        result
    }};
}

pub async fn run_add_tax_group(
    cfg: &Path,
    fn_id: String,
    tx_num: i64,
    letter: String,
    dtpr: f64,
    txpr: f64,
    txal: i64,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        add_tax_group(
            &pm,
            &ps,
            AddTaxGroupArgs {
                fn_id,
                tx_num,
                letter,
                dtpr,
                txpr,
                txal,
            },
        )
        .await
    })
}

pub async fn run_update_tax_rate(
    cfg: &Path,
    fn_id: String,
    tx_num: i64,
    dtpr: Option<f64>,
    txpr: Option<f64>,
    txal: Option<i64>,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        update_tax_rate(&pm, &ps, &fn_id, tx_num, dtpr, txpr, txal).await
    })
}

pub async fn run_remove_tax_group(
    cfg: &Path,
    fn_id: String,
    tx_num: i64,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        remove_tax_group(&pm, &ps, &fn_id, tx_num).await
    })
}

pub async fn run_list_tax_groups(
    cfg: &Path,
    fn_id: String,
) -> Result<Vec<TaxGroup>, CfgAdminError> {
    with_pools!(cfg, pm, ps, { list_tax_groups(&ps, &fn_id).await })
}

pub async fn run_add_payment_method(
    cfg: &Path,
    fn_id: String,
    pay_index: i64,
    name: String,
    iscash: bool,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, rs2, {
        add_payment_method(&pm, &ps, &rs2, &fn_id, pay_index, &name, iscash).await
    })
}

pub async fn run_update_payment_method(
    cfg: &Path,
    fn_id: String,
    pay_index: i64,
    name: Option<String>,
    iscash: Option<bool>,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, rs2, {
        update_payment_method(&pm, &ps, &rs2, &fn_id, pay_index, name.as_deref(), iscash).await
    })
}

pub async fn run_remove_payment_method(
    cfg: &Path,
    fn_id: String,
    pay_index: i64,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, rs2, {
        remove_payment_method(&pm, &ps, &rs2, &fn_id, pay_index).await
    })
}

pub async fn run_list_payment_methods(
    cfg: &Path,
    fn_id: String,
) -> Result<Vec<PaymentMethod>, CfgAdminError> {
    with_pools!(cfg, pm, ps, { list_payment_methods(&ps, &fn_id).await })
}

pub async fn run_set_flag(
    cfg: &Path,
    fn_id: String,
    name: String,
    value: String,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        set_flag(&pm, &ps, &fn_id, &name, &value).await
    })
}

pub async fn run_set_national_receipt(
    cfg: &Path,
    fn_id: String,
    enabled: bool,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        set_national_receipt(&pm, &ps, &fn_id, enabled).await
    })
}

pub async fn run_list_flags(
    cfg: &Path,
    fn_id: String,
) -> Result<Vec<FnIntegrationFlag>, CfgAdminError> {
    with_pools!(cfg, pm, ps, { list_flags(&ps, &fn_id).await })
}

pub async fn run_add_driver_mapping(
    cfg: &Path,
    driver_id: String,
    driver_number: i64,
    canonical_tx_num: i64,
    driver_letter: Option<String>,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        add_driver_mapping(
            &pm,
            &ps,
            &driver_id,
            driver_number,
            canonical_tx_num,
            driver_letter.as_deref(),
        )
        .await
    })
}

pub async fn run_update_driver_mapping(
    cfg: &Path,
    driver_id: String,
    driver_number: i64,
    canonical_tx_num: i64,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        update_driver_mapping(&pm, &ps, &driver_id, driver_number, canonical_tx_num).await
    })
}

pub async fn run_remove_driver_mapping(
    cfg: &Path,
    driver_id: String,
    driver_number: i64,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        remove_driver_mapping(&pm, &ps, &driver_id, driver_number).await
    })
}

pub async fn run_list_driver_mappings(
    cfg: &Path,
    driver_id: String,
) -> Result<Vec<DriverTaxMapping>, CfgAdminError> {
    with_pools!(cfg, pm, ps, { list_driver_mappings(&ps, &driver_id).await })
}

pub async fn run_set_outgress_profile(
    cfg: &Path,
    fn_id: String,
    profile: String,
) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, {
        set_outgress_profile(&pm, &ps, &fn_id, &profile).await
    })
}

pub async fn run_show_outgress_profile(
    cfg: &Path,
    fn_id: String,
) -> Result<OutgressProfile, CfgAdminError> {
    with_pools!(cfg, pm, ps, { show_outgress_profile(&ps, &fn_id).await })
}

pub async fn run_bootstrap_defaults(cfg: &Path, fn_id: String) -> Result<(), CfgAdminError> {
    with_pools!(cfg, pm, ps, { bootstrap_defaults(&pm, &ps, &fn_id).await })
}

// ─── first install: register a fiscal number ──────────────────────

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The `admin add-fn` command line, as parsed. The flag-to-row mapping lives HERE, in the
/// library, and not in `main.rs`: a swapped or inverted flag would register a register with
/// the wrong offline / national-receipt / TSP setting, and code in `main.rs` is reached by
/// no test and by no mutation run.
#[derive(Debug, Clone)]
pub struct AddFnArgs {
    pub fiscal_number: String,
    pub tax_number: String,
    /// `test` or `prod`, as typed.
    pub fiscal_mode: String,
    pub vat_payer_inn: Option<String>,
    pub org_name: Option<String>,
    pub point_name: Option<String>,
    pub org_address: Option<String>,
    /// `--no-offline`: the register may NOT work offline.
    pub no_offline: bool,
    pub national_check: bool,
    pub tsp: bool,
    pub min_offline_codes: i64,
    pub max_offline_codes: i64,
}

impl AddFnArgs {
    /// Map the command line onto the row to insert. Refuses an unknown `--fiscal-mode`
    /// (there is no default: `test` and `prod` are different registers).
    pub fn into_new_fn_config(
        self,
    ) -> Result<crate::db::repositories::fiscal_number_config::NewFnConfig, CfgAdminError> {
        let fiscal_mode = crate::db::models::enums::FiscalMode::from_sql_str(&self.fiscal_mode)
            .ok_or_else(|| CfgAdminError::InvalidFiscalMode(self.fiscal_mode.clone()))?;
        Ok(crate::db::repositories::fiscal_number_config::NewFnConfig {
            fiscal_number: self.fiscal_number,
            tax_number: self.tax_number,
            vat_payer_inn: self.vat_payer_inn,
            fiscal_mode,
            org_name: self.org_name,
            point_name: self.point_name,
            org_address: self.org_address,
            tsp_enabled: self.tsp,
            offline_enabled: !self.no_offline,
            national_check_enabled: self.national_check,
            min_offline_codes: self.min_offline_codes,
            max_offline_codes: self.max_offline_codes,
        })
    }
}

/// A register is settings: with a gateway serving, the command runs beside it — the way
/// `add-operator` does, through `admin::open_for_settings` (same lock, same schema-version
/// rule, same refusals) — and the gateway brings the register up by itself once it has a
/// cashier. With nobody on the database it opens it as every admin command does.
///
/// The register gets its listener here too, on the next free port ([`add_fn_with_listener_by`]).
pub async fn run_add_fn(cfg: &Path, args: AddFnArgs) -> Result<(), CfgAdminError> {
    run_add_fn_on_port(cfg, args, None).await
}

/// [`run_add_fn`] with the port of the register's listener named (`--port`).
pub async fn run_add_fn_on_port(
    cfg: &Path,
    args: AddFnArgs,
    port: Option<u16>,
) -> Result<(), CfgAdminError> {
    let new = args.into_new_fn_config()?;
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    if pools.beside_service {
        eprintln!(
            "the gateway is running: the register is added beside it, and it brings the \
             register up by itself within a few seconds once it has a cashier"
        );
    }
    let result =
        add_fn_with_listener_by(&cfg, &pools.main, &pools.secure, &new, port, None, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    // The lock is given back last.
    drop(pools);
    match result? {
        AddedListener::OfConfigFile => {}
        AddedListener::Made(addr) => {
            eprintln!("the register's listener: http://{addr} — the address for the cash-register program");
        }
        AddedListener::NotMade(why) => {
            eprintln!(
                "the register is added, but it has no listener: {why} — `prro admin \
                 set-listener` makes one"
            );
        }
    }
    Ok(())
}

/// What became of the listener of a register just added ([`add_fn_with_listener_by`]).
#[derive(Debug)]
pub enum AddedListener {
    /// The config file has one for the register: that one serves it.
    OfConfigFile,
    /// Made, at this address.
    Made(std::net::SocketAddr),
    /// The register is added; its listener is not, and why.
    NotMade(CfgAdminError),
}

/// [`add_fn_by`], and the register's listener with it — ONE implementation for `prro admin
/// add-fn` and "Нова каса". `port` — the one a person named: when it cannot be used, NOTHING is
/// added. Without it the next free one is taken; when none can be bound the register is added
/// all the same and the result says why it has no listener. `service` — the running service, when
/// this runs inside it: it serves the listener with the very socket reserved here. Beside the
/// service (the command line) the socket cannot be handed over: it is let go of, and the service
/// binds the port at its next look, within seconds.
pub async fn add_fn_with_listener_by(
    cfg: &crate::config::AppConfig,
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    new: &crate::db::repositories::fiscal_number_config::NewFnConfig,
    port: Option<u16>,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<AddedListener, CfgAdminError> {
    let fiscal_number = &new.fiscal_number;
    let reserved = if port.is_none() && rs2_fns_of(cfg).contains(fiscal_number) {
        None
    } else {
        let rows = listener_rows(pool_main).await?;
        match page_listeners::reserve(cfg, &rows, fiscal_number, port) {
            Err(e) if !matches!(e, NoPort::NoneFree { .. }) => return Err(e.into()),
            tried => Some(tried),
        }
    };
    add_fn_by(pool_main, pool_secure, new, actor, cfg).await?;
    let reserved = match reserved {
        None => return Ok(AddedListener::OfConfigFile),
        Some(Err(e)) => return Ok(AddedListener::NotMade(e.into())),
        Some(Ok(reserved)) => reserved,
    };
    let addr = reserved.addr;
    Ok(
        match put_listener(pool_main, fiscal_number, reserved, actor, service).await {
            Ok(()) => AddedListener::Made(addr),
            Err(e) => AddedListener::NotMade(e),
        },
    )
}

async fn listener_rows(
    pool_main: &SqlitePool,
) -> Result<Vec<crate::db::repositories::register_listeners::RegisterListener>, CfgAdminError> {
    crate::db::repositories::register_listeners::list_all(pool_main)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("listeners read: {e}")))
}

/// Save a reserved listener and have it served ([`add_fn_with_listener_by`] says by whom). When its
/// register accepts callers from the network, the firewall's rule moves to the new port with it.
async fn put_listener(
    pool_main: &SqlitePool,
    fn_id: &str,
    reserved: Reserved,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<(), CfgAdminError> {
    let port = reserved.addr.port();
    let mut rows = listener_rows(pool_main).await?.into_iter();
    let previous = rows.find(|r| r.fiscal_number == fn_id).map(|r| r.port);
    let settings = crate::db::repositories::ingress_callers::settings(pool_main, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("who may call: {e}")))?;
    match service {
        Some(service) => service.save_and_serve(fn_id, reserved, actor).await?,
        None => {
            let addr = reserved.addr;
            drop(reserved);
            save_listener(pool_main, fn_id, addr, actor).await?;
        }
    }
    if settings.accept_network && previous != Some(port) {
        if let Some(previous) = previous {
            put_firewall_rule(pool_main, fn_id, previous, false, actor, service).await;
        }
        put_firewall_rule(pool_main, fn_id, port, true, actor, service).await;
    }
    Ok(())
}

/// The audit events of the Windows firewall's rule for a register's network listener.
pub const FIREWALL_RULE_SET_AUDIT_EVENT: &str = "ADMIN_FN_FIREWALL_RULE_SET";
pub const FIREWALL_RULE_NOT_SET_EVENT: &str = "FIREWALL_RULE_NOT_SET";

/// The firewall of the computer `service` runs on, or of this one: they are the same computer.
pub(crate) fn firewall_of(service: Option<&PageListeners>) -> Firewall {
    service.map_or_else(Firewall::of_this_system, |s| s.firewall().clone())
}

/// Let the shop's network in to `port` (`allowed`), or take that back, and write down what came of it.
/// The register's setting is saved by then and stands whatever the firewall says: what was not done is
/// one Warning row with the command that does it. Not Windows — nothing is done and nothing written.
async fn put_firewall_rule(
    pool_main: &SqlitePool,
    fn_id: &str,
    port: u16,
    allowed: bool,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) {
    use crate::db::models::enums::Severity;

    let firewall = firewall_of(service);
    let outcome = if allowed {
        firewall.allow(port).await
    } else {
        firewall.forget(port).await
    };
    let mut payload = serde_json::json!({ "fn": fn_id, "port": port, "allowed": allowed });
    let (event, severity) = match outcome {
        Outcome::NotWindows => return,
        Outcome::Done => (FIREWALL_RULE_SET_AUDIT_EVENT, Severity::Info),
        Outcome::Failed { why, command } => {
            payload["why"] = why.into();
            payload["command"] = command.into();
            (FIREWALL_RULE_NOT_SET_EVENT, Severity::Warning)
        }
    };
    let payload = payload.to_string();
    let written = crate::db::repositories::audit_log::append(
        pool_main,
        "operator",
        fn_id,
        event,
        severity,
        actor,
        Some(&payload),
    )
    .await;
    if let Err(e) = written {
        tracing::warn!(target: "prro::admin", error = %e, %payload, "the firewall's row was not written");
    }
}

/// What is left to do by hand in this computer's firewall for a register's `port`, as the command line
/// says it; empty — nothing.
async fn firewall_hint(port: u16, accepts: bool) -> String {
    let left = Firewall::of_this_system().left_to_do(port, accepts).await;
    left.map_or_else(String::new, |command| {
        let state = if accepts {
            "Windows Firewall has no rule that lets other computers in to the port"
        } else {
            "the rule of Windows Firewall for the port is still there"
        };
        format!("{state}; run as administrator:\n  {command}\n")
    })
}

/// The audit event of a register's page-made listener made or moved to another port.
pub const LISTENER_AUDIT_EVENT: &str = "ADMIN_FN_LISTENER_SET";

/// Make the listener of a register already added, or move its page-made one to another port:
/// `port` — the one named, or the next free one. ONE implementation for the register's settings
/// page and `prro admin set-listener`. Refused, nothing written: the config file serves the
/// register, the port clashes or cannot be bound, the register's payment slots would not let a
/// listener serve it. `service` as in [`add_fn_with_listener_by`]; the listener the register had
/// serves until the new one does ([`PageListeners::save_and_serve`]). An open shift does not
/// matter: the listener is where the cash-register program calls, not the channel to the tax
/// service.
pub async fn set_listener_by(
    cfg: &crate::config::AppConfig,
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
    port: Option<u16>,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<std::net::SocketAddr, CfgAdminError> {
    ensure_fn_in_config(pool_main, fn_id).await?;
    crate::runtime::ingress::preflight::preflight_d1_slots(pool_secure, fn_id).await?;
    let rows = listener_rows(pool_main).await?;
    // The port it has already: the running service holds it, or tries it at every look.
    let set = page_listeners::effective(cfg, &rows);
    if let Some(now) = set.rest_for(fn_id).filter(|l| l.page_made) {
        if port == Some(now.cfg.port) {
            return Ok(std::net::SocketAddr::from((
                std::net::Ipv4Addr::LOCALHOST,
                now.cfg.port,
            )));
        }
    }
    let reserved = page_listeners::reserve(cfg, &rows, fn_id, port)?;
    let addr = reserved.addr;
    put_listener(pool_main, fn_id, reserved, actor, service).await?;
    Ok(addr)
}

/// The address of a register's listener at `addr` as it is written into the cash-register program.
pub async fn listener_url(
    pool_main: &SqlitePool,
    fn_id: &str,
    addr: std::net::SocketAddr,
) -> Result<String, CfgAdminError> {
    crate::db::repositories::ingress_callers::settings(pool_main, fn_id)
        .await
        .map(|settings| page_listeners::url(settings.tls, addr))
        .map_err(|e| CfgAdminError::Infrastructure(format!("who may call: {e}")))
}

/// Write a register's page-made listener and its audit row (`ADMIN_FN_LISTENER_SET`, with the
/// previous address) in ONE short `BEGIN IMMEDIATE` transaction. The port was bound before.
pub(crate) async fn save_listener(
    pool_main: &SqlitePool,
    fn_id: &str,
    addr: std::net::SocketAddr,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::{audit_log, register_listeners};

    let previous = listener_rows(pool_main)
        .await?
        .into_iter()
        .find(|r| r.fiscal_number == fn_id)
        .map(|r| format!("{}:{}", r.listen_addr, r.port));
    let payload = serde_json::json!({
        "fn": fn_id,
        "kind": register_listeners::KIND_REST_HTTP,
        "address": addr.to_string(),
        "previous": previous,
    })
    .to_string();
    let row = register_listeners::RegisterListener {
        fiscal_number: fn_id.to_string(),
        kind: register_listeners::KIND_REST_HTTP.to_string(),
        listen_addr: addr.ip().to_string(),
        port: addr.port(),
    };
    let actor = actor.map(str::to_string);
    let updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            register_listeners::upsert(tx, &row, &updated_at).await?;
            audit_log::append_tx(
                tx,
                "operator",
                &row.fiscal_number,
                LISTENER_AUDIT_EVENT,
                crate::db::models::enums::Severity::Info,
                actor.as_deref(),
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|e| CfgAdminError::Infrastructure(format!("listener write: {e}")))
}

/// `prro admin set-listener --fn … [--port …]`: runs beside a serving gateway
/// (`admin::open_for_settings`), which serves the listener at its next look.
pub async fn run_set_listener(
    cfg: &Path,
    fn_id: String,
    port: Option<u16>,
) -> Result<std::net::SocketAddr, CfgAdminError> {
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = set_listener_by(&cfg, &pools.main, &pools.secure, &fn_id, port, None, None).await;
    if let Ok(addr) = &result {
        let url = listener_url(&pools.main, &fn_id, *addr).await;
        println!("the register's listener: {}", url?);
        let access = caller_access(&cfg, &pools.main, &fn_id).await?;
        if access.settings.accept_network {
            print!("{}", firewall_hint(addr.port(), true).await);
        }
    }
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

// ─── who may call a register's listener (migration 061) ─────────────

pub const NETWORK_AUDIT_EVENT: &str = "ADMIN_FN_NETWORK_SET";
pub const CALLER_KEY_REQUIRED_AUDIT_EVENT: &str = "ADMIN_FN_CALLER_KEY_REQUIRED_SET";
pub const CALLER_KEY_ADDED_AUDIT_EVENT: &str = "ADMIN_FN_CALLER_KEY_ADDED";
pub const CALLER_KEY_REVOKED_AUDIT_EVENT: &str = "ADMIN_FN_CALLER_KEY_REVOKED";
pub const ORIGINS_AUDIT_EVENT: &str = "ADMIN_FN_ORIGINS_SET";

/// The longest label of a caller's key.
pub const MAX_LABEL_CHARS: usize = 100;
/// The most web pages a register lists.
pub const MAX_ORIGINS: usize = 16;

/// One change of who may call a register.
pub(crate) enum CallerChange {
    Network(bool),
    /// HTTPS on the listener (`crate::admin_tls`): turned on or off, or — `on` is `None` — only its
    /// certificate's files changed. `event` with `payload` is the audit row; `payload` tells of the
    /// certificate what may be told.
    Https {
        on: Option<bool>,
        event: &'static str,
        payload: serde_json::Value,
    },
    KeyRequired(bool),
    Origins(Vec<String>),
    AddKey {
        label: String,
        key_sha256: String,
    },
    RevokeKey(String),
}

impl CallerChange {
    /// Whether the change lets nobody in who was not let in `before`. Such a change is made on a
    /// deregistered register too: it still answers its status and prints its receipts, so a key that
    /// leaked must be taken back there as well.
    fn only_reduces(
        &self,
        before: &crate::db::repositories::ingress_callers::CallerSettings,
    ) -> bool {
        match self {
            CallerChange::Network(on) => !on,
            // The same callers with the same keys, over an encrypted channel or a plain one.
            CallerChange::Https { .. } => true,
            CallerChange::KeyRequired(on) => *on,
            CallerChange::Origins(origins) => {
                origins.iter().all(|o| before.allowed_origins.contains(o))
            }
            CallerChange::AddKey { .. } => false,
            CallerChange::RevokeKey(_) => true,
        }
    }
}

/// Make one [`CallerChange`] and write its audit row, in ONE short `BEGIN IMMEDIATE` transaction;
/// refused inside it for a deregistered register unless it only reduces who may call
/// ([`CallerChange::only_reduces`]). Returns the id of the key added, or the label of the key revoked
/// (an empty text for the rest). The next request is judged by what was written
/// (`runtime::ingress::callers`).
pub(crate) async fn change_callers(
    pool_main: &SqlitePool,
    fn_id: &str,
    change: CallerChange,
    actor: Option<&str>,
) -> Result<String, CfgAdminError> {
    use crate::db::repositories::{audit_log, ingress_callers};

    ensure_fn_in_config(pool_main, fn_id).await?;
    let fiscal_number = fn_id.to_string();
    let actor = actor.map(str::to_string);
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            let before = ingress_callers::settings(&mut **tx, &fiscal_number).await?;
            if !change.only_reduces(&before)
                && crate::services::deregistered::is_deregistered_on(tx, &fiscal_number).await?
            {
                return Err(CfgAdminError::RegisterDeregistered(fiscal_number).into());
            }
            // Written also when nothing differs: the running service, another process than the
            // command line, sees by the row's time that the listener is to be tried again at once.
            let of_the_listener = matches!(
                change,
                CallerChange::Network(_) | CallerChange::Https { .. }
            );
            let mut after = before.clone();
            let (event, payload, told) = match change {
                CallerChange::Network(on) => {
                    after.accept_network = on;
                    let payload = serde_json::json!({
                        "fn": fiscal_number,
                        "accept_network": on,
                        "previous": before.accept_network,
                    });
                    (NETWORK_AUDIT_EVENT, payload, String::new())
                }
                CallerChange::Https { on, event, payload } => {
                    after.tls = on.unwrap_or(before.tls);
                    (event, payload, String::new())
                }
                CallerChange::KeyRequired(on) => {
                    if !on && before.accept_network {
                        return Err(CfgAdminError::KeyRequiredOnNetwork(fiscal_number).into());
                    }
                    after.key_required = on;
                    let payload = serde_json::json!({
                        "fn": fiscal_number,
                        "key_required": on,
                        "previous": before.key_required,
                    });
                    (CALLER_KEY_REQUIRED_AUDIT_EVENT, payload, String::new())
                }
                CallerChange::Origins(origins) => {
                    let payload = serde_json::json!({
                        "fn": fiscal_number,
                        "origins": origins,
                        "previous": before.allowed_origins,
                    });
                    after.allowed_origins = origins;
                    (ORIGINS_AUDIT_EVENT, payload, String::new())
                }
                CallerChange::AddKey { label, key_sha256 } => {
                    let live = ingress_callers::live_key_hashes(&mut **tx, &fiscal_number)
                        .await?
                        .len();
                    if live >= ingress_callers::MAX_LIVE_KEYS {
                        return Err(CfgAdminError::TooManyCallerKeys(fiscal_number, live).into());
                    }
                    let key_id =
                        ingress_callers::insert_key(tx, &fiscal_number, &label, &key_sha256, &now)
                            .await?;
                    let payload = serde_json::json!({
                        "fn": fiscal_number,
                        "key_id": key_id,
                        "label": label,
                    });
                    (CALLER_KEY_ADDED_AUDIT_EVENT, payload, key_id)
                }
                CallerChange::RevokeKey(key_id) => {
                    let revoked =
                        ingress_callers::revoke_key(tx, &fiscal_number, &key_id, &now).await?;
                    let Some(label) = revoked else {
                        return Err(CfgAdminError::CallerKeyNotFound(fiscal_number, key_id).into());
                    };
                    let payload = serde_json::json!({
                        "fn": fiscal_number,
                        "key_id": key_id,
                        "label": label,
                    });
                    (CALLER_KEY_REVOKED_AUDIT_EVENT, payload, label)
                }
            };
            if after != before || of_the_listener {
                ingress_callers::upsert_settings(tx, &fiscal_number, &after, &now).await?;
            }
            audit_log::append_tx(
                tx,
                "operator",
                &fiscal_number,
                event,
                crate::db::models::enums::Severity::Info,
                actor.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<String, anyhow::Error>(told)
        })
    })
    .await
    .map_err(|e| match e.downcast::<CfgAdminError>() {
        Ok(refused) => refused,
        Err(other) => CfgAdminError::Infrastructure(format!("who may call: {other}")),
    })
}

/// Who may call a register now, for the command line and the settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerAccess {
    pub settings: crate::db::repositories::ingress_callers::CallerSettings,
    /// Where its listener answers by the settings; `None` — it has no listener.
    pub answers_at: Option<std::net::SocketAddr>,
    /// Live and revoked, in the order they were made.
    pub keys: Vec<crate::db::repositories::ingress_callers::CallerKey>,
}

impl CallerAccess {
    pub fn live_keys(&self) -> usize {
        self.keys.iter().filter(|k| k.revoked_at.is_none()).count()
    }
}

/// [`CallerAccess`] of `fn_id`. Reads only.
pub async fn caller_access(
    cfg: &crate::config::AppConfig,
    pool_main: &SqlitePool,
    fn_id: &str,
) -> Result<CallerAccess, CfgAdminError> {
    use crate::db::repositories::ingress_callers;

    ensure_fn_in_config(pool_main, fn_id).await?;
    let read = async {
        Ok::<_, sqlx::Error>(CallerAccess {
            settings: ingress_callers::settings(pool_main, fn_id).await?,
            answers_at: page_listeners::load(cfg, pool_main)
                .await?
                .rest_for(fn_id)
                .and_then(|l| l.answers_at()),
            keys: ingress_callers::list_keys(pool_main, fn_id).await?,
        })
    };
    read.await
        .map_err(|e| CfgAdminError::Infrastructure(format!("who may call: {e}")))
}

/// Have the listener of a register — of the config file or page-made — answer callers on other
/// computers too, or on this computer only. ONE implementation for `prro admin set-network` and the
/// settings page. On the network every request needs a caller's key; with no live key nobody is
/// served. `service` — the running service's listeners, when the action runs inside it: the listener
/// is moved before this returns ([`PageListeners::why_not_serving`] says if it could not be);
/// without it the running service does it at its next look, within seconds. On Windows the firewall's
/// rule for the port is made or taken away with it ([`put_firewall_rule`]).
pub async fn set_network_by(
    cfg: &crate::config::AppConfig,
    pool_main: &SqlitePool,
    fn_id: &str,
    on: bool,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<CallerAccess, CfgAdminError> {
    change_callers(pool_main, fn_id, CallerChange::Network(on), actor).await?;
    if let Some(service) = service {
        service.look_now().await;
    }
    let access = caller_access(cfg, pool_main, fn_id).await?;
    if let Some(at) = access.answers_at {
        put_firewall_rule(pool_main, fn_id, at.port(), on, actor, service).await;
    }
    Ok(access)
}

/// Ask every caller of a register for a key also where its listener answers on this computer only —
/// what a layer in front of the gateway needs, which makes every caller look local. Not turned off
/// while the listener answers on the network. In force from the next request.
pub async fn set_caller_key_required_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    on: bool,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    change_callers(pool_main, fn_id, CallerChange::KeyRequired(on), actor)
        .await
        .map(drop)
}

/// The web pages that may call a register: these and no others, an empty list — none. Returns the
/// list as it is kept: each once, as browsers write it. In force from the next request.
pub async fn set_origins_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    origins: &[String],
    actor: Option<&str>,
) -> Result<Vec<String>, CfgAdminError> {
    let mut listed: Vec<String> = Vec::new();
    for origin in origins {
        let origin = crate::runtime::ingress::callers::origin_form(origin)
            .map_err(|why| CfgAdminError::InvalidOrigin(origin.clone(), why))?;
        if !listed.contains(&origin) {
            listed.push(origin);
        }
    }
    if listed.len() > MAX_ORIGINS {
        return Err(CfgAdminError::TooManyOrigins(listed.len()));
    }
    let change = CallerChange::Origins(listed.clone());
    change_callers(pool_main, fn_id, change, actor).await?;
    Ok(listed)
}

/// A caller's key just made. `key` exists only here: the gateway keeps its hash.
pub struct NewCallerKey {
    pub key_id: String,
    pub key: String,
}

/// Make a key for one calling program of a register, named by `label`. The key is told once, here.
/// In force from the next request.
pub async fn add_caller_key_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    label: &str,
    actor: Option<&str>,
) -> Result<NewCallerKey, CfgAdminError> {
    use crate::runtime::ingress::callers;

    let label = label.trim();
    let usable = !label.is_empty()
        && label.chars().count() <= MAX_LABEL_CHARS
        && !label.chars().any(char::is_control);
    if !usable {
        return Err(CfgAdminError::InvalidCallerKeyLabel);
    }
    let key = callers::new_key();
    let change = CallerChange::AddKey {
        label: label.to_string(),
        key_sha256: callers::key_sha256(&key),
    };
    let key_id = change_callers(pool_main, fn_id, change, actor).await?;
    Ok(NewCallerKey { key_id, key })
}

/// Revoke a register's live key: its program is refused from the next request on. Returns the key's
/// label.
pub async fn revoke_caller_key_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    key_id: &str,
    actor: Option<&str>,
) -> Result<String, CfgAdminError> {
    let change = CallerChange::RevokeKey(key_id.to_string());
    change_callers(pool_main, fn_id, change, actor).await
}

/// `on` / `off` of the command line.
pub fn on_or_off(given: &str) -> Result<bool, CfgAdminError> {
    match given {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(CfgAdminError::NotOnOrOff(other.to_string())),
    }
}

/// What `prro admin set-network`, `set-caller-key-required`, `set-origins` and `caller-key …` do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerCommand {
    SetNetwork(bool),
    SetKeyRequired(bool),
    SetOrigins(Vec<String>),
    AddKey { label: String },
    RevokeKey { key_id: String },
    ListKeys,
}

/// Run one [`CallerCommand`] beside a serving gateway (`admin::open_for_settings`) and return what to
/// print.
pub async fn run_caller_command(
    cfg: &Path,
    fn_id: &str,
    command: CallerCommand,
) -> Result<String, CfgAdminError> {
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = caller_command(&cfg, &pools.main, fn_id, command).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

async fn caller_command(
    cfg: &crate::config::AppConfig,
    main: &SqlitePool,
    fn_id: &str,
    command: CallerCommand,
) -> Result<String, CfgAdminError> {
    Ok(match command {
        CallerCommand::SetNetwork(on) => {
            let access = set_network_by(cfg, main, fn_id, on, None, None).await?;
            let mut said = match access.answers_at {
                Some(at) => format!(
                    "the register's listener answers at {at}; a running gateway moves it within \
                     seconds, no restart is needed\n"
                ),
                None => "the register has no listener yet (`prro admin set-listener`)\n".into(),
            };
            if on {
                said.push_str("every request needs a caller's key, from this computer too\n");
                if access.live_keys() == 0 {
                    said.push_str(
                        "there is no live key, so nobody is served: `prro admin caller-key add`\n",
                    );
                }
            }
            if let Some(at) = access.answers_at {
                said.push_str(&firewall_hint(at.port(), on).await);
            }
            said
        }
        CallerCommand::SetKeyRequired(on) => {
            set_caller_key_required_by(main, fn_id, on, None).await?;
            let live = caller_access(cfg, main, fn_id).await?.live_keys();
            match (on, live) {
                (true, 0) => "there is no live key, so nobody is served: `prro admin caller-key \
                              add`\n"
                    .into(),
                _ => String::new(),
            }
        }
        CallerCommand::SetOrigins(origins) => {
            let listed = set_origins_by(main, fn_id, &origins, None).await?;
            if listed.is_empty() {
                "no web page may call the register\n".into()
            } else {
                format!("web pages that may call: {}\n", listed.join(", "))
            }
        }
        CallerCommand::AddKey { label } => {
            let made = add_caller_key_by(main, fn_id, &label, None).await?;
            format!(
                "key {}: {}\nIt is shown this once: write it into the calling program now \
                 (Authorization: Bearer <key>).\n",
                made.key_id, made.key
            )
        }
        CallerCommand::RevokeKey { key_id } => {
            let label = revoke_caller_key_by(main, fn_id, &key_id, None).await?;
            format!("key {key_id} ({label}) is revoked\n")
        }
        CallerCommand::ListKeys => {
            let access = caller_access(cfg, main, fn_id).await?;
            if access.keys.is_empty() {
                return Ok("the register has no callers' keys\n".into());
            }
            access
                .keys
                .iter()
                .map(|k| {
                    let state = match &k.revoked_at {
                        Some(at) => format!("revoked {at}"),
                        None => "live".to_string(),
                    };
                    format!(
                        "{}\t{state}\tmade {}\t{}\n",
                        k.key_id, k.created_at, k.label
                    )
                })
                .collect()
        }
    })
}

/// Pilot stand (2026-12-05) — register a fiscal number on a fresh install.
///
/// Before this command nothing outside test code inserted a `fiscal_number_config` row,
/// while `add-operator`, `bootstrap-defaults` and the ingress listener all REQUIRE one: a
/// clean database could only be provisioned with hand-written SQL.
///
/// Inserts the config row, seeds the per-FN defaults (tax groups, payment slots, outgress
/// profile — the same idempotent `bootstrap_fn_defaults` that `add-operator` runs) and
/// writes one `ADMIN_FN_REGISTERED` audit row. Seeding here means a REGISTERED FN always
/// has its D1 cash slot, so the ingress listener's boot preflight passes from this point
/// on. The `node_state` row is created by the next boot (`App::boot`).
///
/// The two databases are not one transaction. If the seed fails after the row is written
/// the error says so; `prro admin bootstrap-defaults` is the recovery.
///
/// The checks mirror the table's CHECK constraints so a typo is a typed usage error, not a
/// raw SQLite constraint failure.
///
/// This one does NOT check the register against the configured DPS address — test fixtures
/// only (they seed registers on a database no configuration describes); every real entry
/// point (the CLI's [`run_add_fn`], the admin pages) goes through [`add_fn_by`].
#[cfg(any(test, feature = "test-support"))]
pub async fn add_fn(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    new: &crate::db::repositories::fiscal_number_config::NewFnConfig,
) -> Result<(), CfgAdminError> {
    insert_register(pool_main, pool_secure, new, None).await
}

/// [`add_fn`], audited as made by `actor` — and refused, before anything is written, when the
/// register's mode and the DPS address `[supervisor]` gives that mode are not of one kind: the
/// check `supervisor::run` makes at start ([`crate::runtime::environment_guard::route`]),
/// over this register. Added anyway, such a register would stop the gateway's next start
/// (and with it the admin page, which the service serves). A header that lacks a requisite is
/// refused the same way ([`check_register_header`]), and so are offline-code numbers with which
/// the gateway would never ask for codes ([`check_offline_codes`]).
pub async fn add_fn_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    new: &crate::db::repositories::fiscal_number_config::NewFnConfig,
    actor: Option<&str>,
    cfg: &crate::config::AppConfig,
) -> Result<(), CfgAdminError> {
    let supervisor = &cfg.supervisor;
    // The start's own inputs. No main address (or the supervisor off): the service does not
    // judge its registers by an address, and nothing is refused here either.
    if let Ok(Some(endpoint)) = supervisor.require_dps_endpoint() {
        crate::runtime::environment_guard::route(
            std::iter::once((new.fiscal_number.clone(), new.fiscal_mode)),
            &endpoint,
            supervisor.dps_test_endpoint().as_deref(),
        )
        .map_err(|e| CfgAdminError::AddressOfOtherKind(new.fiscal_number.clone(), e))?;
    }
    let texts = check_register_header(&new.into())?;
    check_offline_codes(
        &cfg.offline.auto_replenish(),
        new.min_offline_codes,
        new.max_offline_codes,
    )?;
    let new = crate::db::repositories::fiscal_number_config::NewFnConfig {
        org_name: Some(texts.org_name),
        point_name: Some(texts.point_name),
        org_address: Some(texts.address),
        ..new.clone()
    };
    insert_register(pool_main, pool_secure, &new, actor).await
}

async fn insert_register(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    new: &crate::db::repositories::fiscal_number_config::NewFnConfig,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::fiscal_number_config as fn_repo;

    if new.fiscal_number.len() != 10 || !all_digits(&new.fiscal_number) {
        return Err(CfgAdminError::InvalidFiscalNumber(
            new.fiscal_number.clone(),
        ));
    }
    check_tax_numbers(&new.tax_number, new.vat_payer_inn.as_deref())?;
    check_offline_code_range(new.min_offline_codes, new.max_offline_codes)?;
    let existing = fn_repo::get(pool_main, &new.fiscal_number)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("FN existence check: {e}")))?;
    if existing.is_some() {
        return Err(CfgAdminError::DuplicateFiscalNumber(
            new.fiscal_number.clone(),
        ));
    }

    fn_repo::insert(pool_main, new)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("fiscal_number_config insert: {e}")))?;

    // Without a backend / transport binding the register is refused at its first request
    // (`MISSING_PROFILE_BINDING`). Boot runs the same `ensure`, so a failure here is repaired
    // by the next start; it is still reported, because it should not happen.
    crate::db::repositories::profile_bindings::ensure(
        pool_main,
        &new.fiscal_number,
        new.fiscal_mode,
    )
    .await
    .map_err(|e| {
        CfgAdminError::Infrastructure(format!(
            "fiscal number {} IS registered, but recording its backend/transport binding \
             failed: {e} — the next `prro serve` start repeats it",
            new.fiscal_number
        ))
    })?;

    crate::runtime::bootstrap::bootstrap_fn_defaults(pool_secure, &new.fiscal_number)
        .await
        .map_err(|e| {
            CfgAdminError::Infrastructure(format!(
                "fiscal number {} IS registered, but seeding its defaults failed: {e} — run \
                 `prro admin bootstrap-defaults --fn {}`",
                new.fiscal_number, new.fiscal_number
            ))
        })?;

    let payload = serde_json::json!({
        "fn": new.fiscal_number,
        "tax_number": new.tax_number,
        "fiscal_mode": new.fiscal_mode.as_str(),
        "offline_enabled": new.offline_enabled,
        "min_offline_codes": new.min_offline_codes,
        "max_offline_codes": new.max_offline_codes,
    })
    .to_string();
    audit_info(
        pool_main,
        "operator",
        &new.fiscal_number,
        "ADMIN_FN_REGISTERED",
        &payload,
        actor,
    )
    .await
}

/// The rule for a register's two tax numbers (the table's CHECK).
fn check_tax_numbers(tax_number: &str, vat_number: Option<&str>) -> Result<(), CfgAdminError> {
    if !(8..=12).contains(&tax_number.len()) || !all_digits(tax_number) {
        return Err(CfgAdminError::InvalidTaxNumber(tax_number.to_string()));
    }
    if let Some(inn) = vat_number {
        if inn.len() != 12 || !all_digits(inn) {
            return Err(CfgAdminError::InvalidVatPayerInn(inn.to_string()));
        }
    }
    Ok(())
}

/// THE check of a register's header (order No. 13, form rows 1-4), for every product entrance that
/// adds a register ([`add_fn_by`]) and for its change ([`set_register_header_by`]): the two numbers
/// by their rule, then the business's name, the point's name and the address — not empty, by the
/// same predicate that puts `HEADER_INCOMPLETE` into the status, and fit for a document. Returns the
/// three texts as they are written.
pub fn check_register_header(
    header: &crate::services::register_header::HeaderValues<'_>,
) -> Result<crate::services::register_header::HeaderTexts, CfgAdminError> {
    check_tax_numbers(header.tax_number, header.vat_number)?;
    Ok(header.check_texts()?)
}

/// What [`set_register_header_by`] changes: only the values that are `Some`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderChange {
    pub org_name: Option<String>,
    pub point_name: Option<String>,
    pub address: Option<String>,
    pub tax_number: Option<String>,
    /// An empty text clears it (the business is not a VAT payer).
    pub vat_number: Option<String>,
}

/// The audit event of a change of a register's header.
pub const HEADER_AUDIT_EVENT: &str = "ADMIN_FN_HEADER_SET";

/// Change a register's header: the business's name, the point's name and address, the tax number,
/// the VAT number. ONE implementation for both entries: `prro admin set-header` and the register's
/// settings page of the admin UI. A value not given keeps the stored one; the header that results
/// must pass [`check_register_header`]. In force from the next document minted, with a shift open
/// and in any node mode: a stored document keeps the header it was issued under (migration 056).
/// Returns whether anything changed — no change writes nothing, no audit row either.
///
/// The two NUMBERS go into the signed XML (`<DAT TN>`), and it is built from the current settings:
/// by `stage_sign` for a document minted before, and by `offline_sync::rechain`, which must rebuild
/// an undelivered document byte for byte. So a change of either is refused
/// (`HEADER_CHANGE_NEEDS_CLOSED_SHIFT`), the whole request with it, while the register has a shift
/// that is not closed or a document in one of `fiscal_documents::TAX_NUMBER_IN_USE_STATES` (the
/// BEGIN of an offline session may wait with no shift at all).
///
/// This does NOT take the register's write lease (the command line is another process and cannot).
/// It does not need it: the look and the write are ONE `BEGIN IMMEDIATE` transaction, and a
/// document is minted — `PREPARED`, its header snapshot pinned — in another. The change comes
/// either before the minting (snapshot and signature both read the new number) or after it (the
/// `PREPARED` row refuses the change until the document is signed and settled).
pub async fn set_register_header_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    change: HeaderChange,
    actor: Option<&str>,
) -> Result<bool, CfgAdminError> {
    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    if change == HeaderChange::default() {
        return Err(CfgAdminError::HeaderNothingToChange);
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    let fiscal_number = fn_id.to_string();
    let actor = actor.map(str::to_string);
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            write_register_header_tx(tx, &fiscal_number, &change, actor.as_deref()).await
        })
    })
    .await
    .map_err(|e| match e.downcast::<CfgAdminError>() {
        Ok(refused) => refused,
        Err(other) => CfgAdminError::Infrastructure(format!("header write: {other}")),
    })
}

/// The body of [`set_register_header_by`]'s transaction: read, check, write, audit.
async fn write_register_header_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    change: &HeaderChange,
    actor: Option<&str>,
) -> anyhow::Result<bool> {
    use crate::db::repositories::{audit_log, document_header_snapshots, fiscal_number_config};
    use crate::services::register_header::HeaderValues;

    let was = document_header_snapshots::current_header_tx(tx, fiscal_number).await?;
    let new = |given: &Option<String>, stored: &Option<String>| match given {
        Some(text) => Some(text.trim().to_string()),
        None => stored.clone(),
    };
    let org_name = new(&change.org_name, &was.org_name);
    let point_name = new(&change.point_name, &was.point_name);
    let address = new(&change.address, &was.address);
    let tax_number = match &change.tax_number {
        Some(number) => number.trim().to_string(),
        None => was.tax_number.clone(),
    };
    let vat_number = new(&change.vat_number, &was.vat_number).filter(|v| !v.trim().is_empty());
    let texts = check_register_header(&HeaderValues {
        org_name: org_name.as_deref(),
        point_name: point_name.as_deref(),
        address: address.as_deref(),
        tax_number: &tax_number,
        vat_number: vat_number.as_deref(),
    })?;
    let org_name = Some(texts.org_name);
    let point_name = Some(texts.point_name);
    let address = Some(texts.address);

    // A blank stored VAT number is none (`fiscal_number_config::header_tn`).
    let was_vat = was.vat_number.as_ref().filter(|v| !v.trim().is_empty());
    let numbers_change = tax_number != was.tax_number || vat_number.as_ref() != was_vat;
    let texts_change =
        org_name != was.org_name || point_name != was.point_name || address != was.address;
    if !numbers_change && !texts_change {
        return Ok(false);
    }
    if numbers_change {
        if let Some(obstacle) = change_obstacle_tx(tx, fiscal_number).await? {
            return Err(CfgAdminError::HeaderChangeNeedsClosedShift(
                fiscal_number.to_string(),
                obstacle,
            )
            .into());
        }
    }

    fiscal_number_config::update_header_tx(
        tx,
        fiscal_number,
        org_name.as_deref(),
        point_name.as_deref(),
        address.as_deref(),
        &tax_number,
        vat_number.as_deref(),
    )
    .await?;
    let payload = serde_json::json!({
        "fn": fiscal_number,
        "name": org_name,
        "point_name": point_name,
        "address": address,
        "tax_number": tax_number,
        "vat_number": vat_number,
        "previous": {
            "name": was.org_name,
            "point_name": was.point_name,
            "address": was.address,
            "tax_number": was.tax_number,
            "vat_number": was.vat_number,
        },
    })
    .to_string();
    audit_log::append_tx(
        tx,
        "operator",
        fiscal_number,
        HEADER_AUDIT_EVENT,
        crate::db::models::enums::Severity::Info,
        actor,
        Some(&payload),
    )
    .await?;
    Ok(true)
}

/// `prro admin set-header`: a register's setting, so it runs beside a serving gateway
/// (`admin::open_for_settings`), whose next document is minted under the new header. Returns
/// whether anything changed.
pub async fn run_set_header(
    cfg: &Path,
    fn_id: String,
    change: HeaderChange,
) -> Result<bool, CfgAdminError> {
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = set_register_header_by(&pools.main, &fn_id, change, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

/// The rule for a register's own offline-code numbers (the table's CHECK): 0 ≤ min ≤ max.
fn check_offline_code_range(min: i64, max: i64) -> Result<(), CfgAdminError> {
    if min < 0 || max < min {
        return Err(CfgAdminError::InvalidOfflineCodeRange(min, max));
    }
    Ok(())
}

/// THE check of a register's own offline-code numbers where they are saved — when it is added
/// ([`add_fn_by`]) and when they are changed ([`set_offline_settings_by`]): the table's rule, then,
/// judged as the numbers are in force, that a request brings more than the minimum. A register that
/// leaves both numbers to the gateway has none of its own to judge.
fn check_offline_codes(general: &CodeSettings, min: i64, max: i64) -> Result<(), CfgAdminError> {
    check_offline_code_range(min, max)?;
    let codes = codes_in_force(general, min, max);
    if (min, max) != (0, 0) && !codes.batch_above_min() {
        return Err(CfgAdminError::OfflineBatchNotAboveMinimum {
            min: codes.min,
            batch: codes.batch,
        });
    }
    Ok(())
}

/// What [`set_offline_settings_by`] changes: only the fields that are `Some`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OfflineSettings {
    /// May the register work offline at all (auto-entry, auto-replenish, the status's
    /// "no offline codes" attention).
    pub offline_enabled: Option<bool>,
    /// Ask for codes at or below this many free (0 — the gateway's `[offline]` number).
    pub min_offline_codes: Option<i64>,
    /// Ask for this many (0 — the gateway's `[offline]` number).
    pub max_offline_codes: Option<i64>,
}

/// Change a register's offline settings (`prro admin set-offline`, the admin page's
/// "Офлайн" form). Fields left `None` keep their value. Numbers being changed must satisfy the
/// rule `add-fn` sets ([`check_offline_codes`]; `general` — the gateway's numbers); a change of
/// the permission alone judges no number. One `ADMIN_FN_OFFLINE_SETTINGS_SET` audit row with
/// the values before and after. Read by the service at its next look (auto-entry before a
/// request, auto-replenish every check interval) — no restart.
pub async fn set_offline_settings_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    change: OfflineSettings,
    general: &CodeSettings,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::fiscal_number_config as fn_repo;

    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    if change == OfflineSettings::default() {
        return Err(CfgAdminError::EmptyArgument(
            "offline-enabled / --min-offline-codes / --max-offline-codes",
        ));
    }
    let current = fn_repo::get(pool_main, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("FN read: {e}")))?
        .ok_or_else(|| CfgAdminError::FiscalNumberNotInConfig(fn_id.to_string()))?;
    let enabled = change.offline_enabled.unwrap_or(current.offline_enabled);
    let min = change
        .min_offline_codes
        .unwrap_or(current.min_offline_codes);
    let max = change
        .max_offline_codes
        .unwrap_or(current.max_offline_codes);
    if change.min_offline_codes.is_some() || change.max_offline_codes.is_some() {
        check_offline_codes(general, min, max)?;
    }
    let changed = fn_repo::update_offline_settings(pool_main, fn_id, enabled, min, max)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("offline settings update: {e}")))?;
    if changed == 0 {
        return Err(CfgAdminError::FiscalNumberNotInConfig(fn_id.to_string()));
    }
    let payload = serde_json::json!({
        "fn": fn_id,
        "offline_enabled": enabled,
        "min_offline_codes": min,
        "max_offline_codes": max,
        "previous": {
            "offline_enabled": current.offline_enabled,
            "min_offline_codes": current.min_offline_codes,
            "max_offline_codes": current.max_offline_codes,
        },
    })
    .to_string();
    audit_info(
        pool_main,
        "operator",
        fn_id,
        "ADMIN_FN_OFFLINE_SETTINGS_SET",
        &payload,
        actor,
    )
    .await
}

/// `prro admin set-offline`: a register's settings, so — like `add-fn` — it runs beside a
/// serving gateway (`admin::open_for_settings`), which reads the new values at its next look.
pub async fn run_set_offline_settings(
    cfg: &Path,
    fn_id: String,
    change: OfflineSettings,
) -> Result<(), CfgAdminError> {
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let general = cfg.offline.auto_replenish();
    let result = set_offline_settings_by(&pools.main, &fn_id, change, &general, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

/// What [`set_scheduled_z_by`] sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduledZChange {
    /// Close the register's shift every day at this Kyiv time (`HH:MM`).
    At(String),
    /// No scheduled Z (the 24 h one stays). The last time is kept for turning it back on.
    Off,
}

/// A register's scheduled Z (operator ruling 2026-12-09: "a time per register, can be turned
/// off — in addition to the mandatory Z after 24 h"). ONE implementation for both entries:
/// `prro admin set-scheduled-z` and the register's settings page of the admin UI. The
/// automatic Z reads it at its next tick; nothing else changes. Audited
/// (`ADMIN_FN_SCHEDULED_Z_SET`, with the previous value).
pub async fn set_scheduled_z_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    change: ScheduledZChange,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::scheduled_z;

    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    let previous = scheduled_z::get(pool_main, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("scheduled Z read: {e}")))?;
    let (at_minute, enabled) = match &change {
        ScheduledZChange::At(text) => (
            scheduled_z::parse_hh_mm(text)
                .ok_or_else(|| CfgAdminError::InvalidScheduledZTime(text.clone()))?,
            true,
        ),
        ScheduledZChange::Off => match &previous {
            Some(p) => (p.at_minute, false),
            // Nothing to turn off: no row is written ("no row" already means off).
            None => return Ok(()),
        },
    };
    scheduled_z::upsert(
        pool_main,
        fn_id,
        at_minute,
        enabled,
        &chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
    .await
    .map_err(|e| CfgAdminError::Infrastructure(format!("scheduled Z write: {e}")))?;
    let payload = serde_json::json!({
        "fn": fn_id,
        "enabled": enabled,
        "at": scheduled_z::minute_text(at_minute),
        "previous": previous.map(|p| serde_json::json!({
            "enabled": p.enabled,
            "at": p.at_text(),
        })),
    })
    .to_string();
    audit_info(
        pool_main,
        "operator",
        fn_id,
        "ADMIN_FN_SCHEDULED_Z_SET",
        &payload,
        actor,
    )
    .await
}

/// `prro admin set-scheduled-z`: a register's setting, so it runs beside a serving gateway
/// (`admin::open_for_settings`), whose automatic Z reads it at its next tick.
pub async fn run_set_scheduled_z(
    cfg: &Path,
    fn_id: String,
    change: ScheduledZChange,
) -> Result<(), CfgAdminError> {
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = set_scheduled_z_by(&pools.main, &fn_id, change, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

/// The audit event of a change of a register's cash-in-the-drawer-across-shifts setting.
pub const CASH_CARRY_AUDIT_EVENT: &str = "ADMIN_FN_CASH_CARRY_SET";

/// A register's cash in the drawer across shifts (operator decision 2026-12-14): `Carry` — a new
/// shift opens with the previous shift's closing drawer; `Reset` — with 0, like WebCheck (the
/// default; no row = reset). ONE implementation for both entries: `prro admin set-cash-carry` and
/// the register's settings page of the admin UI. Applies from the NEXT shift open — a shift
/// already open keeps the opening it got (the shift records the mode it opened in). The row and
/// its audit row (`ADMIN_FN_CASH_CARRY_SET`, with the previous mode in force) are written in ONE
/// short `BEGIN IMMEDIATE` transaction.
pub async fn set_cash_carry_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    mode: crate::db::repositories::cash_carry_settings::CashCarryMode,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::{audit_log, cash_carry_settings};

    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    let previous = cash_carry_settings::get_stored(pool_main, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("cash carry read: {e}")))?;
    let payload = serde_json::json!({
        "fn": fn_id,
        "mode": mode.as_cli_str(),
        "previous": previous
            .unwrap_or(cash_carry_settings::CashCarryMode::DEFAULT)
            .as_cli_str(),
        // `false` — the register had no row: the previous mode was the default.
        "previous_set": previous.is_some(),
    })
    .to_string();
    let fiscal_number = fn_id.to_string();
    let actor = actor.map(str::to_string);
    let updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            cash_carry_settings::upsert(tx, &fiscal_number, mode, &updated_at).await?;
            audit_log::append_tx(
                tx,
                "operator",
                &fiscal_number,
                CASH_CARRY_AUDIT_EVENT,
                crate::db::models::enums::Severity::Info,
                actor.as_deref(),
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|e| CfgAdminError::Infrastructure(format!("cash carry write: {e}")))
}

/// `prro admin set-cash-carry --mode carry|reset`: a register's setting, so it runs beside a
/// serving gateway (`admin::open_for_settings`), whose next shift open reads it.
pub async fn run_set_cash_carry(
    cfg: &Path,
    fn_id: String,
    mode: &str,
) -> Result<(), CfgAdminError> {
    let mode = crate::db::repositories::cash_carry_settings::CashCarryMode::from_cli_str(mode)
        .ok_or_else(|| CfgAdminError::InvalidCashCarryMode(mode.to_string()))?;
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = set_cash_carry_by(&pools.main, &fn_id, mode, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

/// The audit event of a change of how a register's cash console rounds a cash receipt.
pub const CASH_ROUNDING_AUDIT_EVENT: &str = "ADMIN_FN_CASH_ROUNDING_SET";

/// How a register's cash console rounds a cash receipt (the National Bank's resolution № 25 as
/// amended by № 115): to 10 kopecks (the default; no row = that), by the table to a whole or a half
/// hryvnia, or not at all. ONE implementation for both entries: `prro admin set-cash-rounding` and
/// the register's settings page of the admin UI. Applies from the console's NEXT receipt; the
/// ingress never reads it (a cash-register program states its own rounding). The row and its audit
/// row (`ADMIN_FN_CASH_ROUNDING_SET`, with the previous mode in force) are written in ONE short
/// `BEGIN IMMEDIATE` transaction.
pub async fn set_cash_rounding_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    mode: crate::db::repositories::cash_rounding_settings::CashRoundingMode,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::{audit_log, cash_rounding_settings};

    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    let previous = cash_rounding_settings::get_stored(pool_main, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("cash rounding read: {e}")))?;
    let payload = serde_json::json!({
        "fn": fn_id,
        "mode": mode.as_cli_str(),
        "previous": previous
            .unwrap_or(cash_rounding_settings::CashRoundingMode::DEFAULT)
            .as_cli_str(),
        // `false` — the register had no row: the previous mode was the default.
        "previous_set": previous.is_some(),
    })
    .to_string();
    let fiscal_number = fn_id.to_string();
    let actor = actor.map(str::to_string);
    let updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            cash_rounding_settings::upsert(tx, &fiscal_number, mode, &updated_at).await?;
            audit_log::append_tx(
                tx,
                "operator",
                &fiscal_number,
                CASH_ROUNDING_AUDIT_EVENT,
                crate::db::models::enums::Severity::Info,
                actor.as_deref(),
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|e| CfgAdminError::Infrastructure(format!("cash rounding write: {e}")))
}

/// `prro admin set-cash-rounding --mode ten|fifty|none`: a register's setting, so it runs beside a
/// serving gateway (`admin::open_for_settings`), whose console reads it for its next receipt.
pub async fn run_set_cash_rounding(
    cfg: &Path,
    fn_id: String,
    mode: &str,
) -> Result<(), CfgAdminError> {
    let mode =
        crate::db::repositories::cash_rounding_settings::CashRoundingMode::from_cli_str(mode)
            .ok_or_else(|| CfgAdminError::InvalidCashRoundingMode(mode.to_string()))?;
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = set_cash_rounding_by(&pools.main, &fn_id, mode, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

/// The audit event of a change of a register's settings for excisable goods.
pub const EXCISE_SALE_AUDIT_EVENT: &str = "ADMIN_FN_EXCISE_SALE_SET";

/// A register's two settings for excisable goods (operator decisions 2026-12-16), in one row:
/// - `allowed` — "sale of excisable goods is allowed": the operator's permission, turned on when
///   the register's fiscal number is entered in a licence to sell excisable goods (the Unified
///   register of licensees, Law № 3817-IX art. 34) or when the shop sells only excisable goods
///   that need no licence (wine without added spirit); without it a SALE with a line in an excise
///   tax group is refused at the ingress;
/// - `whole_units_only` — "sale by whole bottles only": the strict check of excise stamps.
///
/// `None` keeps the setting's stored value (the default when the register has no row); at least
/// one must be given. ONE implementation for both entries: `prro admin set-excise-sale` and the
/// register's settings page of the admin UI. Read by the ingress at every conversion, so it
/// applies to the next request. The row and its audit row (`ADMIN_FN_EXCISE_SALE_SET`, both
/// settings with the previous ones in force) are written in ONE short `BEGIN IMMEDIATE`
/// transaction.
pub async fn set_excise_sale_by(
    pool_main: &SqlitePool,
    fn_id: &str,
    allowed: Option<bool>,
    whole_units_only: Option<bool>,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    use crate::db::repositories::audit_log;
    use crate::db::repositories::excise_sale_settings::{self, ExciseSaleSettings};

    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    if allowed.is_none() && whole_units_only.is_none() {
        return Err(CfgAdminError::ExciseSaleNothingToChange);
    }
    ensure_fn_in_config(pool_main, fn_id).await?;
    let stored = excise_sale_settings::get_stored(pool_main, fn_id)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("excise sale read: {e}")))?;
    let previous = stored.unwrap_or(ExciseSaleSettings::DEFAULT);
    let settings = ExciseSaleSettings {
        allowed: allowed.unwrap_or(previous.allowed),
        whole_units_only: whole_units_only.unwrap_or(previous.whole_units_only),
    };
    let payload = serde_json::json!({
        "fn": fn_id,
        "allowed": settings.allowed,
        "whole_units_only": settings.whole_units_only,
        "previous": {
            "allowed": previous.allowed,
            "whole_units_only": previous.whole_units_only,
        },
        // `false` — the register had no row: the previous settings were the defaults.
        "previous_set": stored.is_some(),
    })
    .to_string();
    let fiscal_number = fn_id.to_string();
    let actor = actor.map(str::to_string);
    let updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    crate::db::tx::with_immediate(pool_main, move |tx| {
        Box::pin(async move {
            excise_sale_settings::upsert(tx, &fiscal_number, settings, &updated_at).await?;
            audit_log::append_tx(
                tx,
                "operator",
                &fiscal_number,
                EXCISE_SALE_AUDIT_EVENT,
                crate::db::models::enums::Severity::Info,
                actor.as_deref(),
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|e| CfgAdminError::Infrastructure(format!("excise sale write: {e}")))
}

/// `prro admin set-excise-sale [--allowed yes|no] [--whole-bottles yes|no]`: a register's
/// settings, so it runs beside a serving gateway (`admin::open_for_settings`), whose ingress reads
/// them at the next request. A value not given keeps the stored one; at least one is needed, and
/// a bad value is refused before anything is opened.
pub async fn run_set_excise_sale(
    cfg: &Path,
    fn_id: String,
    allowed: Option<&str>,
    whole_bottles: Option<&str>,
) -> Result<(), CfgAdminError> {
    let parse = |v: Option<&str>| {
        v.map(|s| {
            crate::db::repositories::excise_sale_settings::from_cli_str(s)
                .ok_or_else(|| CfgAdminError::InvalidExciseSale(s.to_string()))
        })
        .transpose()
    };
    let (allowed, whole_units_only) = (parse(allowed)?, parse(whole_bottles)?);
    if allowed.is_none() && whole_units_only.is_none() {
        return Err(CfgAdminError::ExciseSaleNothingToChange);
    }
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = set_excise_sale_by(&pools.main, &fn_id, allowed, whole_units_only, None).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

/// CF2 — the registers whose payment slots 1..=4 are frozen: those a `RestHttp` listener
/// serves, of the config file ([`rs2_fns_of`]) or made on the settings page. One derivation for
/// the command line and the admin page.
pub async fn rs2_fns(
    cfg: &crate::config::AppConfig,
    pool_main: &SqlitePool,
) -> Result<HashSet<String>, CfgAdminError> {
    let set = page_listeners::load(cfg, pool_main)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(format!("listeners read: {e}")))?;
    let page_made = set.listeners.into_iter().filter(|l| l.page_made);
    Ok(rs2_fns_of(cfg)
        .into_iter()
        .chain(page_made.map(|l| l.cfg.fiscal_number))
        .collect())
}

/// The registers a `RestHttp` listener of the CONFIG FILE serves.
pub fn rs2_fns_of(cfg: &crate::config::AppConfig) -> HashSet<String> {
    cfg.listeners
        .iter()
        .filter(|l| l.kind == crate::config::ListenerKind::RestHttp)
        .map(|l| l.fiscal_number.clone())
        .collect()
}

// ─── recovery: standalone bootstrap-defaults command ──────────────

/// Audit Round-1 fix (2026-05-27): explicit operator-driven
/// re-bootstrap of per-FN config defaults.  Use case: bootstrap
/// failed during `add-operator` (e.g. transient secure.db lock) and
/// the FN was registered without the 11 tax_groups + 4 payment_
/// methods + outgress_profile + useecheckmegovua flag.  Operator
/// invokes this to seed the missing rows.
///
/// The ONE entrance that switches a removed default tax group or payment form on again
/// (`bootstrap::restore_fn_defaults`): with the register's shift closed, like every change of an
/// existing one ([`change_with_shift_closed`]), and the audit row names each it switched on.  An
/// active row is not touched; no row's values are overwritten.
pub async fn bootstrap_defaults(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    fn_id: &str,
) -> Result<(), CfgAdminError> {
    if fn_id.trim().is_empty() {
        return Err(CfgAdminError::EmptyArgument("fn"));
    }
    ensure_fn_in_config(pool_main, fn_id).await?;

    let (secure, register) = (pool_secure.clone(), fn_id.to_string());
    let restored = change_with_shift_closed(
        pool_main,
        fn_id,
        CfgAdminError::DefaultsWithShiftNotClosed,
        async move { Ok(crate::runtime::bootstrap::restore_fn_defaults(&secure, &register).await) },
    )
    .await?;

    // A row that failed does not undo the ones switched on: they are named either way.
    let failed = restored.outcome.as_ref().err().map(ToString::to_string);
    let payload = serde_json::json!({
        "fn": fn_id,
        "tax_groups_switched_on": restored.tax_groups.iter()
            .map(|(tx_num, letter)| serde_json::json!({ "tx_num": tx_num, "letter": letter }))
            .collect::<Vec<_>>(),
        "payment_forms_switched_on": restored.payment_forms.iter()
            .map(|(pay_index, name)| serde_json::json!({ "pay_index": pay_index, "name": name }))
            .collect::<Vec<_>>(),
        "failed": failed,
    })
    .to_string();
    audit_info(
        pool_main,
        "operator",
        fn_id,
        "ADMIN_FN_DEFAULTS_BOOTSTRAPPED",
        &payload,
        None,
    )
    .await?;
    restored
        .outcome
        .map_err(|e| CfgAdminError::Infrastructure(format!("bootstrap_fn_defaults: {e}")))
}
