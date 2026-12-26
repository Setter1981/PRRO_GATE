//! What an EARLIER version of the gateway left in the ledger when the tax service said it held no
//! document although this one had been answered with a number. This version makes such a document
//! wait and has no such road any more, but the ledgers of the versions before it hold these rows.

use prro::db::models::enums::{DocState, Severity};
use prro::db::models::ids::DocumentId;
use prro::db::repositories::fiscal_documents::{
    TransitionOutcome, PROBE_NOT_FOUND_ESCALATION_EVENT,
};
use prro::db::repositories::{audit_log, fiscal_documents, node_state};
use prro::db::tx::with_immediate;
use sqlx::SqlitePool;

/// The `SENT` document `id` to manual reconciliation, its register to `STOP_MODE`, one Critical row —
/// in one transaction.
pub async fn escalate_not_found(pool: &SqlitePool, id: DocumentId, fiscal_number: &str) {
    let fiscal_number = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let moved = fiscal_documents::transition_state(
                tx,
                id,
                DocState::Sent,
                DocState::RequiresManualReconciliation,
            )
            .await?;
            anyhow::ensure!(moved == TransitionOutcome::Applied, "fixture: {moved:?}");
            anyhow::ensure!(
                node_state::set_mode_stop_mode_tx(tx, &fiscal_number).await?,
                "fixture: no node_state row"
            );
            let hex: String = id.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &hex,
                PROBE_NOT_FOUND_ESCALATION_EVENT,
                Severity::Critical,
                None,
                Some("{\"reason\":\"sent_not_found\",\"slice\":\"cs3-6\"}"),
            )
            .await?;
            Ok(())
        })
    })
    .await
    .expect("the escalation of an earlier version");
}
