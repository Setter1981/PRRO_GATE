//! What a STOPPED register waits for: a person, or only the tax service.
//!
//! A register is `STOP_MODE` for two different reasons. Either a person has to act, or a document's
//! answer was lost and the held resolver settles it by itself as soon as the tax service answers.
//! The till program and the cashier must do different things (call a person / just wait), so the two
//! have a refusal code and an attention reason each. The question is answered here, once
//! ([`waits_for_the_tax_service`]); every place that refuses a request because the register is
//! stopped, and the status, ask it — but the offline ack's (`write_path::inline`), where the
//! offline-issuance fence refuses first over any hold.
//!
//! Reads only: no write, no wire call, nothing decided about the document.

use sqlx::{SqliteConnection, SqlitePool};

use crate::db::models::enums::NodeMode;
use crate::runtime::ingress::seam::FiscalError;
use crate::services::reconciliation::held_resolution::hold_waits_for_the_tax_service;
use crate::services::write_path::inline_map::codes;

/// Is `fiscal_number` stopped (`STOP_MODE`) over a hold the held resolver may still settle by itself
/// (`held_resolution::hold_waits_for_the_tax_service`)? `false` — not stopped, no hold, or the hold
/// is a person's. The register's mode belongs to the answer: over the same resting hold a register
/// may be selling offline.
pub async fn waits_for_the_tax_service(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let stopped: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM node_state WHERE fiscal_number = ? AND mode = ?)",
    )
    .bind(fiscal_number)
    .bind(NodeMode::StopMode.as_str())
    .fetch_one(&mut *conn)
    .await?;
    if !stopped {
        return Ok(false);
    }
    Ok(hold_waits_for_the_tax_service(conn, fiscal_number)
        .await?
        .is_some())
}

/// The code a refusal of `fiscal_number` answers instead of `code`: `NODE_STOP_MODE` becomes
/// `NODE_WAITS_TAX_SERVICE` over a stop that only waits for the tax service; any other code is
/// itself. A failed read keeps `NODE_STOP_MODE`: calling a person in vain is the harmless mistake.
pub(crate) async fn refusal_code(
    pool: &SqlitePool,
    fiscal_number: &str,
    code: &'static str,
) -> &'static str {
    if code != codes::NODE_STOP_MODE {
        return code;
    }
    // Boxed: the write path's future is close to the stack's limit.
    let asked = Box::pin(async {
        let mut conn = pool.acquire().await?;
        waits_for_the_tax_service(&mut conn, fiscal_number).await
    });
    match asked.await {
        Ok(true) => codes::NODE_WAITS_TAX_SERVICE,
        Ok(false) => code,
        Err(error) => {
            tracing::warn!(
                fiscal_number,
                %error,
                "what the stopped register waits for could not be read; answering NODE_STOP_MODE"
            );
            code
        }
    }
}

/// [`refusal_code`] applied to a refusal the pure mapping already made.
pub(crate) async fn name_the_stop(
    pool: &SqlitePool,
    fiscal_number: &str,
    refusal: FiscalError,
) -> FiscalError {
    match refusal {
        FiscalError::OfflineRefused { request_id, code } => FiscalError::OfflineRefused {
            request_id,
            code: refusal_code(pool, fiscal_number, code).await,
        },
        other => other,
    }
}
