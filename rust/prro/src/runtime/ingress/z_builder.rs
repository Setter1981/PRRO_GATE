//! RS-3 A1Z — the Z-class (`Z_REPORT` / `SHIFT_CLOSE`) write-path units.
//!
//! Unlike the pure non-Z [`build_canonical`](super::canonical_builder::build_canonical),
//! the Z path is ledger-touching + has a pre-aggregation QUIESCENCE step.
//! A1Z ships three units (the future A2 dispatcher orchestrates them):
//!   - [`super::convert::aggregate_z_payload`] — read the shift ledger →
//!     aggregated `ZReportJson` (done in part 1);
//!   - [`quiesce_shift_before_z`] — finalize inline-finalizable in-flight
//!     receipts so the aggregate is complete, or refuse;
//!   - [`build_z_canonical`] — build the D5 DUAL-HASH command from the inbox
//!     row + the aggregated payload.
//!
//! QUIESCENCE IS DELIBERATELY NARROW (operator-locked) — it is NOT a drain /
//! reaper / dispatcher. It finalizes ONLY `KVT2` docs (via
//! [`stage_finalize::run`], a short DB tx with NO network/crypto), then
//! REFUSES to aggregate while ANY other in-flight receipt remains. `SENT` /
//! `KVT1` need the runtime KVT2-confirm / lastChk path; `SENDING` must NOT be
//! re-pushed (duplicate risk) — those surface as `Pending`, never finalized
//! here. Two exemptions stand above it, in [`z_gate`], which both the request's Z and the automatic
//! Z ask: receipts that wait only for the tax service's confirmation (offline; online over 24 h),
//! and the held receipt an offline register sells over. NO drain / B1 / DPS / send / sign / crypto
//! runs inside quiescence, so invariant #1 holds and the A1Z boundary stays sharp.

use crate::db::models::enums::{DocState, DocType, NodeMode};
use crate::db::models::ids::{CashierId, DocumentId, DriverId, ShiftId};
use crate::db::repositories::ingress_inbox::InboxRow;
use crate::db::repositories::{fiscal_documents, node_state};
use crate::runtime::ingress::canonical_builder::BuildReject;
use crate::runtime::ingress::convert::ConvertedPayload;
use crate::services::offline_sync::drain_interrupt;
use crate::services::time_budget::{self, Clock};
use crate::services::write_path::stage_finalize;
use crate::services::write_path::types::{
    CanonicalFiscalCommand, UnconfirmedKind, UnconfirmedReceipt,
};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

/// RS-3 A2 RELEASE GATE (wide-audit HIGH / AUDIT5-CRIT-2).  The Z surface is now
/// COMPLETE for this gateway's contour, so live Z dispatch is enabled (PR-Z2):
///   - **TXS** (tax-group turnover) landed in PR-Z1 — `derive_z_report_tax_summaries`
///     aggregates the shift's stored items into canonical tax groups.
///   - **IO** (service in/out) is aggregated from the shift's `SERVICE_IN` /
///     `SERVICE_OUT` documents (`cash_ledger::sum_shift_cash`).
///   - **EPZ** is the count and sum of the shift's cash advances
///     (the same) — and of nothing else: WebCheck counts
///     `DOCTYPE = '-8'` documents only (`Reports.cs:281`).
///   - A card SALE/RETURN whose payment carries an `acquirer_slip` is reported
///     where every payment is: in the per-form sums (`<M>`).  The slip's
///     requisites go on the receipt's own payment row, not into the Z.
///
/// ⚠️ COUPLING (STOP-S2): every operation the ingress accepts must have its
/// Z-half, or a live close-shift signs a Z that OMITS real turnover.  Opening a
/// new kind of operation at ingress means extending the surface IN THE SAME
/// CHANGE (or flipping this back to `false`).  The coupling-pin
/// `z_surface_flip_is_coupled_to_ingress_guards` drives the accepted kinds to
/// the write path; `tests/acquirer_slip_on_sale.rs` pins the card sale's Z-half.  The
/// tripwire `z_live_dispatch_is_gated_until_full_z_surface` pins this flip as the
/// deliberate release decision it is.
pub const FULL_Z_SURFACE_READY: bool = true;

/// Typed fail-closed error for a live Z dispatch attempted before the full Z
/// surface (TXS / IO / EPZ) exists. See [`FULL_Z_SURFACE_READY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZSurfaceNotReady;

impl std::fmt::Display for ZSurfaceNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "live Z dispatch refused: the full Z report surface (TXS/IO/EPZ) is not yet \
             implemented (W4-Z2); the aggregate is summary-only"
        )
    }
}

/// A2 release gate: `Ok(())` once the full Z surface exists, else
/// `Err(ZSurfaceNotReady)`. The A2 dispatcher MUST call this before driving a
/// live Z_REPORT / SHIFT_CLOSE through aggregate/sign.
pub fn ensure_full_z_surface_ready() -> Result<(), ZSurfaceNotReady> {
    if FULL_Z_SURFACE_READY {
        Ok(())
    } else {
        Err(ZSurfaceNotReady)
    }
}

/// Outcome of the pre-aggregation quiescence pass for a shift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuiescenceOutcome {
    /// No blocking in-flight receipt remains — the ledger is complete and the
    /// Z may aggregate.
    Clear,
    /// In-flight receipts remain that A1Z must NOT finalize itself (they need
    /// the runtime KVT2-confirm / send path, or must not be re-pushed). The
    /// caller returns IN_PROGRESS / `Z_QUIESCENCE_PENDING` WITHOUT creating a
    /// Z doc; the Z retries once the runtime drives them issued.
    Pending {
        blocking: Vec<(DocumentId, DocState)>,
    },
}

/// Quiesce a shift before its Z aggregates: finalize the ONLY
/// inline-finalizable in-flight state (`KVT2`, via [`stage_finalize::run`] —
/// short DB tx, no IO), then re-read. If any blocking in-flight receipt
/// remains, return [`QuiescenceOutcome::Pending`] (the caller must NOT
/// aggregate / create the Z doc).
///
/// Pending receipts are read in MAC-chain order (`ORDER BY lnd`) so the KVT2
/// finalize pass respects the cross-doc hash chain. MUST run inside the
/// caller's ALREADY-HELD per-FN fiscalize gate (A4) — it does its own SHORT
/// transactions and MUST NOT call the drain loop / B1 reaper (which would
/// re-acquire the same gate → deadlock).
pub async fn quiesce_shift_before_z(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<QuiescenceOutcome> {
    // Pass 1 — inline-finalize ONLY the LEADING CONTIGUOUS run of KVT2 docs
    // (in lnd order). The cross-doc MAC chain advances strictly in lnd order:
    // a KVT2 doc can only finalize once every PRIOR doc is Acked (stage_finalize
    // chain-seed guard). So the first NON-KVT2 in-flight receipt blocks the
    // chain — every later receipt is chain-seed-blocked behind it. Stop there
    // (do NOT attempt to finalize a KVT2 sitting behind an earlier blocker —
    // that would turn a recoverable "Z not ready yet" into a hard error); the
    // refetch below then reports Pending.
    let pending = fiscal_documents::list_shift_pending_receipts_for_z_quiescence(
        pool,
        fiscal_number,
        shift_id,
    )
    .await?;
    for (doc_id, state) in &pending {
        if *state != DocState::Kvt2 {
            break;
        }
        // stage_finalize::run owns its own `with_immediate`; Kvt2 → Ack +
        // bookkeeping, no network/crypto. A non-`Acked` Ok-outcome (e.g. a
        // raced StateConflict) is caught by the refetch below; only a true
        // Err propagates (rolls back that doc's finalize tx).
        stage_finalize::run(pool, *doc_id)
            .await
            .map_err(|e| anyhow::anyhow!("z-quiescence finalize {doc_id:?}: {e}"))?;
    }
    // Pass 2 — re-read. Anything still in-flight blocks aggregation.
    let still = fiscal_documents::list_shift_pending_receipts_for_z_quiescence(
        pool,
        fiscal_number,
        shift_id,
    )
    .await?;
    if still.is_empty() {
        Ok(QuiescenceOutcome::Clear)
    } else {
        Ok(QuiescenceOutcome::Pending { blocking: still })
    }
}

/// What [`z_gate`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZGate {
    /// The Z may aggregate. `over_unconfirmed`: the receipts it is let through over by an
    /// exemption, by local number — empty for an ordinary Z. Stage 1 records them
    /// (`Z_OVER_UNCONFIRMED_DOCUMENT`).
    Passed {
        over_unconfirmed: Vec<UnconfirmedReceipt>,
    },
    /// [`QuiescenceOutcome::Pending`]: the Z waits.
    Pending {
        blocking: Vec<(DocumentId, DocState)>,
    },
}

/// THE Z gate, of a requested Z / close and of the automatic Z alike: [`quiesce_shift_before_z`],
/// with an exemption (closing the shift in time matters more than waiting for the document). A Z
/// that would wait is let through when EVERY blocking document is of one of these kinds; a mix is
/// fine.
/// - NUMBERED (operator's decisions 2026-12-25 and -27): it waits only for the tax service's
///   confirmation ([`fiscal_documents::awaits_only_confirmation`]). `OFFLINE` — it cannot be
///   confirmed until the link is back — at any age of the shift. `ONLINE` — the tax service's answer
///   about it stays behind or does not come — only once the shift is over 24 h, by the function the
///   limit and the automatic Z use ([`time_budget::Budgets::shift_over_24h`]), whatever the config's
///   toggle says: there the age is all that tells such a receipt from one sent a second ago, whose
///   confirmation an ordinary Z waits for.
/// - HELD (operator's decision 2026-12-27, bd `PRRO_GATE-hdgz`): THE resting hold the register sells
///   offline over ([`drain_interrupt::document_sold_over_now`], over the write path's own fence
///   exemption) — an online receipt whose answer was lost, or an offline one whose delivery was
///   interrupted; `OFFLINE` by that function's own condition, at any age of the shift. Not here, so
///   it blocks as ever: a hold that waits for a person, a document on its way (`SENDING`, no resting
///   hold), and any hold of a register that is not `OFFLINE`.
///
/// Such a receipt is summed in: a numbered one and an offline one are in the turnover, an online
/// held one is counted from this Z on (`fiscal_documents::counted_in_shift_sums`) — it ends issued
/// in nearly every case. The documents are settled afterwards, as they would have been. Under the
/// caller's per-FN lease, like the strict gate: nothing moves between this answer and the mint.
/// Reads and the strict gate's short transactions only.
pub async fn z_gate(
    pool: &SqlitePool,
    clock: &dyn Clock,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<ZGate> {
    let blocking = match quiesce_shift_before_z(pool, fiscal_number, shift_id).await? {
        QuiescenceOutcome::Clear => {
            return Ok(ZGate::Passed {
                over_unconfirmed: Vec::new(),
            })
        }
        QuiescenceOutcome::Pending { blocking } => blocking,
    };
    let exempt = match node_state::get(pool, fiscal_number)
        .await?
        .map(|ns| ns.mode)
    {
        Some(NodeMode::Offline) => true,
        Some(NodeMode::Online) => time_budget::compute_budgets_for_fn(pool, clock, fiscal_number)
            .await?
            .shift_over_24h(),
        _ => false,
    };
    if !exempt {
        return Ok(ZGate::Pending { blocking });
    }
    let held = drain_interrupt::document_sold_over_now(pool, fiscal_number).await?;
    let mut over_unconfirmed = Vec::with_capacity(blocking.len());
    for (document_id, state) in &blocking {
        let facts = fiscal_documents::local_number_and_fiscal_numbers(pool, *document_id).await?;
        let Some((lnd, offline_fiscal_no, server_fiscal_no)) = facts else {
            return Ok(ZGate::Pending { blocking });
        };
        let kind = if fiscal_documents::awaits_only_confirmation(
            *state,
            offline_fiscal_no,
            server_fiscal_no.as_deref(),
        ) {
            UnconfirmedKind::Numbered
        } else if held.as_deref() == Some(&document_id.as_bytes()[..]) {
            match offline_fiscal_no {
                None => UnconfirmedKind::HeldOnline,
                Some(_) => UnconfirmedKind::HeldOffline,
            }
        } else {
            return Ok(ZGate::Pending { blocking });
        };
        over_unconfirmed.push(UnconfirmedReceipt {
            document_id: *document_id,
            state: *state,
            lnd,
            server_fiscal_no,
            kind,
        });
    }
    Ok(ZGate::Passed { over_unconfirmed })
}

/// Build the Z-class [`CanonicalFiscalCommand`] from the inbox row + the
/// aggregated payload ([`super::convert::aggregate_z_payload`]).
///
/// D5 DUAL-HASH:
///   - `source_sha256` = the inbox WIRE-intent hash (verified == a fresh
///     sha256 over the wire `payload_json`, same integrity gate as non-Z);
///   - `payload_json` = the AGGREGATED `ZReportJson` body;
///   - `payload_sha256_canonical` = `hash(aggregated)` (from the aggregation).
///
/// The two diverge for Z (that is the whole point of D5). The same
/// recovery-identity null-contract as non-Z applies (driver_id required,
/// business_ts required + trimmed; cashier optional). Z carries no wire total.
pub fn build_z_canonical(
    row: &InboxRow,
    aggregated: &ConvertedPayload,
) -> Result<CanonicalFiscalCommand, BuildReject> {
    let doc_type = match row.operation_type.as_str() {
        "Z_REPORT" => DocType::ZReport,
        "SHIFT_CLOSE" => DocType::ShiftClose,
        other => {
            return Err(BuildReject::UnsupportedOperation {
                operation_type: other.to_string(),
            })
        }
    };

    // Source-integrity gate: the WIRE payload must match the WIRE hash (the
    // inbox carries both).
    let computed_source: [u8; 32] = Sha256::digest(row.payload_json.as_bytes()).into();
    if computed_source != row.payload_sha256_canonical {
        return Err(BuildReject::PayloadHashMismatch);
    }

    // Aggregated-body integrity gate (review MEDIUM): the builder is the last
    // PURE boundary before stage 1 persists the document hash, so do NOT trust
    // the caller's `aggregated.payload_sha256_canonical` — recompute it over
    // `aggregated.payload_json` and reject a mismatch, so a bad / stale
    // ConvertedPayload can never persist payload_json=A with hash=B.
    let computed_aggregated: [u8; 32] = Sha256::digest(aggregated.payload_json.as_bytes()).into();
    if computed_aggregated != aggregated.payload_sha256_canonical {
        return Err(BuildReject::PayloadHashMismatch);
    }

    let driver_raw = row
        .driver_id
        .as_deref()
        .ok_or(BuildReject::MissingDriverId)?;
    let driver_id = DriverId::new(driver_raw)
        .map_err(|_| BuildReject::InvalidIdentity { field: "driver_id" })?;

    let business_ts = match row.business_ts.as_deref().map(str::trim) {
        Some(ts) if !ts.is_empty() => ts.to_string(),
        _ => return Err(BuildReject::MissingBusinessTs),
    };

    let signed_by_cashier_id = row
        .signed_by_cashier_id
        .as_deref()
        .map(CashierId::new)
        .transpose()
        .map_err(|_| BuildReject::InvalidIdentity {
            field: "signed_by_cashier_id",
        })?;

    Ok(CanonicalFiscalCommand {
        doc_type,
        business_ts,
        // Z closes a shift — no wire-declared total (the aggregate carries the
        // computed turnover in its payload).
        total_sum_kop: None,
        payload_json: aggregated.payload_json.clone(),
        // D5: canonical = the RECOMPUTED hash of the AGGREGATED body (verified
        // == the caller's above); source = wire hash.
        payload_sha256_canonical: computed_aggregated,
        source_sha256: row.payload_sha256_canonical,
        signed_by_cashier_id,
        driver_id: Some(driver_id),
    })
}
