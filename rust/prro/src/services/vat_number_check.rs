//! The register's VAT payer number at the tax service, against the one in its settings.
//!
//! The register-info answer (`infoRro`, which the cashier-roles refresh already asks for)
//! carries the VAT payer number the tax service holds for the register (`pn`). It is NOT
//! taken over: the number in the settings (`fiscal_number_config.vat_payer_inn`) is what goes
//! into the documents' `TN` ([`crate::db::repositories::fiscal_number_config::header_tn`]) and
//! onto the print, and only a person changes it. When the two differ — one of them empty
//! included — the register's audit log gets ONE warning, [`VAT_NUMBER_DIFFERS_EVENT`], per
//! change of the pair (not one per refresh), and the register's page shows
//! [`VatNumberDifference::page_line`]; when they agree again after that, ONE info row,
//! [`VAT_NUMBER_AGREES_EVENT`], closes it. The latest of these two rows is the state: no
//! table of its own.

use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, fiscal_number_config};

/// The audit entity of both events (the register's own rows).
pub const AUDIT_ENTITY: &str = "fn";
/// The tax service's VAT payer number of the register differs from the settings'.
pub const VAT_NUMBER_DIFFERS_EVENT: &str = "VAT_NUMBER_DIFFERS_FROM_TAX_SERVICE";
/// After a difference, the two agree again.
pub const VAT_NUMBER_AGREES_EVENT: &str = "VAT_NUMBER_AGREES_WITH_TAX_SERVICE";

/// The two numbers, when they differ. Empty — that side has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VatNumberDifference {
    /// The tax service's `pn`.
    pub tax_service: String,
    /// The settings' `vat_payer_inn`.
    pub configured: String,
}

impl VatNumberDifference {
    /// «ДПС: номер платника ПДВ — …; у налаштуваннях — …» (plain text; the page escapes it).
    pub fn page_line(&self) -> String {
        let or_none = |v: &str| {
            if v.is_empty() {
                "немає".to_string()
            } else {
                v.to_string()
            }
        };
        format!(
            "ДПС: номер платника ПДВ — {}; у налаштуваннях — {}",
            or_none(&self.tax_service),
            or_none(&self.configured)
        )
    }
}

/// What [`note_tax_service_number`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noted {
    /// The two agree, and nothing was open: no row.
    Agree,
    /// They differ, and this pair is new: one [`VAT_NUMBER_DIFFERS_EVENT`] row.
    Differs,
    /// They differ as already recorded: no row.
    StillDiffers,
    /// They agree after a difference: one [`VAT_NUMBER_AGREES_EVENT`] row.
    AgreeAgain,
    /// The register is not in the settings: nothing compared.
    UnknownRegister,
}

/// Compare `tax_service_pn` (the register-info answer's `pn`) with the register's setting and
/// record what changed. Changes no setting and nothing that goes into a document.
pub async fn note_tax_service_number(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax_service_pn: &str,
) -> sqlx::Result<Noted> {
    let Some(cfg) = fiscal_number_config::get(pool, fiscal_number).await? else {
        return Ok(Noted::UnknownRegister);
    };
    let now = VatNumberDifference {
        tax_service: tax_service_pn.trim().to_string(),
        configured: cfg
            .vat_payer_inn
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string(),
    };
    let open = current_difference(pool, fiscal_number).await?;
    if now.tax_service == now.configured {
        if open.is_none() {
            return Ok(Noted::Agree);
        }
        append(
            pool,
            fiscal_number,
            VAT_NUMBER_AGREES_EVENT,
            Severity::Info,
            &now,
        )
        .await?;
        return Ok(Noted::AgreeAgain);
    }
    if open.as_ref() == Some(&now) {
        return Ok(Noted::StillDiffers);
    }
    append(
        pool,
        fiscal_number,
        VAT_NUMBER_DIFFERS_EVENT,
        Severity::Warning,
        &now,
    )
    .await?;
    Ok(Noted::Differs)
}

/// The difference on record for the register: the latest of the two events, when it is
/// [`VAT_NUMBER_DIFFERS_EVENT`]. Read-only.
pub async fn current_difference(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<VatNumberDifference>> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT -
    // unique and strictly increasing in insertion order, so "the latest row" has exactly one
    // winner and it is the row written last.
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, event_payload_json FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? AND event_type IN (?, ?) \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(AUDIT_ENTITY)
    .bind(fiscal_number)
    .bind(VAT_NUMBER_DIFFERS_EVENT)
    .bind(VAT_NUMBER_AGREES_EVENT)
    .fetch_optional(pool)
    .await?;
    let Some((event, payload)) = row else {
        return Ok(None);
    };
    if event != VAT_NUMBER_DIFFERS_EVENT {
        return Ok(None);
    }
    let value: serde_json::Value = payload
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let text = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    Ok(Some(VatNumberDifference {
        tax_service: text("tax_service_pn"),
        configured: text("vat_payer_inn"),
    }))
}

async fn append(
    pool: &SqlitePool,
    fiscal_number: &str,
    event: &str,
    severity: Severity,
    d: &VatNumberDifference,
) -> sqlx::Result<i64> {
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "tax_service_pn": d.tax_service,
        "vat_payer_inn": d.configured,
    })
    .to_string();
    audit_log::append(
        pool,
        AUDIT_ENTITY,
        fiscal_number,
        event,
        severity,
        None,
        Some(&payload),
    )
    .await
}
