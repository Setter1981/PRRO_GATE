//! CS-3 S7-1 — shared apply orchestration (Q3 / FIX-C).
//!
//! `apply_recorded_outcome` is the SINGLE apply entry-point called by BOTH
//! the live cutover (`stage_send::run_one_attempt`) and the boot pass
//! (`reservation_boot_pass::apply_one`).  It:
//!
//! 1. Loads the durable doc/shift context **outside** any write-tx (invariant #1).
//! 2. Opens ONE `BEGIN IMMEDIATE`: runs `apply_outcome` (repo), then fires the
//!    online shift edges 3/10 when the apply actually released an Accepted doc.
//!    The closing cash of edge 10 is persisted by the transition service in that
//!    same envelope (`shift::transition::apply_shift_transition`, the one writer
//!    for every close by a closing document — live, operator-ruled or drained).
//!
//! **Error contract — FIX-C:** the return type is `anyhow::Result<ApplyResult>`.
//! `apply_outcome(tx).await.map_err(anyhow::Error::from)?` preserves the
//! `ApplyError` as the anyhow *source*, so the boot consumer's
//! `downcast_ref::<ApplyError>()` still classifies `HeldNotAutoRelease` and
//! `NodeStateMissing` correctly.  A `HeldNotAutoRelease` (the normal result for
//! `-12`/`-6`/SubmittedUnknown) propagates **as-is** — the caller treats it as
//! an expected hold.  No `ApplyOrchestrationError` type exists; it was
//! explicitly rejected (FIX-C).
//!
//! **ACTIVE** (CS-3 S7-1 cutover + B3 re-audit fix): wired by BOTH callers —
//! `stage_send::run_one_attempt` (the live send path) and
//! `reservation_boot_pass::apply_one` (crash-resume). The boot path previously
//! called `apply_outcome` directly and SKIPPED the shift edges (re-audit
//! external-F1 / internal-B3); routing it here closes that gap.

use sqlx::SqlitePool;

use crate::db::models::enums::ShiftState;
use crate::db::models::ids::{DocumentId, ShiftId};
use crate::db::repositories::delivery_reservation::{self, ApplyResult, ReservationId};
use crate::db::tx::with_immediate;

// ─── Context loaded before the write-tx ──────────────────────────────────────

struct ApplyContext {
    fiscal_number: String,
    document_id: DocumentId,
    doc_type: String, // TEXT as stored: 'SELL'/'SHIFT_OPEN'/'Z_REPORT'/'SHIFT_CLOSE'/…
    shift_id: Option<ShiftId>,
    online: bool, // offline_fiscal_no IS NULL
}

/// Load the durable context this apply needs for the shift edge, OUTSIDE the
/// write-tx (read-only pool reads, invariant #1 OK).
///
/// Returns `None` if the reservation is NOT in `OUTCOME_OBSERVED + PENDING_APPLY`
/// state — the caller treats that as a benign skip (apply_outcome's own
/// idempotency / NotPendingApply handles it).
async fn load_apply_context(
    pool: &SqlitePool,
    reservation_id: ReservationId,
) -> anyhow::Result<Option<ApplyContext>> {
    // Read from delivery_reservation.
    let dr: Option<(String, String, Option<String>, Vec<u8>)> = sqlx::query_as(
        "SELECT state, fiscal_number, apply_state, document_id \
         FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(pool)
    .await?;

    let (state, fiscal_number, apply_state, doc_id_blob) = match dr {
        None => return Ok(None),
        Some(row) => row,
    };

    // Only proceed when the reservation is OUTCOME_OBSERVED + PENDING_APPLY.
    // Otherwise let apply_outcome handle idempotency.
    if !(state == "OUTCOME_OBSERVED" && apply_state.as_deref() == Some("PENDING_APPLY")) {
        return Ok(None);
    }

    let doc_id_arr: [u8; 16] = doc_id_blob
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("apply_orchestration: document_id blob is not 16 bytes"))?;
    let document_id = DocumentId::from_bytes(doc_id_arr);

    // Read from fiscal_documents.
    let fd: Option<(String, Option<Vec<u8>>, Option<i64>)> = sqlx::query_as(
        "SELECT doc_type, shift_id, offline_fiscal_no \
         FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(&doc_id_blob)
    .fetch_optional(pool)
    .await?;

    let (doc_type, shift_id_blob, offline_fiscal_no) = match fd {
        None => {
            // Document gone — let apply_outcome fail gracefully.
            return Ok(None);
        }
        Some(row) => row,
    };

    // Construct ShiftId from the 16-byte blob, mirroring fiscal_documents.rs fetch_send_inputs_tx.
    let shift_id: Option<ShiftId> = shift_id_blob
        .map(|blob| {
            let arr: [u8; 16] = blob.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!("apply_orchestration: shift_id blob is not 16 bytes")
            })?;
            Ok::<ShiftId, anyhow::Error>(ShiftId::from_bytes(arr))
        })
        .transpose()?;

    Ok(Some(ApplyContext {
        fiscal_number,
        document_id,
        doc_type,
        shift_id,
        online: offline_fiscal_no.is_none(),
    }))
}

// ─── Public entry-point ───────────────────────────────────────────────────────

/// Apply a recorded delivery-reservation outcome, firing the online shift edges
/// (3/10) when the apply released an Accepted doc.
///
/// **Error contract (FIX-C):** returns `anyhow::Result<ApplyResult>`.  An
/// `ApplyError::HeldNotAutoRelease` propagates as an anyhow error whose
/// `downcast_ref::<ApplyError>()` is `Some(HeldNotAutoRelease)` — this is the
/// EXPECTED result for `-12`/`-6`/SubmittedUnknown holds and the boot consumer
/// MUST treat it as non-fatal.
///
/// **LIVE since the S7-1 cutover (#336):** called by `stage_send.rs:1992` (live send) and
/// `reservation_boot_pass.rs:98` (boot) — the single apply funnel.
pub async fn apply_recorded_outcome(
    pool: &SqlitePool,
    reservation_id: ReservationId,
) -> anyhow::Result<ApplyResult> {
    // (0) Load context OUTSIDE the write-tx (invariant #1).
    let ctx_opt = load_apply_context(pool, reservation_id).await?;

    // (1) ONE BEGIN IMMEDIATE: apply_outcome (repo) + shift edge (+ the closing cash of
    //     edge 10, persisted by the transition service inside this envelope).
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // Apply the reservation (CAS, SFN stamp, seed advance, node effects).
            let res = delivery_reservation::apply_outcome(tx, reservation_id)
                .await
                .map_err(anyhow::Error::from)?;

            // Fire shift edge only when:
            //   - apply actually released something (`res.applied`)
            //   - the doc is online-origin (ctx.online — drain owns offline edges)
            //   - apply stamped a server_fiscal_no (== the Accepted discriminator)
            if let Some(ctx) = ctx_opt {
                if res.applied && ctx.online && res.server_fiscal_no.is_some() {
                    match ctx.doc_type.as_str() {
                        "SHIFT_OPEN" => {
                            super::stage_send::confirm_shift_edge(
                                tx,
                                &ctx.fiscal_number,
                                ctx.shift_id,
                                ctx.document_id,
                                ShiftState::Opening,
                                ShiftState::Opened,
                                "edge3_open",
                            )
                            .await?;
                        }
                        "Z_REPORT" | "SHIFT_CLOSE" => {
                            super::stage_send::confirm_shift_edge(
                                tx,
                                &ctx.fiscal_number,
                                ctx.shift_id,
                                ctx.document_id,
                                ShiftState::Closing,
                                ShiftState::Closed,
                                "edge10_close",
                            )
                            .await?;
                        }
                        _ => {}
                    }
                }
            }

            Ok::<ApplyResult, anyhow::Error>(res)
        })
    })
    .await
}
