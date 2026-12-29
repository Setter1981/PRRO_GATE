//! L0 — cash-on-hand ledger.
//!
//! ## Formula (§1.2 full form, L3 wired)
//! ```text
//! cash_on_hand = opening_cash
//!              + Σcash(SELL)
//!              − Σcash(RETURN)
//!              + Σ(service-in)    ← L3 wired
//!              − Σ(service-out)   ← L3 wired
//!              − Σ(EPZ-out)       ← 0 until L4/EPZ wired (stays fail-closed)
//! ```
//!
//! ## Opening of a shift — a per-register setting (operator decision 2026-12-14)
//! At SHIFT_OPEN the register's mode (`cash_carry_settings`, migration 052; no row = RESET)
//! decides the opening ([`opening_for_new_shift`]), and the mode is recorded on the shift
//! (`shifts.opening_cash_mode`):
//! - **RESET** (the default, like WebCheck `Nal()`): `opening_cash = 0` — the drawer is the
//!   shift's own cash; the morning float is a service deposit.
//! - **CARRY** (operator decision 2026-07-10, the only behaviour before 052):
//!   `opening_cash = prior shift's cash_balance_kop` (carry-over), or 0 for the FN's first shift.
//!
//! At SHIFT_CLOSE (in both modes): `closing_cash = cash_on_hand` is persisted in
//! `shifts.cash_balance_kop` (overwrites the row so it holds the CLOSING value,
//! which a CARRY-mode open takes as its opening).  Every reader of the drawer (X / Z, the
//! cash-out guards, the admin pages) derives it from the stored opening, so it follows the
//! mode with no reader of its own.
//!
//! ## Cash identification — D1 frozen-invariant (type_code == "0")
//! Cash = stored `type_code == "0"` in `fiscal_documents.payload_json` payments.
//! This is reliable because:
//!   - D1 frozen: CASH_SLOT = pay_index 1 → type_code "0" (convert.rs:701).
//!   - Admin-guard refuses to move the cash slot (admin_w4_z0.rs:108-164).
//!   - Receipt conversion validates `iscash == kind_is_cash` at convert-time
//!     (convert.rs:730), so a stored type_code "0" payment IS a cash payment by
//!     construction — the D1 invariant makes positional == semantic for cash.
//!   - Boot preflight verifies D1.
//!     Pure main-pool SQL — no secure_pool cross-dependency on the close/derive path.
//!
//! ## Service-in/out (L3): `amount_kop` field in stored service doc payloads.
//! SERVICE_IN docs carry `{amount_kop, name, schema_version}` as their payload.
//! SERVICE_OUT docs carry the same shape. The cash formula adds service_in and
//! subtracts service_out (symmetric to how SELL adds and RETURN subtracts cash).
//!
//! ## Fidelity: mirrors aggregate_zreport grouping
//! `aggregate_zreport` groups by `(type_code, name)`; this module extracts
//! the type_code="0" row, so cash-on-hand and the Z `<M>` never diverge.
//!
//! ## Pure core — unit-testable without a DB
//! `derive_cash_on_hand` is a pure fn; callers supply pre-aggregated sums.
//! Mirrors `tax_summary.rs` architecture.
//!
//! ## Invariant #1
//! No network/crypto in any derive fn; all DB reads are pool-bound outside
//! write-tx.

use crate::db::models::ids::ShiftId;
use crate::db::repositories::cash_carry_settings::{self, CashCarryMode};
use crate::db::repositories::fiscal_documents::{counted_shift_receipts, CountedReceipt};
use crate::db::tx::WriteTxConn;
use sqlx::SqlitePool;

/// Derive cash-on-hand from the opening anchor and per-shift cash totals.
///
/// Pure — no I/O, no `async`.  All values in kopecks.
///
/// Formula (§1.2 full, EPZ wired):
///   cash_in_drawer = opening + cash_sell − cash_return + service_in
///                    − service_out − epz_out
///
/// `cash_sell_kop`    = Σ sum_kop for type_code="0" payments on SELL receipts.
/// `cash_return_kop`  = Σ sum_kop for type_code="0" payments on RETURN receipts.
/// `service_in_kop`   = Σ amount_kop for SERVICE_IN docs (L3, turnover-counted).
/// `service_out_kop`  = Σ amount_kop for SERVICE_OUT docs (L3, turnover-counted).
/// `epz_out_kop`      = Σ sum for EPZ (cash-advance) docs (turnover-counted).
///
/// "turnover-counted" is
/// [`counted_in_shift_sums`](crate::db::repositories::fiscal_documents::counted_in_shift_sums)
/// — bd `PRRO_GATE-a6n`.  It replaced the literal `state IN ('ACK','OFFLINE_LOCAL_ACK')`,
/// which read DELIVERY state as FISCAL validity and dropped an issued offline
/// receipt from the drawer for the whole drain walk.
///
/// EPZ (видача готівки за ЕПЗ) drives cash OUT of the drawer against a card
/// charge — WebCheck `Nal()` (`All.cs:431-462`) carries the `− num5` EPZ term.
pub fn derive_cash_on_hand(
    opening_cash_kop: i64,
    cash_sell_kop: i64,
    cash_return_kop: i64,
    service_in_kop: i64,
    service_out_kop: i64,
    epz_out_kop: i64,
) -> i64 {
    opening_cash_kop + cash_sell_kop - cash_return_kop + service_in_kop
        - service_out_kop
        - epz_out_kop
}

/// Serde-minimal view of a stored CheckJson payment.
#[derive(serde::Deserialize)]
struct StoredPayment {
    type_code: String,
    sum_kop: i64,
    /// The change given from this cash leg (absent when none).
    #[serde(default)]
    rm: Option<i64>,
}

impl StoredPayment {
    /// What the leg left in (or took from) the drawer: what was handed over less the
    /// change given from it.
    ///
    /// A corrupt change (below zero, or above what was handed over — the converter never
    /// writes one) settles 0: the leg is NOT counted, exactly as a negative stored sum is not
    /// (both readers count only `> 0`).  Safe because the Z refuses such a shift as
    /// `LEDGER_CORRUPTION` (`convert.rs`, `CorruptStoredChange`), so the number never closes a
    /// shift; until then a lower drawer only makes the cash-out guards stricter.
    fn settled_kop(&self) -> i64 {
        match self.rm {
            None => self.sum_kop,
            Some(rm) if (0..=self.sum_kop).contains(&rm) => self.sum_kop - rm,
            Some(_) => 0,
        }
    }
}

#[derive(serde::Deserialize)]
struct StoredCheckPayments {
    payments: Vec<StoredPayment>,
}

/// Serde-minimal view of a stored ServiceIo payload — `{amount_kop}`.
/// Does NOT use `deny_unknown_fields` so it remains forward-compatible with
/// the `name` and `schema_version` fields the signer also stores.
#[derive(serde::Deserialize)]
struct StoredServiceIoPayload {
    amount_kop: i64,
}

/// Serde-minimal view of a stored EPZ payload — `{sum_kop}`.
/// Forward-compatible (no `deny_unknown_fields`) with the card requisites the
/// signer also stores (paymentid / pa..rrn / name).
#[derive(serde::Deserialize)]
struct StoredEpzPayload {
    sum_kop: i64,
}

/// What ONE document adds to its shift's Z, in kopecks, read from its stored payload where the Z
/// aggregation reads it: a sale / return — its payments of every form, net of the change given
/// (`convert::aggregate_z_payload_for_shift`); service cash and an EPZ — their amount. `None` for a
/// document a Z sums nothing of, and for a payload that cannot be read.
pub fn z_contribution_kop(
    doc_type: crate::db::models::enums::DocType,
    payload_json: &str,
) -> Option<i64> {
    use crate::db::models::enums::DocType;
    match doc_type {
        DocType::Sell | DocType::Return => {
            let parsed: StoredCheckPayments = serde_json::from_str(payload_json).ok()?;
            parsed
                .payments
                .iter()
                .try_fold(0i64, |sum, p| sum.checked_add(p.settled_kop()))
        }
        DocType::ServiceIn | DocType::ServiceOut => {
            serde_json::from_str::<StoredServiceIoPayload>(payload_json)
                .ok()
                .map(|p| p.amount_kop)
        }
        DocType::CashAdvanceEpz => serde_json::from_str::<StoredEpzPayload>(payload_json)
            .ok()
            .map(|p| p.sum_kop),
        _ => None,
    }
}

/// Aggregate SELL/RETURN issued receipts + SERVICE_IN/OUT + EPZ docs for one
/// shift into `(cash_sell_kop, cash_return_kop, service_in_kop, service_out_kop,
/// epz_out_kop)`.
///
/// SELL/RETURN: type_code="0" legs only (D1 frozen invariant).
/// SERVICE_IN/OUT: `amount_kop` from the stored service-io payload (L3).
/// EPZ: `sum_kop` from the stored EPZ payload (drives cash out).
///
/// Pure main-pool SELECT; no network/crypto (invariant #1).
pub async fn aggregate_shift_cash(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> sqlx::Result<(i64, i64, i64, i64, i64)> {
    let mut conn = pool.acquire().await?;
    let receipts = counted_shift_receipts(&mut conn, fiscal_number, shift_id, None).await?;
    Ok(sum_shift_cash(&receipts))
}

/// The five sums of [`aggregate_shift_cash`] over the shift's counted receipts. A payload that does
/// not parse adds nothing (`invariant_scan` catches it), nor does an amount that is not above zero.
pub(crate) fn sum_shift_cash(receipts: &[CountedReceipt]) -> (i64, i64, i64, i64, i64) {
    use crate::db::models::enums::DocType;

    let (mut cash_sell, mut cash_return) = (0i64, 0i64);
    let (mut service_in, mut service_out, mut epz_out) = (0i64, 0i64, 0i64);
    for receipt in receipts {
        let payload = receipt.payload_json.as_str();
        let (sum, kop) = match receipt.doc_type {
            // type_code "0" = a cash-class payment form (form 1, and any further form marked
            // cash), counted net of the change given from it.
            DocType::Sell | DocType::Return => {
                let Ok(parsed) = serde_json::from_str::<StoredCheckPayments>(payload) else {
                    continue;
                };
                let cash = (parsed.payments.iter())
                    .filter(|p| p.type_code == "0")
                    .map(|p| p.settled_kop().max(0))
                    .fold(0i64, i64::saturating_add);
                match receipt.doc_type {
                    DocType::Sell => (&mut cash_sell, cash),
                    _ => (&mut cash_return, cash),
                }
            }
            DocType::ServiceIn | DocType::ServiceOut => {
                let Ok(parsed) = serde_json::from_str::<StoredServiceIoPayload>(payload) else {
                    continue;
                };
                match receipt.doc_type {
                    DocType::ServiceIn => (&mut service_in, parsed.amount_kop),
                    _ => (&mut service_out, parsed.amount_kop),
                }
            }
            DocType::CashAdvanceEpz => {
                let Ok(parsed) = serde_json::from_str::<StoredEpzPayload>(payload) else {
                    continue;
                };
                (&mut epz_out, parsed.sum_kop)
            }
            _ => continue,
        };
        *sum = sum.saturating_add(kop.max(0));
    }
    (cash_sell, cash_return, service_in, service_out, epz_out)
}

/// The EPZ (видача готівки за ЕПЗ) sum of [`aggregate_shift_cash`] alone: `epz_out_kop`.
///
/// Pure main-pool SELECT; no network/crypto (invariant #1).
pub async fn aggregate_shift_epz(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> sqlx::Result<i64> {
    let (.., epz_out) = aggregate_shift_cash(pool, fiscal_number, shift_id).await?;
    Ok(epz_out)
}

/// Tx-based variant of [`aggregate_shift_cash`] — runs INSIDE a `with_immediate`
/// envelope, reading from the same serialized snapshot.
///
/// Used by the in-lease INV-21 re-check in `stage_acquire` (Step 6b‴‴).  All
/// other callers (Z aggregation, reconcile) use the pool-based variant.
///
/// **Invariant #1**: this is a pure `SELECT` — no network/crypto — so running
/// it inside a BEGIN IMMEDIATE transaction does NOT violate INV-1.  The
/// serialize point is the FN write-lease (held by `with_immediate` at this
/// point), which is EXACTLY what closes the TOCTOU between two concurrent
/// cash RETURNs for the same FN.
pub async fn aggregate_shift_cash_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> sqlx::Result<(i64, i64, i64, i64, i64)> {
    let receipts = counted_shift_receipts(tx, fiscal_number, shift_id, None).await?;
    Ok(sum_shift_cash(&receipts))
}

/// Derive the closing cash-on-hand for a shift from its DB receipts.
/// `opening_kop` = the shift's stored `cash_balance_kop` (opening anchor).
pub async fn derive_closing_cash(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: ShiftId,
    opening_kop: i64,
) -> sqlx::Result<i64> {
    let (sell, ret, svc_in, svc_out, epz_out) =
        aggregate_shift_cash(pool, fiscal_number, shift_id).await?;
    Ok(derive_cash_on_hand(
        opening_kop,
        sell,
        ret,
        svc_in,
        svc_out,
        epz_out,
    ))
}

/// Look up the opening carry for a NEW shift being opened on `fiscal_number`:
/// the most-recently-closed shift's `cash_balance_kop` (its closing balance).
/// Returns 0 if no closed shift exists (first shift ever for this FN).
///
/// Pure main-pool read, called BEFORE the write-tx (invariant #1).
pub async fn opening_carry_for_fn(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<i64> {
    Ok(sqlx::query_scalar::<_, i64>(
        // ordering-justified (bd PRRO_GATE-seb): `shifts.serial` is a DEAD column —
        // production never writes it (no INSERT lists it, no `UPDATE … SET serial`
        // exists), so every prod row has serial = NULL and the former
        // `ORDER BY serial DESC` was a TOTAL TIE that returned an arbitrary — in
        // practice the OLDEST — closed shift.  `closed_at` is NOT written on a normal
        // close: the shift transition-service CAS (`shifts::transition_state`) sets only
        // `state`, and the one statement that stamps `closed_at` is the senior-cashier
        // close seam (`shifts::senior_cashier_close_shift_with_audit`), which has no
        // production caller.  So in production every CLOSED row has `closed_at = NULL`
        // and the order is decided by `rowid` — the shift rows' creation order, which is
        // their close order: a new shift is created only from a CLOSED projection, or beside
        // a shift closing in the offline drain (the detaching open, design "a new shift
        // during a long outage" — migration 053's `ux_shifts_one_working_per_fn` no longer
        // counts `CLOSING_LOCAL_PENDING_DRAIN`), and such DETACHED shifts are closed by the
        // drain's finalize oldest first, no later than the shift opened after them.  This
        // function serves only an open from a CLOSED projection ([`opening_for_new_shift`]
        // takes the closing shift's drawer otherwise).  Should the senior seam ever get a
        // production caller, its stamped row would sort ahead of every NULL row here
        // (SQLite orders NULL lowest) — this order must be revisited then.
        "SELECT cash_balance_kop FROM shifts \
             WHERE fiscal_number = ? AND state = 'CLOSED' \
             ORDER BY closed_at DESC, rowid DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?
    .unwrap_or(0))
}

/// The opening drawer of a NEW shift being opened on `fiscal_number`, and the register's mode
/// it was decided by (operator decision 2026-12-14): RESET → 0; CARRY → the drawer the register
/// hands on — [`closing_shift_drawer_for_fn`] when its current shift is closing in the offline
/// drain (the detaching open, design "a new shift during a long outage" — operator's decision 1
/// of 2026-12-20: the drawer of the shift not yet delivered), else [`opening_carry_for_fn`].
/// The caller records both on the shift row (`transition::create_shift_in_mode_tx` /
/// `create_shift_beside_closing_tx`), so the invariant scan re-derives the opening under the mode
/// in force WHEN the shift opened — a later change of the setting applies from the next shift
/// open only.
///
/// Pure main-pool reads, called BEFORE the write-tx (invariant #1).
pub async fn opening_for_new_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<(i64, CashCarryMode)> {
    let mode = cash_carry_settings::get(pool, fiscal_number).await?;
    let carried_kop = match closing_shift_drawer_for_fn(pool, fiscal_number).await? {
        Some(drawer_kop) => drawer_kop,
        None => opening_carry_for_fn(pool, fiscal_number).await?,
    };
    Ok((mode.opening_kop(carried_kop), mode))
}

/// The drawer of `fiscal_number`'s CURRENT shift when it is closing in the offline drain
/// (projection and row both `CLOSING_LOCAL_PENDING_DRAIN`), else `None`: its stored opening
/// anchor plus the counted cash of the documents bound to it ([`derive_closing_cash`] —
/// keyed on that shift's id, the pool twin of the computation the shift transition service
/// stores as its closing drawer when the drain closes it, edge 13). Only a shift open beside it
/// (the detaching open) reads it; for any other open the projection is
/// not closing and nothing changes.
///
/// Pure main-pool reads, called BEFORE the write-tx (invariant #1).
pub async fn closing_shift_drawer_for_fn(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<i64>> {
    let row: Option<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT s.shift_id, s.cash_balance_kop FROM node_state ns \
         JOIN shifts s ON s.shift_id = ns.current_shift_id \
         WHERE ns.fiscal_number = ? AND s.fiscal_number = ns.fiscal_number \
           AND ns.shift_state = 'CLOSING_LOCAL_PENDING_DRAIN' \
           AND s.state = 'CLOSING_LOCAL_PENDING_DRAIN'",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    let Some((shift_id_bytes, opening_kop)) = row else {
        return Ok(None);
    };
    let arr: [u8; 16] = shift_id_bytes
        .try_into()
        .map_err(|_| sqlx::Error::Decode("shift_id not 16 bytes".into()))?;
    let drawer_kop =
        derive_closing_cash(pool, fiscal_number, ShiftId::from_bytes(arr), opening_kop).await?;
    Ok(Some(drawer_kop))
}

/// Compute current cash-on-hand for `fiscal_number`'s open shift.
///
/// Used by the L1 guard in `convert_to_signer_payload` (pre-inbox, row-less).
/// Returns 0 if there is no open shift (no shift → RETURN is already
/// rejected upstream by the shift-guard; 0 is safe here because the
/// `return_cash_kop > 0` gate will not trigger on a 0-amount RETURN).
///
/// Pure main-pool reads, outside write-tx (invariant #1).
pub async fn cash_on_hand_for_fn(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<i64> {
    // Find the current open shift and its opening anchor via node_state join.
    let row: Option<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT s.shift_id, s.cash_balance_kop \
         FROM shifts s \
         JOIN node_state ns ON ns.current_shift_id = s.shift_id \
         WHERE ns.fiscal_number = ? \
           AND s.state NOT IN ('CLOSED','REQUIRES_MANUAL_RECONCILIATION','ERROR','CREATED') \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;

    let Some((shift_id_bytes, opening_kop)) = row else {
        return Ok(0); // no open shift; upstream guard owns that refusal
    };

    let arr: [u8; 16] = shift_id_bytes
        .try_into()
        .map_err(|_| sqlx::Error::Decode("shift_id not 16 bytes".into()))?;
    let shift_id = ShiftId::from_bytes(arr);

    derive_closing_cash(pool, fiscal_number, shift_id, opening_kop).await
}

/// Re-derive the opening anchor of the CURRENT open shift from the journal.
///
/// Algorithm:
///  1. The shift checked: the register's CURRENT shift (`node_state.current_shift_id`) when it
///     is in a state checked here (not `CLOSED` / `REQUIRES_MANUAL_RECONCILIATION` / `ERROR` /
///     `CREATED`). With no pointer (no `node_state` row, or a NULL pointer — e.g. the NC-03
///     reconstruction) the NEWEST row in those states (`rowid`), which for a register holding
///     at most one such row is the only one, as before.
///  2. Walk the register's rows OLDER than it (`rowid`), in close order: a `CLOSED` row's
///     opening is re-derived under the mode it was opened in (`shifts.opening_cash_mode`,
///     migration 052 — [`CashCarryMode::opening_kop`]: CARRY → the carry so far, RESET → 0) and
///     its closing cash from that opening and its docs; a DETACHED row (closed offline, not yet
///     delivered: `CLOSING_LOCAL_PENDING_DRAIN`, or `REQUIRES_MANUAL_RECONCILIATION` after a
///     stop — design "a new shift during a long outage") hands on its drawer as production
///     derived it for the shift opened beside it ([`closing_shift_drawer_for_fn`]): its OWN
///     stored opening plus its docs ([`derive_closing_cash`]). `ERROR` rows are skipped, as
///     before (production's next opening never reads them).
///  3. The checked shift's opening SHOULD be its own mode's opening after the walk (the carry).
///  4. Return `Some((re_derived, stored))` so the caller can detect drift.
///
/// The mode is read from each shift, not from the register's setting: a change of the setting
/// applies from the next shift open, so every shift is judged by the mode in force WHEN IT
/// OPENED.  The stored opening cannot stand in for it — once the shift closes its row holds the
/// closing drawer, and an inferred "it is 0, so it was reset" would excuse exactly the drift this
/// check exists to report (a carry-mode open written as 0).
///
/// Returns `None` if there is no current open shift.
///
/// Called by `invariant_scan` (existing ledger-reconcile seam; NOT a new
/// startup pass — opt #4).  Pool reads outside write-tx (invariant #1).
pub async fn reconcile_opening_anchor(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<(i64, i64)>> {
    // The shift checked, its place, its stored opening and the mode it was opened in.
    let open_shift: Option<(i64, i64, String)> = sqlx::query_as(
        // ordering-justified: `rowid` is unique. Since migration 053 a DETACHED shift
        // (`CLOSING_LOCAL_PENDING_DRAIN`, not current) may stand in these states beside the
        // current one, so the current shift is taken by its pointer, never "some row that is not
        // closed"; the newest row only when there is no pointer.
        "SELECT s.rowid, s.cash_balance_kop, s.opening_cash_mode \
         FROM shifts s \
         WHERE s.fiscal_number = ?1 \
           AND s.state NOT IN ('CLOSED','REQUIRES_MANUAL_RECONCILIATION','ERROR','CREATED') \
           AND (s.shift_id = (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?1) \
                OR (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?1) IS NULL) \
         ORDER BY s.rowid DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;

    let Some((open_rowid, stored_opening, open_mode)) = open_shift else {
        return Ok(None);
    };

    // Walk the older closed and detached rows in close order to accumulate carry. (`closed_at`
    // is stamped only by the senior-cashier close seam, which has no production caller; a
    // detached row has none — so in production this is `rowid` order.)
    let older: Vec<(Vec<u8>, String, String, i64)> = sqlx::query_as(
        "SELECT shift_id, state, opening_cash_mode, cash_balance_kop FROM shifts \
         WHERE fiscal_number = ? AND rowid < ? \
           AND state IN ('CLOSED', 'CLOSING_LOCAL_PENDING_DRAIN', \
                         'REQUIRES_MANUAL_RECONCILIATION') \
         ORDER BY closed_at ASC, rowid ASC",
    )
    .bind(fiscal_number)
    .bind(open_rowid)
    .fetch_all(pool)
    .await?;

    let mut carry: i64 = 0;
    for (shift_id_bytes, state, mode, stored_kop) in older {
        let arr: [u8; 16] = shift_id_bytes
            .try_into()
            .map_err(|_| sqlx::Error::Decode("shift_id not 16 bytes".into()))?;
        let shift_id = ShiftId::from_bytes(arr);
        if state != "CLOSED" {
            // A detached row (older than the checked shift, so not current): the drawer it
            // handed on — its own stored opening plus its counted cash.
            carry = derive_closing_cash(pool, fiscal_number, shift_id, stored_kop).await?;
            continue;
        }
        let (sell, ret, svc_in, svc_out, epz_out) =
            aggregate_shift_cash(pool, fiscal_number, shift_id).await?;
        // opening = the prior carry under this shift's own mode; carry-out = closing.
        let opening = opening_cash_mode(&mode)?.opening_kop(carry);
        carry = derive_cash_on_hand(opening, sell, ret, svc_in, svc_out, epz_out);
    }

    Ok(Some((
        opening_cash_mode(&open_mode)?.opening_kop(carry),
        stored_opening,
    )))
}

/// A shift's stored `opening_cash_mode` (the column's CHECK admits only the two values).
fn opening_cash_mode(stored: &str) -> sqlx::Result<CashCarryMode> {
    CashCarryMode::from_db_str(stored)
        .ok_or_else(|| sqlx::Error::Decode(format!("shifts.opening_cash_mode {stored:?}").into()))
}
