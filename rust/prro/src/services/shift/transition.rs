//! RS-3 C1 — the single shift-state transition-service.
//!
//! Per the pilot Q1-A′ decision (`shifts` table is WRITE-primary,
//! `node_state.shift_state` / `current_shift_id` is a READ-projection),
//! every shift-state mutation that must keep the node_state projection in
//! lock-step (m3b-shift-state-expansion.md §5 load-bearing mirror
//! invariant) goes through THIS module — and nowhere else.
//!
//! Before C1, two paths hand-wrote the `shifts` transition + the
//! `node_state` projection mirror as adjacent statements: the offline
//! drain (`offline_sync/backlog_drain.rs` escalate-to-manual + the W9b
//! finalization shift ladder) and boot reconciliation
//! (`reconciliation/boot_phase.rs` orphan-shift quarantine). C1 hoists
//! the projection write into named helpers here so the primary↔projection
//! pairing is enforced in one place. A drift-guard test
//! (`tests/shift_transition_service_is_sole_node_state_writer.rs`) asserts
//! no other module raw-writes the shift projection.
//!
//! Invariant #1 (no network/crypto inside a write transaction) holds:
//! every function here is pure SQL on the caller's `WriteTxConn` — the
//! caller owns the `with_immediate` envelope and the atomicity.

use crate::db::models::enums::{Severity, ShiftState};
use crate::db::models::ids::ShiftId;
use crate::db::repositories::audit_log;
use crate::db::repositories::cash_carry_settings::CashCarryMode;
use crate::db::repositories::shifts::{self, ShiftRow, TransitionOutcome};
use crate::db::tx::WriteTxConn;
use crate::db::types::DbShiftId;
use crate::services::cash_ledger;
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// Apply a whitelisted 9-state shift transition AND mirror the
/// `node_state` read-projection, atomically inside the caller's
/// `with_immediate` envelope.
///
/// The shift CAS uses [`shifts::transition_state`] (whitelist + CAS on
/// `(shift_id, from)`); on [`TransitionOutcome::Applied`] the projection
/// is mirrored with a CAS-guarded UPDATE keyed on
/// `(fiscal_number, current_shift_id, from)` so a concurrent writer
/// cannot smuggle a different shift state past the mirror. On any
/// non-`Applied` outcome the projection is left untouched (the shift did
/// not move) and the caller decides how to surface it.
///
/// PRECONDITION: `shift_id` is the FN's `node_state.current_shift_id`
/// (the active shift). Intent edges that OPEN a *new* shift and SET
/// `current_shift_id` for the first time are added when `stage_acquire`
/// is wired (RS-3 A-pieces); C1's callers all transition the already-
/// active shift, so the symmetric mirror suffices.
///
/// POINTER LIFECYCLE: this mirror updates `shift_state` ONLY. On a
/// terminal close (`Closing → Closed`) it therefore leaves
/// `current_shift_id` pointing at the now-`Closed` shift — same as before
/// C1. Orphan resolution clears the pointer ([`clear_active_shift_projection`]),
/// but whether a *normal* close should also clear it is an RS-3 A-piece
/// decision (the next `stage_acquire` open will overwrite it regardless).
/// `terminal_close_pins_current_shift_id_behavior` locks the status quo.
///
/// CLOSING CASH: on an applied close by the shift's own closing document
/// ([`closes_by_closing_document`]) the closing drawer is persisted in
/// `shifts.cash_balance_kop` in the same envelope ([`persist_closing_cash_tx`]) — the
/// carry the next shift opens with. This is the ONE writer of the closing cash, for
/// every such close: the live apply of an online Z / SHIFT_CLOSE, the operator's
/// Accepted ruling on a held one, and the drain finalize of an offline one.
///
/// Returns the shift CAS outcome. The mirror itself failing
/// (`rows_affected != 1` on an `Applied` shift) is structural drift →
/// `Err`, rolling back the caller's envelope.
pub async fn apply_shift_transition(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    from: ShiftState,
    to: ShiftState,
) -> anyhow::Result<TransitionOutcome> {
    let outcome = shifts::transition_state(tx, shift_id, from, to).await?;
    if let TransitionOutcome::Applied = outcome {
        mirror_projection_tx(tx, fiscal_number, shift_id, from, to).await?;
        if closes_by_closing_document(from, to) {
            persist_closing_cash_tx(tx, fiscal_number, shift_id).await?;
        }
    }
    Ok(outcome)
}

/// The two edges on which a shift closes by its own closing document (Z_REPORT /
/// SHIFT_CLOSE): edge 10 `Closing → Closed` (the live apply, or the operator's Accepted
/// ruling on a held one) and edge 13 `ClosingLocalPendingDrain → Closed` (the drain
/// finalize of an offline one).
///
/// The other two moves to `Closed` are NOT closes of a trading shift: edges 16
/// `Opening → Closed` and 17 `OpenedLocalPendingDrain → Closed` are the operator's
/// rollback of a SHIFT_OPEN the tax service never accepted. The shift never opened, its
/// row keeps the opening it was created with (the previous shift's carry, or 0 when it was
/// opened in the register's reset mode — `shifts.opening_cash_mode`), and that is the carry
/// it hands on. Deriving there would also be WRONG on edge 17: the operator
/// orchestrator applies the shift edge BEFORE the core cancels the shift's
/// `OFFLINE_LOCAL_ACK` cohort, so the derivation would still count the sales about to be
/// cancelled.
fn closes_by_closing_document(from: ShiftState, to: ShiftState) -> bool {
    matches!(
        (from, to),
        (ShiftState::Closing, ShiftState::Closed)
            | (ShiftState::ClosingLocalPendingDrain, ShiftState::Closed)
    )
}

/// L0 — persist the closing drawer of `shift_id` in `shifts.cash_balance_kop`: its stored
/// opening anchor plus the counted cash of the documents bound to it
/// ([`cash_ledger::aggregate_shift_cash_tx`] → [`cash_ledger::derive_cash_on_hand`]), read
/// in the caller's envelope so the value and the close commit together. Exact for any shift,
/// current or not: both reads are keyed on `shift_id` (`fiscal_documents.shift_id`), none goes
/// through `node_state` — so [`apply_detached_shift_transition`]'s edge 13 stores it too.
///
/// Invariant #1: pure SQL on the caller's `WriteTxConn` — no network, no crypto.
async fn persist_closing_cash_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<()> {
    let opening_kop = shifts::get_tx(tx, shift_id)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "shift transition-service({fiscal_number}): closed shift {shift_hex} vanished \
                 before its closing cash was stored",
                shift_hex = hex_lower(shift_id.as_bytes()),
            )
        })?
        .cash_balance_kop;
    let (cash_sell, cash_return, service_in, service_out, epz_out) =
        cash_ledger::aggregate_shift_cash_tx(tx, fiscal_number, shift_id).await?;
    let closing_kop = cash_ledger::derive_cash_on_hand(
        opening_kop,
        cash_sell,
        cash_return,
        service_in,
        service_out,
        epz_out,
    );
    shifts::update_cash_balance_tx(tx, shift_id, closing_kop).await?;
    Ok(())
}

/// The release of a shift out of `REQUIRES_MANUAL_RECONCILIATION` back to `OPENED`
/// (operator-only seam #3, [`shifts::release_from_manual_reconciliation_tx`]) AND the
/// `node_state` projection mirror, inside the caller's envelope — the same pairing as
/// [`apply_shift_transition`], for the one move the whitelist deliberately does not hold.
/// Callers: `services::reconciliation::shift_release`, and the boot recovery of a shift whose
/// online Z / close the tax service definitively refused (`boot_phase::recover_refused_close`,
/// operator decision 2026-12-13).
pub async fn release_shift_from_manual_reconciliation(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<TransitionOutcome> {
    let outcome = shifts::release_from_manual_reconciliation_tx(tx, shift_id).await?;
    if let TransitionOutcome::Applied = outcome {
        mirror_projection_tx(
            tx,
            fiscal_number,
            shift_id,
            ShiftState::RequiresManualReconciliation,
            ShiftState::Opened,
        )
        .await?;
    }
    Ok(outcome)
}

/// "Resume delivery" (operator decision 2026-12-21): return the register's CURRENT shift out of
/// `REQUIRES_MANUAL_RECONCILIATION` to `to` — the state it had before an offline drain's stop,
/// `Opened` / `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain` — row AND projection
/// together, inside the caller's envelope: operator-only seam #4
/// ([`shifts::resume_from_manual_reconciliation_tx`]) and the projection mirror, the same
/// pairing as [`release_shift_from_manual_reconciliation`]. The 18-edge whitelist is not
/// widened.
///
/// Preconditions, each an `Err` checked before anything is written: `to` is one of the three;
/// `shift_id` is the register's current shift (`node_state.current_shift_id` — a detached shift
/// returns with [`release_detached_shift_from_manual_reconciliation`], which writes the row
/// only). That `to` IS the state before the stop is the caller's proof: its ONE calling module,
/// `services::reconciliation::delivery_resume`, derives it from the ledger and cross-checks it
/// with the drain's stop record (pinned by `tests/delivery_resume.rs`) — for "resume delivery" and
/// for a `NotAcceptedOffline` ruling on the shift's own `SHIFT_OPEN` / Z.
///
/// Returns the CAS outcome; on `Applied` the projection is mirrored (`rows_affected != 1` →
/// `Err`, rolling back the caller's envelope).
pub async fn resume_current_shift_after_stop(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    to: ShiftState,
) -> anyhow::Result<TransitionOutcome> {
    let shift_hex = hex_lower(shift_id.as_bytes());
    if !matches!(
        to,
        ShiftState::Opened
            | ShiftState::OpenedLocalPendingDrain
            | ShiftState::ClosingLocalPendingDrain
    ) {
        return Err(anyhow::anyhow!(
            "resume_current_shift_after_stop({fiscal_number}): → {to} refused for shift \
             {shift_hex} — a shift returns from a drain's stop only to OPENED, \
             OPENED_LOCAL_PENDING_DRAIN or CLOSING_LOCAL_PENDING_DRAIN",
            to = to.as_str(),
        ));
    }
    if !is_current_shift_tx(tx, fiscal_number, shift_id).await? {
        return Err(anyhow::anyhow!(
            "resume_current_shift_after_stop({fiscal_number}): shift {shift_hex} is not the \
             register's current shift — a detached shift returns with \
             release_detached_shift_from_manual_reconciliation"
        ));
    }
    let outcome = shifts::resume_from_manual_reconciliation_tx(tx, shift_id, to).await?;
    if let TransitionOutcome::Applied = outcome {
        mirror_projection_tx(
            tx,
            fiscal_number,
            shift_id,
            ShiftState::RequiresManualReconciliation,
            to,
        )
        .await?;
    }
    Ok(outcome)
}

/// Force an orphan shift row to `ERROR` (raw, bypassing the §4.1
/// whitelist and the operator force seam).
///
/// Per spec §4.4 this is ONE OF TWO sanctioned entry surfaces for
/// `Error` (the other being the operator-driven `force_to_*_with_audit`
/// seam). It exists for the boot orphan-recovery path: a shift left in
/// `OPENING` / `CLOSING` across a crash with no pending work and no
/// operator identity in scope. The caller emits the branch-specific
/// `SHIFT_BOOT_ORPHAN_ERROR` forensic audit (kept at the callsite so it
/// carries the boot-branch context); this helper only owns the raw shift
/// write so it lives alongside the projection reset rather than as a
/// stray SQL statement in `boot_phase.rs`.
///
/// Asymmetric by design: the dead shift row is quarantined in `ERROR`
/// while the node returns to "no active shift" — see
/// [`clear_active_shift_projection`], which the caller invokes once per
/// FN after quarantining its orphan(s).
pub async fn force_orphan_shift_to_error(
    tx: &mut WriteTxConn<'_>,
    shift_id: ShiftId,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE shifts SET state = 'ERROR' WHERE shift_id = ?")
        .bind(DbShiftId(shift_id))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Reset the FN's shift projection to "no active shift": set
/// `node_state.shift_state = 'CLOSED'` and clear `current_shift_id`,
/// scoped to the orphan source states `('OPENING', 'CLOSING')`.
///
/// Runs once per FN in the boot orphan-recovery branch — including when
/// zero orphan shift rows were found, to repair a dangling
/// `OPENING`/`CLOSING` projection that has no backing shift row.
/// Clearing `current_shift_id` (RS-3 C2) prevents a resolved orphan from
/// leaving a pointer at the now-`ERROR` shift.
///
/// The `shift_state IN ('OPENING','CLOSING')` guard means a projection
/// already in any other state is left untouched (idempotent / no-op).
pub async fn clear_active_shift_projection(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE node_state SET shift_state = 'CLOSED', current_shift_id = NULL \
         WHERE fiscal_number = ? AND shift_state IN ('OPENING', 'CLOSING')",
    )
    .bind(fiscal_number)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The projection half of the boot recovery of a register whose online `SHIFT_OPEN`
/// the tax service DEFINITELY refused while the shift was escalated to
/// `REQUIRES_MANUAL_RECONCILIATION` (`boot_phase::recover_refused_shift_open`): reset
/// the FN to "no active shift" (`shift_state = 'CLOSED'`, `current_shift_id = NULL`),
/// guarded on the projection still pointing at `shift_id` in manual reconciliation —
/// [`clear_active_shift_projection`] is scoped to `OPENING` / `CLOSING` and stays so.
/// The caller quarantines the row with [`force_orphan_shift_to_error`] in the same
/// envelope.  Returns the rows moved (1, or 0 when the guard missed).
pub async fn clear_refused_open_manual_recon_projection(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<u64> {
    let moved = sqlx::query(
        "UPDATE node_state SET shift_state = 'CLOSED', current_shift_id = NULL \
         WHERE fiscal_number = ? AND shift_state = 'REQUIRES_MANUAL_RECONCILIATION' \
           AND current_shift_id = ?",
    )
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(moved)
}

/// `node_state.shift_state` mirror — m3b-shift-state-expansion.md §5
/// load-bearing invariant: `node_state.shift_state` MUST equal the active
/// shift row's state. CAS-guarded on `(fiscal_number, current_shift_id,
/// from)` so a concurrent writer cannot smuggle a different shift state
/// past the mirror. A non-1 `rows_affected` surfaces as an `anyhow`
/// chain so the caller's `with_immediate` ROLLS BACK the whole envelope.
async fn mirror_projection_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    from: ShiftState,
    to: ShiftState,
) -> anyhow::Result<()> {
    let rows_affected = sqlx::query(
        "UPDATE node_state SET shift_state = ? \
         WHERE fiscal_number = ? AND shift_state = ? AND current_shift_id = ?",
    )
    .bind(to.as_str())
    .bind(fiscal_number)
    .bind(from.as_str())
    .bind(DbShiftId(shift_id))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if rows_affected != 1 {
        return Err(anyhow::anyhow!(
            "shift transition-service({fiscal_number}): node_state.shift_state mirror \
             UPDATE produced rows_affected={rows_affected} (expected 1; structural drift \
             between shifts and node_state for shift {shift_hex})",
            shift_hex = hex_lower(shift_id.as_bytes()),
        ));
    }
    Ok(())
}

/// Create a brand-new shift for `fiscal_number` and bind it as the FN's
/// active shift — A′.1 pieces 0b+1.  The intent-open edge that this
/// service's `apply_shift_transition` docstring reserves ("edges that OPEN
/// a *new* shift and SET `current_shift_id` for the first time").
///
/// Runs inside the caller's `with_immediate` envelope (`stage_acquire`
/// fresh-Proceed / `stage_offline_ack`, wired in Phase C).  It:
///   (i)  INSERTs the `shifts` row `state='CREATED'` via
///        [`shifts::insert_created_tx`] (`shift_id` deterministic from the
///        SHIFT_OPEN document → an idempotent re-create collides on the PK;
///        the partial-unique index `ux_shifts_one_working_per_fn` (migration
///        053, before it 026's `ux_shifts_one_open_per_fn`) is the schema-level
///        backstop against a second working shift);
///   (ii) CASes the `node_state` projection `CLOSED → CREATED` and SETs
///        `current_shift_id`, keyed on `shift_state='CLOSED'`.  The pointer
///        is OVERWRITTEN, NOT required-NULL: a normal close leaves
///        `current_shift_id` dangling at the closed shift
///        (`terminal_close_pins_current_shift_id_behavior`), so NULL only
///        occurs on fresh bootstrap / after orphan-clear.
///
/// `rows_affected != 1` on the CAS ⇒ the FN was not `CLOSED` (a shift is
/// already live, or the FN row is missing) → fail-closed `Err`, rolling
/// back the whole envelope (including the shifts INSERT).  This bare
/// `node_state` projection write lives HERE (the sole-writer allowlist) by
/// design — no other module may raw-write the projection.
/// `opening_cash_kop` — carry-over opening balance for the new shift
/// (prior shift's `cash_balance_kop`; 0 for the FN's first shift).
/// Stored atomically with the shift-row INSERT in this envelope (invariant #2).
///
/// The pre-052 form: the shift is recorded as opened under the carry. The write path opens
/// through [`create_shift_in_mode_tx`], which records the register's mode.
pub async fn create_shift_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    open_mode: &str,
    opened_by_cashier_id: &str,
    opening_cash_kop: i64,
) -> anyhow::Result<()> {
    create_shift_in_mode_tx(
        tx,
        fiscal_number,
        shift_id,
        open_mode,
        opened_by_cashier_id,
        opening_cash_kop,
        CashCarryMode::Carry,
    )
    .await
}

/// [`create_shift_tx`] recording the cash mode the opening was decided by
/// (`shifts.opening_cash_mode`, migration 052 — `cash_ledger::opening_for_new_shift` returns
/// the pair): the opening and its mode are written with the row, in the caller's envelope.
pub async fn create_shift_in_mode_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    open_mode: &str,
    opened_by_cashier_id: &str,
    opening_cash_kop: i64,
    opening_cash_mode: CashCarryMode,
) -> anyhow::Result<()> {
    // (i) Mint the shifts row as CREATED.  An idempotent re-create of the
    //     SAME SHIFT_OPEN collides on the PK (deterministic shift_id); the
    //     partial-unique index `ux_shifts_one_working_per_fn` (053) backstops
    //     a second working shift for the FN at the schema level.
    shifts::insert_created_in_mode_tx(
        tx,
        shift_id,
        fiscal_number,
        open_mode,
        opened_by_cashier_id,
        opening_cash_kop,
        opening_cash_mode,
    )
    .await?;

    // (ii) CAS the node_state projection CLOSED → CREATED and SET the
    //      pointer.  Keyed on `shift_state='CLOSED'` with pointer OVERWRITE
    //      (NOT `current_shift_id IS NULL`): the close-pin leaves the pointer
    //      dangling at the prior closed shift, so NULL only occurs on fresh
    //      bootstrap / after orphan-clear.  `rows_affected != 1` ⇒ the FN is
    //      not CLOSED (a shift is already live) or the row is missing ⇒
    //      fail-closed Err, rolling back the shifts INSERT in the same
    //      envelope.  This bare projection write lives HERE (the sole-writer
    //      allowlist) by design.
    let rows_affected = sqlx::query(
        "UPDATE node_state SET current_shift_id = ?, shift_state = 'CREATED' \
         WHERE fiscal_number = ? AND shift_state = 'CLOSED'",
    )
    .bind(DbShiftId(shift_id))
    .bind(fiscal_number)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if rows_affected != 1 {
        return Err(anyhow::anyhow!(
            "create_shift_tx({fiscal_number}): node_state CLOSED→CREATED CAS produced \
             rows_affected={rows_affected} (expected 1; a shift is already live for this FN, \
             or the node_state row is missing) for shift {shift_hex}",
            shift_hex = hex_lower(shift_id.as_bytes()),
        ));
    }
    Ok(())
}

// ─── Detached shifts (design "a new shift during a long outage", slice 1) ─────────────────────
//
// A DETACHED shift is a `shifts` row in `CLOSING_LOCAL_PENDING_DRAIN` (its Z issued offline and
// waiting for the drain) — or, after an escalation, in `REQUIRES_MANUAL_RECONCILIATION` — whose
// id is NOT `node_state.current_shift_id`. Derived, never stored
// ([`shifts::detached_for_fn_tx`] lists them). Migration 053 lets such a row stand beside the
// register's working shift. The three functions below are a detached shift's only moves; of
// them only the detaching open writes `node_state` (it moves the projection to the new shift).
// The detaching open is called by `stage_acquire` (slice 2), reachable only through the
// test-only seam `write_path::shift_beside_closing` — a production build still refuses a shift
// open on a closing register. Slice 3: the drain's finalize closes every detached shift (edge 13,
// `backlog_drain::close_detached_shifts_tx`) and a stop moves every one still closing (edge 14,
// `backlog_drain::escalate_fn_to_manual_recon`); the release back is called by "resume delivery"
// (`reconciliation::delivery_resume`, operator decision 2026-12-21): after the operator's
// `Accepted` ruling on the held document of a drain's stop, every detached shift returns to
// `CLOSING_LOCAL_PENDING_DRAIN`, in the transaction that returns the current shift too.
//
// Invariant #1: pure SQL on the caller's `WriteTxConn` — no network, no crypto.

/// The detaching open: mint a new shift `CREATED` for `fiscal_number` BESIDE its current shift
/// `closing_shift_id`, which is closing in the offline drain (`CLOSING_LOCAL_PENDING_DRAIN`),
/// and make the new one the register's current shift. The old row is not written; it becomes a
/// detached shift.
///
/// Preconditions, checked in the caller's envelope before anything is written, each an `Err`
/// that names it:
///   * `open_mode` is `OFFLINE` — an online open beside a shift closing in the offline drain is
///     never legitimate (the link is back: the drain closes the old shift first);
///   * the row `closing_shift_id` exists, belongs to `fiscal_number`, and is
///     `CLOSING_LOCAL_PENDING_DRAIN`.
///
/// Then, in the same envelope: the new row exactly as [`create_shift_in_mode_tx`] mints it (the
/// same arguments, [`shifts::insert_created_in_mode_tx`]); the projection CAS
/// `CLOSING_LOCAL_PENDING_DRAIN → CREATED` keyed on `current_shift_id = closing_shift_id`, which
/// SETS the pointer to the new shift — `rows_affected != 1` (the projection is not that closing
/// shift) is an `Err`, rolling back the caller's envelope with the INSERT; one Info audit row
/// `SHIFT_DETACHED_PENDING_DRAIN` (entity: the old shift; payload: the register, the old and the
/// new shift ids).
///
/// [`create_shift_in_mode_tx`] keeps requiring the projection `CLOSED`; this is the only open
/// from another projection state.
#[allow(clippy::too_many_arguments)]
pub async fn create_shift_beside_closing_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    closing_shift_id: ShiftId,
    open_mode: &str,
    opened_by_cashier_id: &str,
    opening_cash_kop: i64,
    opening_cash_mode: CashCarryMode,
) -> anyhow::Result<()> {
    let closing_hex = hex_lower(closing_shift_id.as_bytes());
    let shift_hex = hex_lower(shift_id.as_bytes());
    if open_mode != "OFFLINE" {
        return Err(anyhow::anyhow!(
            "create_shift_beside_closing_tx({fiscal_number}): open mode {open_mode:?} refused for \
             shift {shift_hex} — a shift opens beside a shift closing in the offline drain only \
             in the OFFLINE mode"
        ));
    }
    let closing = shifts::get_tx(tx, closing_shift_id).await?.ok_or_else(|| {
        anyhow::anyhow!(
            "create_shift_beside_closing_tx({fiscal_number}): the shift to detach {closing_hex} \
             does not exist"
        )
    })?;
    if closing.fiscal_number != fiscal_number {
        return Err(anyhow::anyhow!(
            "create_shift_beside_closing_tx({fiscal_number}): the shift to detach {closing_hex} \
             belongs to register {other}, not to this one",
            other = closing.fiscal_number,
        ));
    }
    if closing.state != ShiftState::ClosingLocalPendingDrain {
        return Err(anyhow::anyhow!(
            "create_shift_beside_closing_tx({fiscal_number}): the shift to detach {closing_hex} \
             is {state}, not CLOSING_LOCAL_PENDING_DRAIN — only a shift whose Z waits for the \
             offline drain is detached",
            state = closing.state.as_str(),
        ));
    }

    shifts::insert_created_in_mode_tx(
        tx,
        shift_id,
        fiscal_number,
        open_mode,
        opened_by_cashier_id,
        opening_cash_kop,
        opening_cash_mode,
    )
    .await?;

    // The projection moves from the closing shift to the new one. This bare projection write
    // lives HERE (the sole-writer allowlist) by design.
    let rows_affected = sqlx::query(
        "UPDATE node_state SET current_shift_id = ?, shift_state = 'CREATED' \
         WHERE fiscal_number = ? AND shift_state = 'CLOSING_LOCAL_PENDING_DRAIN' \
           AND current_shift_id = ?",
    )
    .bind(DbShiftId(shift_id))
    .bind(fiscal_number)
    .bind(DbShiftId(closing_shift_id))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if rows_affected != 1 {
        return Err(anyhow::anyhow!(
            "create_shift_beside_closing_tx({fiscal_number}): node_state \
             CLOSING_LOCAL_PENDING_DRAIN→CREATED CAS on current shift {closing_hex} produced \
             rows_affected={rows_affected} (expected 1; the register's current shift is not that \
             closing shift, or the node_state row is missing) for shift {shift_hex}"
        ));
    }

    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "detached_shift_id": closing_hex,
        "new_shift_id": shift_hex,
    })
    .to_string();
    audit_log::append_tx(
        tx,
        "shift",
        &closing_hex,
        "SHIFT_DETACHED_PENDING_DRAIN",
        Severity::Info,
        None,
        Some(&payload),
    )
    .await?;
    Ok(())
}

/// A move of a DETACHED shift — the row only; `node_state` is never written. The allowed moves,
/// nothing else: edge 13 `CLOSING_LOCAL_PENDING_DRAIN → CLOSED` (the drain delivered its Z) and
/// edge 14 `CLOSING_LOCAL_PENDING_DRAIN → REQUIRES_MANUAL_RECONCILIATION` (a drain reject), both
/// through the whitelist CAS [`shifts::transition_state`].
///
/// Preconditions, each an `Err` that names it, checked before anything is written: the move is
/// one of the two; the row exists and belongs to `fiscal_number`; it is NOT the register's
/// current shift (`node_state.current_shift_id` — the current shift moves with
/// [`apply_shift_transition`], which mirrors the projection; a missing `node_state` row is an
/// `Err` too).
///
/// On an applied edge 13 the closing drawer is stored as [`apply_shift_transition`] stores it
/// ([`persist_closing_cash_tx`]): THAT shift's stored opening plus the counted cash of the
/// documents bound to it (`fiscal_documents.shift_id`), never the current shift's.
///
/// Returns the CAS outcome: `Applied`, or `Conflict { observed }` when the row is not in `from`
/// (nothing written).
pub async fn apply_detached_shift_transition(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    from: ShiftState,
    to: ShiftState,
) -> anyhow::Result<TransitionOutcome> {
    let shift_hex = hex_lower(shift_id.as_bytes());
    if !is_detached_move(from, to) {
        return Err(anyhow::anyhow!(
            "apply_detached_shift_transition({fiscal_number}): {from} → {to} refused for shift \
             {shift_hex} — a detached shift moves only CLOSING_LOCAL_PENDING_DRAIN → CLOSED \
             (edge 13) or → REQUIRES_MANUAL_RECONCILIATION (edge 14)",
            from = from.as_str(),
            to = to.as_str(),
        ));
    }
    register_shift_tx(
        tx,
        fiscal_number,
        shift_id,
        "apply_detached_shift_transition",
    )
    .await?;
    if is_current_shift_tx(tx, fiscal_number, shift_id).await? {
        return Err(anyhow::anyhow!(
            "apply_detached_shift_transition({fiscal_number}): shift {shift_hex} is the \
             register's current shift, not a detached one — move it with \
             apply_shift_transition, which mirrors node_state"
        ));
    }
    let outcome = shifts::transition_state(tx, shift_id, from, to).await?;
    if let TransitionOutcome::Applied = outcome {
        if closes_by_closing_document(from, to) {
            persist_closing_cash_tx(tx, fiscal_number, shift_id).await?;
        }
    }
    Ok(outcome)
}

/// The two moves of a detached shift: edges 13 and 14.
fn is_detached_move(from: ShiftState, to: ShiftState) -> bool {
    matches!(
        (from, to),
        (ShiftState::ClosingLocalPendingDrain, ShiftState::Closed)
            | (
                ShiftState::ClosingLocalPendingDrain,
                ShiftState::RequiresManualReconciliation
            )
    )
}

/// The release of a DETACHED shift out of `REQUIRES_MANUAL_RECONCILIATION` back to
/// `CLOSING_LOCAL_PENDING_DRAIN` (a detached shift only ever got there from it, edge 14) — the
/// twin of [`release_shift_from_manual_reconciliation`] for a shift that is not current: the row
/// only ([`shifts::release_detached_from_manual_reconciliation_tx`]), `node_state` never written.
///
/// Preconditions, each an `Err`: the row exists and belongs to `fiscal_number`; it is NOT the
/// register's current shift (that one is released with
/// [`release_shift_from_manual_reconciliation`]). Returns the CAS outcome: `Applied`, or
/// `Conflict { observed }` when the row is not in manual reconciliation (nothing written).
pub async fn release_detached_shift_from_manual_reconciliation(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<TransitionOutcome> {
    register_shift_tx(
        tx,
        fiscal_number,
        shift_id,
        "release_detached_shift_from_manual_reconciliation",
    )
    .await?;
    if is_current_shift_tx(tx, fiscal_number, shift_id).await? {
        return Err(anyhow::anyhow!(
            "release_detached_shift_from_manual_reconciliation({fiscal_number}): shift \
             {shift_hex} is the register's current shift, not a detached one — release it with \
             release_shift_from_manual_reconciliation, which mirrors node_state",
            shift_hex = hex_lower(shift_id.as_bytes()),
        ));
    }
    Ok(shifts::release_detached_from_manual_reconciliation_tx(tx, shift_id).await?)
}

/// The row `shift_id`, which must exist and belong to `fiscal_number` — else an `Err` naming
/// `caller`.
async fn register_shift_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
    caller: &str,
) -> anyhow::Result<ShiftRow> {
    let shift_hex = hex_lower(shift_id.as_bytes());
    let row = shifts::get_tx(tx, shift_id).await?.ok_or_else(|| {
        anyhow::anyhow!("{caller}({fiscal_number}): shift {shift_hex} does not exist")
    })?;
    if row.fiscal_number != fiscal_number {
        return Err(anyhow::anyhow!(
            "{caller}({fiscal_number}): shift {shift_hex} belongs to register {other}, not to \
             this one",
            other = row.fiscal_number,
        ));
    }
    Ok(row)
}

/// Whether `shift_id` is `fiscal_number`'s current shift (`node_state.current_shift_id`). A
/// missing `node_state` row is an `Err`: without it no shift can be told detached.
async fn is_current_shift_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> anyhow::Result<bool> {
    let current: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT current_shift_id FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "shift transition-service({fiscal_number}): no node_state row — a detached \
                     shift is told from the register's current shift"
                )
            })?;
    Ok(current.as_deref() == Some(shift_id.as_bytes().as_slice()))
}
