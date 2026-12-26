//! What a refusal "try again later" does with its request's inbox row.
//!
//! The ingress promises: `503` = nothing was issued, send the SAME request again later. A
//! refusal decided while the row is still `NEW` has always kept that promise
//! (`inline::release_refused_request`); one decided AFTER the lease (`stage_acquire`'s guards, a
//! Z over unsettled receipts, a senior cashier's Z the tax service could not be asked for) wrote
//! the row `REJECTED`, and the same request was then answered `422 INBOX_REJECTED` for ever. With
//! [`TryAgainKey::Freed`] such a refusal deletes the row instead, in the refusal's own
//! transaction — the lease, the refusal's audit row and the delete are one commit, so nobody ever
//! sees the request recorded as refused, and a crash leaves either nothing or the whole.
//!
//! Which refusals: the ones whose code is answered `503` ([`is_try_again`], the handler's own
//! map), and only while NO document stands under the request id. A request that minted one keeps
//! its row and is answered from the ledger.

use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, ingress_inbox};
use crate::db::tx::WriteTxConn;
use crate::runtime::ingress::handler::http_status_for_error_code;

/// The row of a request refused with a "try again later" code and no document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TryAgainKey {
    /// Kept, `REJECTED`: the gateway's own requests (the automatic Z, a session BEGIN, the offline
    /// re-issue of a send that never left), whose recorded rows are counted as attempts
    /// (`internal_attempts`), and every direct caller of a stage.
    #[default]
    Recorded,
    /// Deleted: a request from the ingress. Set by the ingress binding only
    /// (`TimeBudgetGate::with_try_again_key_freed`).
    Freed,
}

/// Is `code` answered `503` — "nothing was issued, send the same request again later"?
pub(crate) fn is_try_again(code: &str) -> bool {
    http_status_for_error_code(code) == 503
}

/// Free the key of the request `request_id`, refused with `code` in this transaction, whose row
/// this transaction leased. `true` — the row is gone, with one Info audit row
/// `INGRESS_NEW_ROW_RELEASED` (the same row `inline::release_refused_request` writes); `false` —
/// nothing was done (the row is to be recorded, the code is no "try again", or a document stands
/// under the request) and the caller marks the row `REJECTED`. Pure SQL (invariant #1).
pub(crate) async fn free_refused_tx(
    tx: &mut WriteTxConn<'_>,
    key: TryAgainKey,
    request_id: &[u8; 16],
    code: &'static str,
) -> anyhow::Result<bool> {
    if key != TryAgainKey::Freed || !is_try_again(code) {
        return Ok(false);
    }
    let Some((fiscal_number, operation_type)) =
        ingress_inbox::delete_leased_without_document_tx(tx, request_id).await?
    else {
        return Ok(false);
    };
    let id_hex = crate::runtime::ingress::dto::request_id_to_string(request_id);
    let payload = serde_json::json!({
        "request_id": id_hex,
        "fiscal_number": fiscal_number,
        "operation_type": operation_type,
        "code": code,
    })
    .to_string();
    audit_log::append_tx(
        tx,
        "ingress_inbox",
        &id_hex,
        "INGRESS_NEW_ROW_RELEASED",
        Severity::Info,
        None,
        Some(&payload),
    )
    .await?;
    Ok(true)
}
