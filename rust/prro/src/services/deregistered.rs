//! A register the tax service no longer holds (`DEREGISTERED`; bd `PRRO_GATE-6ax5`, operator's
//! decision 2026-12-27). A cancelled registration cannot be restored: the register is finished,
//! and work goes on under a new fiscal number.
//!
//! [`deregister_tx`] is the ONLY way into the mode, from any mode; there is no way out — no
//! function, no operator action, no repair at the start, and the database itself refuses one
//! (migration `060`, the trigger `node_state_deregistered_is_final`). After it the register issues
//! nothing, asks nothing and is asked about nothing: its documents keep the states they had, and
//! those not final are "undelivered because the register was deregistered" — derived
//! ([`undelivered`]), never stored.
//!
//! WHEN a register is deregistered is not decided here: only a person's action does it, and it
//! judges the tax service's readings and hands them over as the grounds
//! (`registration_check::deregister`, the one caller).

use anyhow::ensure;
use serde_json::{json, Value};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::OwnedMutexGuard;

use crate::db::models::enums::{NodeMode, Severity};
use crate::db::repositories::{audit_log, fiscal_documents, node_state};
use crate::db::tx::WriteTxConn;

/// The refusal code of every document request, the attention reason of the status, the name of
/// every refused operator action, and the kind of the Critical row [`deregister_tx`] writes.
pub const REGISTER_DEREGISTERED: &str =
    crate::services::write_path::inline_map::codes::REGISTER_DEREGISTERED;

/// A SUSPICION — the tax service said "not registered" and has not taken it back
/// (`registration_check`): the kind of the row that begins it, the attention reason of the status,
/// the `why` of a refused online document and the name of a refused action. It moves no mode; the
/// row an older version (0.2.5) wrote with a block is that block's cause
/// (`tip_block::BLOCK_CAUSE_EVENTS`).
pub const REGISTRATION_NOT_CONFIRMED: &str = "REGISTRATION_NOT_CONFIRMED";

/// The row of a request refused because its register is deregistered.
pub const REFUSED_EVENT: &str = "REGISTER_DEREGISTERED_REFUSED";

/// The row of a start that found the register's state row lost and put the mode back from
/// [`REGISTER_DEREGISTERED`]'s row ([`reinstall_after_loss_tx`]).
pub const REINSTALLED_EVENT: &str = "BOOT_LEDGER_WITHOUT_NODE_STATE_DEREGISTERED";

/// What an operator action that would send or change something is told on such a register.
pub const REFUSAL: &str =
    "the tax service no longer holds this register (DEREGISTERED) — the mode \
     is final: nothing can be sent or changed on it; register a new cash register and work under \
     its number";

pub use fiscal_documents::UndeliveredDocument;

/// What [`deregister_tx`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deregistration {
    /// The register is deregistered now; the row [`REGISTER_DEREGISTERED`] is written.
    Moved {
        mode_before: NodeMode,
        undelivered: Vec<UndeliveredDocument>,
    },
    /// It was deregistered before: nothing written.
    AlreadyDeregistered,
    /// The register has no state row: nothing written.
    NoNodeState,
}

/// Move `fiscal_number` into `DEREGISTERED`, from ANY mode, and write the ONE Critical row that
/// names every document left undelivered and the readings it rests on.
///
/// In the caller's write transaction, so that the readings are judged and the register moved as
/// one step; `_fn_gate` is the register's write lease. The caller takes it BEFORE the transaction
/// with `App::deregistration_gates` — the lease alone does not keep the drain out — and holds both
/// guards until the commit. `readings` —the tax service's answers the verdict rests on, oldest
/// first, as the caller recorded them; never empty (an `Err`, nothing written).
///
/// Only the mode changes. The shift, the offline session, the documents, the reservations, the
/// seed and the counters stay as they are.
pub async fn deregister_tx(
    tx: &mut WriteTxConn<'_>,
    _fn_gate: &OwnedMutexGuard<()>,
    fiscal_number: &str,
    readings: &[Value],
    actor: Option<&str>,
) -> anyhow::Result<Deregistration> {
    ensure!(
        !readings.is_empty(),
        "a register is deregistered only on the tax service's word: no reading was given"
    );
    let Some(before) = node_state::get_tx(tx, fiscal_number).await? else {
        return Ok(Deregistration::NoNodeState);
    };
    if before.mode == NodeMode::Deregistered {
        return Ok(Deregistration::AlreadyDeregistered);
    }
    ensure!(
        node_state::set_mode_deregistered_tx(tx, fiscal_number).await?,
        "node_state row of {fiscal_number} vanished while it was being deregistered"
    );
    let undelivered = fiscal_documents::undelivered_of_deregistered(tx, fiscal_number).await?;
    let payload = json!({
        "fiscal_number": fiscal_number,
        "mode_before": before.mode.as_str(),
        "shift_state": before.shift_state.as_str(),
        "readings": readings,
        "undelivered_count": undelivered.len(),
        "undelivered": undelivered
            .iter()
            .map(|d| json!({
                "document_id": d.document_id,
                "lnd": d.lnd,
                "doc_type": d.doc_type,
                "state": d.state,
            }))
            .collect::<Vec<_>>(),
    });
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        REGISTER_DEREGISTERED,
        Severity::Critical,
        actor,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(Deregistration::Moved {
        mode_before: before.mode,
        undelivered,
    })
}

/// The start's repair of a lost state row (`boot_phase::reconstruct_lost_node_state`): was the
/// register deregistered before the row was lost? Then the rebuilt row is `DEREGISTERED` again —
/// the ledger still holds [`deregister_tx`]'s row — with one Critical row
/// [`REINSTALLED_EVENT`]; `false` — it was not, nothing written. In the repair's transaction, on
/// the row it has just rebuilt.
pub(crate) async fn reinstall_after_loss_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> anyhow::Result<bool> {
    let ruled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ?)",
    )
    .bind(fiscal_number)
    .bind(REGISTER_DEREGISTERED)
    .fetch_one(&mut **tx)
    .await?;
    if !ruled {
        return Ok(false);
    }
    ensure!(
        node_state::set_mode_deregistered_tx(tx, fiscal_number).await?,
        "node_state row of {fiscal_number} vanished while it was being rebuilt"
    );
    let payload = json!({
        "fiscal_number": fiscal_number,
        "rationale": "node_state row LOST while the ledger survived, and the ledger holds this \
                      register's REGISTER_DEREGISTERED row: the mode is final and is put back",
    });
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        REINSTALLED_EVENT,
        Severity::Critical,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(true)
}

/// Is `fiscal_number` deregistered? A register with no state row is not.
pub async fn is_deregistered(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    is_deregistered_on(&mut conn, fiscal_number).await
}

/// [`is_deregistered`] on a connection (a transaction included).
pub async fn is_deregistered_on(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM node_state WHERE fiscal_number = ? AND mode = ?)",
    )
    .bind(fiscal_number)
    .bind(NodeMode::Deregistered.as_str())
    .fetch_one(conn)
    .await
}

/// The register's documents left undelivered because it was deregistered; empty on any other
/// register (`fiscal_documents::undelivered_of_deregistered`, the ONE definition).
pub async fn undelivered(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Vec<UndeliveredDocument>> {
    let mut conn = pool.acquire().await?;
    fiscal_documents::undelivered_of_deregistered(&mut conn, fiscal_number).await
}
