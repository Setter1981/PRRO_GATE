//! Cashier roles: learnt from the tax service, cached, and consulted by the write path.
//!
//! By law a register has cashiers and senior cashiers (operator ruling 2026-12-06):
//!
//! | | who |
//! |---|---|
//! | sell / return in a shift | only the cashier who opened it |
//! | close the shift | the cashier who opened it, or a senior cashier |
//! | service cash in / out | only the cashier who opened it (decision 2026-12-13: E39) |
//!
//! The role is assigned at the tax service, not here: its operator list for the register
//! carries a `senior` flag per key. [`refresh_for_register`] asks for that list, finds each
//! locally loaded operator in it by the identifiers of their certificate, and rewrites the
//! cache (`cashier_roles`, migration 042) — which is what the write path reads, so the roles
//! are known offline too.
//!
//! Fail-safe by construction: an operator the service does not list, a register the service
//! has not answered for yet, a cashier with no row — all are ordinary cashiers. When the
//! service cannot be asked the cache is left as it is.
//!
//! The same answer's VAT payer number (`pn`) is compared with the register's setting
//! ([`crate::services::vat_number_check`]) — recorded and shown, never applied.

use sqlx::SqlitePool;

use crate::db::repositories::cashier_roles::{self as roles_repo, CashierRole};
use crate::doctor::live::{classify_key_role, local_key_ids, KeyRoleVerdict, MatchedBy};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// What a refresh did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refreshed {
    /// Operators written to the cache.
    pub cashiers: usize,
    /// How many of them the service lists as senior.
    pub seniors: usize,
    /// How many the service does not list at all.
    pub not_listed: usize,
}

/// Ask the tax service for the register's operators and rewrite the cached roles of
/// `operators` — `(operator_id, certificate DER)` of every operator whose key is loaded.
///
/// Network I/O: call it outside any write transaction. `Err` leaves the cache untouched.
pub async fn refresh_for_register(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    operators: &[(String, Vec<u8>)],
    now_rfc3339: &str,
) -> anyhow::Result<Refreshed> {
    let info = dps
        .info_rro(fn_sign)
        .await
        .map_err(|e| anyhow::anyhow!("infoRro for {fiscal_number}: {e:?}"))?;

    let mut roles = Vec::with_capacity(operators.len());
    let mut refreshed = Refreshed {
        cashiers: 0,
        seniors: 0,
        not_listed: 0,
    };
    for (operator_id, cert_der) in operators {
        let key = local_key_ids(cert_der)?;
        let (senior, dps_status, matched_by) = match classify_key_role(&info.operators, &key) {
            KeyRoleVerdict::Listed {
                senior,
                status,
                matched_by,
            } => (
                senior,
                Some(i64::from(status)),
                match matched_by {
                    MatchedBy::CertSerial => "CERT_SERIAL",
                    MatchedBy::SubjectKeyId => "SKI",
                },
            ),
            // Not in the list (or the list is empty): an ordinary cashier.
            _ => (false, None, "NOT_LISTED"),
        };
        refreshed.cashiers += 1;
        refreshed.seniors += usize::from(senior);
        refreshed.not_listed += usize::from(dps_status.is_none());
        roles.push(CashierRole {
            fiscal_number: fiscal_number.to_string(),
            cashier_id: operator_id.clone(),
            senior,
            dps_status,
            matched_by: matched_by.to_string(),
            refreshed_at: now_rfc3339.to_string(),
        });
    }
    roles_repo::replace_for_register(pool, fiscal_number, &roles).await?;

    // The same answer carries the VAT payer number the service holds for the register: a
    // difference from the settings is recorded (once per change) and shown, never applied.
    if let Err(e) =
        crate::services::vat_number_check::note_tax_service_number(pool, fiscal_number, &info.pn)
            .await
    {
        tracing::warn!(
            target: "prro::cashier_roles",
            fiscal_number,
            error = %e,
            "VAT payer number check: could not record the comparison"
        );
    }
    Ok(refreshed)
}
