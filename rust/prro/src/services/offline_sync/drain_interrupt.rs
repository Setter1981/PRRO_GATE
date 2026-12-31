//! The interrupted drain (bd `PRRO_GATE-e69`, step 3): while the tax service cannot be asked, a
//! register whose offline backlog was being delivered goes back to selling offline.
//!
//! **The principle.** The register sells offline while the tax service cannot be asked; once it
//! answers something that can be read, today's rules apply unchanged (heal, or stay stopped for a
//! person).
//!
//! The link drops in the middle of the drain. Before this module nothing returned the register to
//! `OFFLINE` — there was no `GOING_ONLINE → OFFLINE` and no `DRAINING → OPEN`: a replay whose
//! `lastChk` could not be asked left every sale refused (`NODE_GOING_ONLINE`), a send with no
//! answer left the register in `STOP_MODE` over its hold until the tax service answered again.
//! Yet the outage simply goes on, and offline is what an outage is for. Live facts (the test
//! server, experiments E4 and E19b): an offline session whose delivery broke off goes on — after
//! minutes and after 9.8 hours — from the same place, and documents CREATED AFTER the delivery
//! began are accepted into it.
//!
//! ## The two moves
//!
//! [`interrupt`] — ONE write transaction: the node `GOING_ONLINE | STOP_MODE → OFFLINE` (a CAS on
//! the mode read), the session `DRAINING → OPEN` when it is `DRAINING` (an edge of
//! `offline_sessions::allowed_transition`), one Warning [`INTERRUPTED_EVENT`] row (the cause, the
//! mode it came from, the session's state, the held document if any). Its conditions, checked in
//! that transaction in this order; a failed one changes nothing and returns its name
//! ([`NotInterrupted::code`]):
//!
//! * I1 `NO_LIVE_SESSION` — the register has a live offline session (`OPEN` or `DRAINING`);
//! * I2 `SESSION_END_MINTED` — the session's END does not exist, in ANY state
//!   (`session_end::of_session`). An END minted and not issued is still the session's END (the
//!   drain's END step adopts it, the crash-recovery finalize runs that step first — bd
//!   `PRRO_GATE-y84`, #608), and after a refused one only another END is made: after any END row
//!   no other document may follow it in the session. A KNOWN LIMIT: a register over a HELD END (its answer lost,
//!   `held_resolution::is_held_session_end`) stays stopped while the link is down — it does not
//!   sell offline meanwhile — and heals when the tax service answers: the held resolver settles the
//!   END and the drain finishes;
//! * I3 `MANUAL_RECONCILIATION` — no shift of the register is in manual reconciliation
//!   (`delivery_resume::manual_reconciliation(..).none()`, the one definition);
//! * I4 `RESERVATION_NOT_A_DRAIN_HOLD` / `RESTORED_HOLD` — an unresolved reservation of the
//!   register (the S7-2 fence predicate), if there is one, is the resting transient hold of a
//!   drain (`held_resolution::is_drain_hold`, whose live session is `OPEN` or `DRAINING`: an
//!   offline document rests `SENDING` under an `OPEN` session only after an interrupt) and not
//!   one boot restored around a lost `node_state` row (NC-03);
//! * I6 `HOLD_NEEDS_A_PERSON` (review round R1) — the tax service has never answered about THIS
//!   hold with a verdict for a person: a foreign tip, or another of ours the ledger does not explain
//!   (the resolver's `HELD_NEEDS_A_PERSON` mark), a definite refusal of a resend of its
//!   bytes (the resend's `HELD_RESEND_RESULT` row, verdict `Refused`) —
//!   `held_resolution::hold_needs_a_person`. Such an answer is final for the hold: the register
//!   stays stopped for a person. "The attempts are spent" is not such a verdict (nothing was
//!   refused), nor is an answer that cannot be read or is behind (nothing was learnt);
//! * I5 `MODE` — the node is `GOING_ONLINE`, or `STOP_MODE` WITH such a hold (a stop without one
//!   has another cause — 50 holds, a sent document the tax service does not know, boot — and is
//!   not touched).
//!
//! [`restore_stop`] — the node `OFFLINE → STOP_MODE` when a drain hold rests under an interrupted
//! drain ([`hold_rests_offline`]); one Info [`INTERRUPT_ENDED_EVENT`] row. The session stays
//! `OPEN`: the existing completion moves `STOP_MODE → GOING_ONLINE` (a live session exists) and
//! the drain's own `OPEN → DRAINING` follows.
//!
//! ## Who calls them
//!
//! The decision to interrupt is a decision about the register's MODE, and it belongs to the
//! supervisor's loops (as `OFFLINE → GOING_ONLINE` belongs to its return-online probe tick) — not
//! to the drain function or the resolver's core, which only REPORT what they met:
//!
//! * the supervisor's scheduled drain tick (`runtime::supervisor`), when the drain reports its
//!   tick held because the `lastChk` of a `SENT` / `KVT1` head said nothing about what the tax
//!   service holds (`DrainSummary::held_because_lastchk_not_asked`: no answer, an error status,
//!   `-3` / `-4`, a body that does not decode, a check that cannot be opened; NOT an answer that can
//!   be read) — cause [`Cause::LastChkUnreachable`], under the App
//!   reconcile mutex AND the register's write lease, in that order (`App::interrupt_drain`). The
//!   drain's back-off is NOT cleared: the supervisor's return-online probe tick leaves a register
//!   alone while its scheduled drain is not due (review round R3), so a half-open link cycles at
//!   the drain back-off's pace and the register sells offline between the cycles. The probe tick
//!   that brings a register back runs the same drain, with the same interrupt, in the same pass
//!   (`supervisor::drain_register`), and a drain tick that finds it `OFFLINE` leaves the back-off
//!   as it is: the pace does not depend on which of the two loops ticks first;
//! * the same tick, when the drain reports that the tax service's answer about its head is behind
//!   (`DrainSummary::held_because_answer_behind`: `lastChk` named one of the register's own OLDER
//!   taken documents, bd `PRRO_GATE-acif`, what stood before the head, or nothing at all) — cause [`Cause::AnswerBehind`], the same locks, the same
//!   back-off. The head was taken and waits `SENT` / `KVT1`: there is no hold;
//! * the same tick, when the drain reports that it looked before its first send and may send nothing
//!   (`DrainSummary::nothing_may_be_sent`: the tax service's tip could not be read while a lost code
//!   request is outstanding, or the undelivered tail must be re-chained and could not be) — cause
//!   [`Cause::NothingMayBeSent`], the same locks, the same back-off. No document's call was started,
//!   so there is no hold: the node is `GOING_ONLINE` (I5) and the session usually still `OPEN` (I1),
//!   which stays as it is; a sale made meanwhile joins the tail;
//! * the same pass over the register (`supervisor::drain_register`) — cause
//!   [`Cause::NotRegistered`], the same locks — when the tax service says that the register is not
//!   registered (bd `PRRO_GATE-6ax5`): a suspicion stands over a register that is `GOING_ONLINE`, so
//!   no drain will run (looked at BEFORE the drain and its back-off), or a document the drain had
//!   just sent was answered so (`DrainSummary::register_not_registered`) and rests as a drain hold;
//! * the supervisor's held-probe tick, when the resolver's pass reports that the `lastChk` of a
//!   resting hold could not be asked, or that its answer says nothing
//!   (`HeldResolution::last_chk_not_asked`) — cause [`Cause::HeldLastChkUnreachable`], under the
//!   register's write lease.
//!
//! Every caller of [`interrupt`] holds the register's write lease (review round R2): the
//! offline gates of a sale (the close's code reserve, the 36-hour limit) run before its
//! acquire, under the lease, and rely on nothing moving the register INTO `OFFLINE` meanwhile.
//!
//! An operator's own drain and `prro admin check-held` do not interrupt: a person is there.
//! [`restore_stop`] is called where the classic stop is needed: by the resolver's pass when
//! `lastChk` was answered with something that can be read (before slice E2's logic, unchanged
//! after it), by the operator's
//! «Передати ще раз» and rulings before they run (`operator_actions`), and by boot before its
//! per-register loop (boot only ever sees the classic stop) — after it has settled, while the
//! register is still `OFFLINE`, the documents not issued yet of a sale the process died in the
//! middle of (`boot_phase::settle_unissued_before_stop`, review round R6). A sale cannot
//! interleave badly: every interrupt runs under the register's write lease (which every sale
//! holds from its first gate to its last write), and each move is one `BEGIN IMMEDIATE` with a
//! CAS on the mode it read; boot's `restore_stop` moves towards `STOP_MODE`, which a sale's
//! acquire refuses in its own transaction.
//!
//! While a hold rests under the interrupt, the register issues offline: the three fence checks of
//! offline issuance (and the session BEGIN's own "issued?" check) let through exactly the case of
//! [`hold_rests_offline`] ([`offline_issuance_fenced_tx`], one predicate). Nothing but the
//! completion takes such a register to `GOING_ONLINE`: the return-online probe skips it and the
//! operator's `go-online` refuses it.
//!
//! ## An online document's lost answer (bd `PRRO_GATE-hdgz`)
//!
//! The same principle over a document sent ONLINE whose answer was lost: a sale, a return, service
//! cash or a cash advance rests `SENDING`, the register is stopped over it, and the link stays down.
//! [`sell_over_online_hold`] moves the register `STOP_MODE → OFFLINE` — with a new offline session,
//! or in the one a restored stop left `OPEN` — called by the same held-probe tick
//! ([`Cause::HeldLastChkUnreachable`], `App::interrupt_drain`) and by a request that finds no
//! connection (`auto_entry::ensure`, [`Cause::HeldConnectionDown`]), both under the register's write
//! lease. [`hold_rests_offline`] is the one predicate of both holds, so the fence's exemption,
//! [`restore_stop`], boot and the status follow. The document waits where it is; the offline
//! documents chain from what stood before it. It is settled FIRST when the tax service answers; if
//! it was taken, the drain re-chains the offline documents onto it before its first send.
//!
//! Invariant #1: pure SQL — no network, no crypto anywhere here.

use sqlx::{SqliteConnection, SqlitePool};

use crate::db::models::enums::{NodeMode, OfflineSessionState, Severity};
use crate::db::models::ids::OfflineSessionId;
use crate::db::repositories::delivery_reservation::{
    self, ReservationId, HELD_TRANSIENT_HOLD_FROM_WHERE,
};
use crate::db::repositories::fiscal_documents::TransitionOutcome;
use crate::db::repositories::{audit_log, offline_sessions};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::{DbOfflineSessionId, DbOfflineSessionState};
use crate::services::offline_session::open_session_tx;
use crate::services::offline_sync::auto_entry::{
    may_work_offline, EntryInto, NotEntered, AUTO_GO_OFFLINE_EVENT, NOT_ENTERED_EVENT,
};
use crate::services::offline_sync::session_end;
use crate::services::reconciliation::delivery_resume::manual_reconciliation;
use crate::services::reconciliation::held_resolution::{
    hold_needs_a_person, hold_waits_for_the_tax_service, is_drain_hold, is_restored_hold,
    WaitingHold,
};
use crate::services::time_budget::{Clock, EnforcementToggles};
use crate::services::write_path::inline::codes_the_next_offline_sale_needs;
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// The Warning row of an interrupt (entity `node_state`, the register).
pub const INTERRUPTED_EVENT: &str = "OFFLINE_DRAIN_INTERRUPTED";
/// The Info row of [`restore_stop`] (entity `node_state`, the register).
pub const INTERRUPT_ENDED_EVENT: &str = "OFFLINE_DRAIN_INTERRUPT_ENDED";

/// Why the drain is interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The drain's `lastChk` of a `SENT` / `KVT1` head could not be asked, or its answer says
    /// nothing.
    LastChkUnreachable,
    /// The resolver's `lastChk` over a resting drain hold could not be asked, or its answer says
    /// nothing.
    HeldLastChkUnreachable,
    /// The tax service's answer about the drain's head is behind: it named one of the register's
    /// own OLDER taken documents, or nothing (the `SENT_PROBE_LAST_CHK_BEHIND` row says which).
    AnswerBehind,
    /// The drain looked before its first send and may send nothing (the Warning
    /// `OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ` / `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED` row says why).
    NothingMayBeSent,
    /// A request came to a register stopped over a resting ONLINE document, and no connection to
    /// the tax service could be opened ([`sell_over_online_hold`] only).
    HeldConnectionDown,
    /// The tax service says the register is not registered: it answered so to a document of the
    /// drain, or a suspicion stands (`registration_check`) and no drain runs at all.
    NotRegistered,
}

impl Cause {
    /// The row's `cause`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LastChkUnreachable => "lastchk_unreachable",
            Self::HeldLastChkUnreachable => "held_lastchk_unreachable",
            Self::AnswerBehind => "answer_behind",
            Self::NothingMayBeSent => "nothing_may_be_sent",
            Self::HeldConnectionDown => "held_connection_down",
            Self::NotRegistered => "not_registered",
        }
    }
}

/// Why the drain was NOT interrupted — the condition that failed (nothing was changed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotInterrupted {
    /// I1 — the register has no `OPEN` / `DRAINING` offline session.
    NoLiveSession,
    /// I2 — the session's END was minted.
    SessionEndMinted,
    /// I3 — a shift of the register is in manual reconciliation.
    ManualReconciliation,
    /// I4 — an unresolved reservation of the register is not the resting hold of a drain.
    ReservationNotADrainHold,
    /// I4 — the hold is one boot restored around a lost `node_state` row (NC-03).
    RestoredHold,
    /// I6 — the tax service has answered about this hold with a verdict for a person.
    HoldNeedsAPerson,
    /// I5 — the node's mode allows no interrupt.
    Mode { mode: String },
    /// [`sell_over_online_hold`] — no online document rests that the register may sell over.
    NoOnlineHold,
    /// [`sell_over_online_hold`] — the live offline session is not `OPEN`, or it is not the one the
    /// entry was judged for.
    SessionNotOpen,
    /// [`sell_over_online_hold`] — the register may not work offline now: the stop stays.
    MayNotWorkOffline(NotEntered),
}

impl NotInterrupted {
    /// The condition's stable name.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoLiveSession => "NO_LIVE_SESSION",
            Self::SessionEndMinted => "SESSION_END_MINTED",
            Self::ManualReconciliation => "MANUAL_RECONCILIATION",
            Self::ReservationNotADrainHold => "RESERVATION_NOT_A_DRAIN_HOLD",
            Self::RestoredHold => "RESTORED_HOLD",
            Self::HoldNeedsAPerson => "HOLD_NEEDS_A_PERSON",
            Self::Mode { .. } => "MODE",
            Self::NoOnlineHold => "NO_ONLINE_HOLD",
            Self::SessionNotOpen => "SESSION_NOT_OPEN",
            Self::MayNotWorkOffline(why) => why.as_str(),
        }
    }
}

/// An interrupt that was carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    /// The mode the node came from.
    pub mode_from: NodeMode,
    /// The session's state before (`OPEN` stays `OPEN`, `DRAINING` became `OPEN`; `OPENING` — the
    /// session was made by the move itself, [`sell_over_online_hold`]).
    pub session_from: OfflineSessionState,
    pub offline_session_id: OfflineSessionId,
}

/// The resting drain hold of `fiscal_number`, on the caller's connection: the reservation of the
/// resting TRANSIENT hold (`HELD_TRANSIENT_HOLD_FROM_WHERE`) when it is a drain hold
/// (`held_resolution::is_drain_hold`), with its document's id. `None` for anything else.
async fn resting_drain_hold(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<(ReservationId, Vec<u8>)>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(&format!(
        "SELECT dr.reservation_id, fd.document_id {HELD_TRANSIENT_HOLD_FROM_WHERE} \
         AND dr.fiscal_number = ? LIMIT 1"
    ))
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((reservation, document)) = row else {
        return Ok(None);
    };
    let Ok(reservation_id) = ReservationId::try_from(reservation.as_slice()) else {
        return Ok(None);
    };
    if !is_drain_hold(conn, reservation_id).await? {
        return Ok(None);
    }
    Ok(Some((reservation_id, document)))
}

/// The node's mode, on the caller's connection (`None` without a `node_state` row).
async fn node_mode(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_optional(&mut *conn)
        .await
}

/// The refusal of a register in the mode [`node_mode`] read.
fn wrong_mode(mode: Option<String>) -> NotInterrupted {
    NotInterrupted::Mode {
        mode: mode.unwrap_or_else(|| "<no node_state row>".to_string()),
    }
}

/// The register's live offline session (`ux_offline_active` allows one) and its state, on the
/// caller's connection: what [`sell_over_online_hold`] judges by and then moves.
async fn live_session(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<(OfflineSessionId, OfflineSessionState)>> {
    let live: Option<(DbOfflineSessionId, DbOfflineSessionState)> = sqlx::query_as(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING', 'OPEN', 'DRAINING') LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(live.map(|(id, state)| (id.0, state.0)))
}

/// The resting ONLINE document `fiscal_number` may sell offline over (bd `PRRO_GATE-hdgz`): the
/// hold that waits for the tax service, of one of the types a register sells over
/// (`held_resolution::hold_waits_for_the_tax_service`, [`WaitingHold::sold_over`]).
pub(crate) async fn resting_online_hold(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<(ReservationId, Vec<u8>)>> {
    Ok(hold_waits_for_the_tax_service(conn, fiscal_number)
        .await?
        .filter(|hold| hold.sold_over)
        .map(|hold: WaitingHold| (hold.reservation_id, hold.document)))
}

/// THE state of a register selling offline over a hold — the one predicate read by
/// [`restore_stop`], by the fence exemption ([`offline_issuance_fenced_tx`]), by the session BEGIN's
/// check, by boot, by the status page and by the Z gate ([`document_sold_over_now`]): the node is
/// `OFFLINE` and the register's unresolved reservation is a resting drain hold (an interrupted
/// drain) or a resting online document ([`resting_online_hold`]). Returns that hold (its reservation
/// and its document's id). Reads only.
pub(crate) async fn hold_rests_offline(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<(ReservationId, Vec<u8>)>> {
    if node_mode(conn, fiscal_number).await?.as_deref() != Some(NodeMode::Offline.as_str()) {
        return Ok(None);
    }
    match resting_drain_hold(conn, fiscal_number).await? {
        Some(hold) => Ok(Some(hold)),
        None => resting_online_hold(conn, fiscal_number).await,
    }
}

/// The offline-issuance fence (CS-3 S7-2) with its ONE exemption, inside the caller's
/// `BEGIN IMMEDIATE`: `true` (refuse) when the register has an unresolved delivery reservation —
/// unless its document rests while the register sells offline ([`hold_rests_offline`]). Read by
/// the three fence checks of offline issuance (`inline::ensure_offline_session_begin`,
/// `stage_sign::resolve_offline_dps_code`, `stage_offline_ack`); every other fence refusal is
/// unchanged. A document issued then chains after the last issued one, as always: the chain seed
/// is not touched by a hold.
pub(crate) async fn offline_issuance_fenced_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    if !delivery_reservation::fn_fence_active_tx(tx, fiscal_number).await? {
        return Ok(false);
    }
    Ok(hold_rests_offline(tx, fiscal_number).await?.is_none())
}

/// THE interrupt (module docs): I1–I5 in one write transaction, then the moves and the row.
/// `Ok(Err(..))`: the condition that failed, nothing changed. The caller holds the lock of its
/// loop (`App::interrupt_drain`).
pub async fn interrupt(
    pool: &SqlitePool,
    fiscal_number: &str,
    cause: Cause,
) -> anyhow::Result<Result<Interrupted, NotInterrupted>> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let fiscal_number = fn_owned.as_str();
            // I1 — a live session (`ux_offline_active` allows one).
            let live: Option<(DbOfflineSessionId, DbOfflineSessionState)> = sqlx::query_as(
                "SELECT offline_session_id, state FROM offline_sessions \
                 WHERE fiscal_number = ? AND state IN ('OPEN', 'DRAINING') LIMIT 1",
            )
            .bind(fiscal_number)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((session, session_state)) = live else {
                return Ok(Err(NotInterrupted::NoLiveSession));
            };
            let (session_id, session_from) = (session.0, session_state.0);
            // I2 — no END row of the session, in any state.
            let end = session_end::of_session(tx, fiscal_number, session_id).await?;
            if end.is_some() {
                return Ok(Err(NotInterrupted::SessionEndMinted));
            }
            // I3 — no shift in manual reconciliation.
            if !manual_reconciliation(tx, fiscal_number).await?.none() {
                return Ok(Err(NotInterrupted::ManualReconciliation));
            }
            // I4 — an unresolved reservation is the resting hold of a drain, not a restored one.
            let hold = if delivery_reservation::fn_fence_active_tx(tx, fiscal_number).await? {
                let Some((reservation_id, document)) =
                    resting_drain_hold(tx, fiscal_number).await?
                else {
                    return Ok(Err(NotInterrupted::ReservationNotADrainHold));
                };
                if is_restored_hold(tx, fiscal_number, reservation_id).await? {
                    return Ok(Err(NotInterrupted::RestoredHold));
                }
                // I6 — the tax service has not answered about this hold with a verdict for a
                // person (review round R1): such an answer is final for the hold.
                if hold_needs_a_person(tx, reservation_id).await? {
                    return Ok(Err(NotInterrupted::HoldNeedsAPerson));
                }
                Some((reservation_id, document))
            } else {
                None
            };
            // I5 — the mode: GOING_ONLINE, or STOP_MODE over such a hold.
            let mode = node_mode(tx, fiscal_number)
                .await?
                .unwrap_or_else(|| "<no node_state row>".to_string());
            let mode_from = match mode.as_str() {
                "GOING_ONLINE" => NodeMode::GoingOnline,
                "STOP_MODE" if hold.is_some() => NodeMode::StopMode,
                _ => return Ok(Err(NotInterrupted::Mode { mode })),
            };

            // The moves: the node (a CAS on the mode read), the session when DRAINING.
            let moved = sqlx::query(
                "UPDATE node_state SET mode = 'OFFLINE' WHERE fiscal_number = ? AND mode = ?",
            )
            .bind(fiscal_number)
            .bind(mode_from.as_str())
            .execute(&mut **tx)
            .await?
            .rows_affected();
            anyhow::ensure!(
                moved == 1,
                "drain interrupt: the mode CAS {} -> OFFLINE moved {moved} rows",
                mode_from.as_str()
            );
            if session_from == OfflineSessionState::Draining {
                let outcome = offline_sessions::transition_state(
                    tx,
                    session_id,
                    OfflineSessionState::Draining,
                    OfflineSessionState::Open,
                    None,
                )
                .await?;
                anyhow::ensure!(
                    outcome == TransitionOutcome::Applied,
                    "drain interrupt: the session CAS DRAINING -> OPEN produced {outcome:?}"
                );
            }
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "cause": cause.as_str(),
                "mode_from": mode_from.as_str(),
                "mode_to": NodeMode::Offline.as_str(),
                "offline_session_id": hex_lower(session_id.as_bytes()),
                "session_from": session_from.as_str(),
                "held_reservation_id": hold.as_ref().map(|(r, _)| hex_lower(r)),
                "held_document_id": hold.as_ref().map(|(_, d)| hex_lower(d)),
            });
            audit_log::append_tx(
                tx,
                "node_state",
                fiscal_number,
                INTERRUPTED_EVENT,
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<_, anyhow::Error>(Ok(Interrupted {
                mode_from,
                session_from,
                offline_session_id: session_id,
            }))
        })
    })
    .await
}

/// THE entry over a resting ONLINE document (module docs, "An online document's lost answer"): a
/// register stopped over it, the tax service out of reach (`cause`), goes on selling offline —
/// `STOP_MODE → OFFLINE` in one write transaction, in one of two forms: with no live offline session
/// a new one is opened with it (Warning `AUTO_GO_OFFLINE`, the automatic entry's own row); with the
/// `OPEN` one a restored stop left, the mode alone (Warning [`INTERRUPTED_EVENT`]). Either row names
/// the resting document. The document is not touched, nor is the chain seed: what is issued from
/// here chains from what stood before it.
///
/// First the mode: only a stopped register is judged — one that sells offline over the hold already
/// is asked about on every pass, and nothing is refused to it. Then: may it work offline now
/// (`auto_entry::may_work_offline`, with the codes the write path asks of its next offline sale)?
/// The shift is judged only for a new session; back in its own `OPEN` one (it was selling there
/// before the stop was put back, and may have closed or opened a shift there) each document meets
/// the write path's guards, as over a drain's hold ([`interrupt`]). No — the stop stays, one Warning
/// `AUTO_GO_OFFLINE_NOT_ENTERED` per hold and reason. Then, in the transaction, the hold and the
/// session are read AGAIN: the answers above were read outside it, and a session that is not the one
/// they were given for moves nothing.
///
/// The caller holds the register's write lease (`App::interrupt_drain`; the request's,
/// `auto_entry::ensure`). No wire call.
pub async fn sell_over_online_hold(
    pool: &SqlitePool,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
    cause: Cause,
) -> anyhow::Result<Result<Interrupted, NotInterrupted>> {
    let (mode, session) = {
        let mut conn = pool.acquire().await?;
        (
            node_mode(&mut conn, fiscal_number).await?,
            live_session(&mut conn, fiscal_number).await?,
        )
    };
    if mode.as_deref() != Some(NodeMode::StopMode.as_str()) {
        return Ok(Err(wrong_mode(mode)));
    }
    // The tax service said the register is not registered: it sells nowhere, the stop stays. No row
    // of its own — the suspicion has its own; none is recorded without the caller's lease.
    if crate::services::registration_check::suspicion_stands(pool, fiscal_number).await? {
        return Ok(Err(NotInterrupted::MayNotWorkOffline(
            NotEntered::RegistrationNotConfirmed,
        )));
    }
    let entry = match session {
        Some((_, OfflineSessionState::Open)) => EntryInto::ItsOpenSession,
        _ => EntryInto::NewSession,
    };
    let codes_needed = codes_the_next_offline_sale_needs(pool, fiscal_number).await?;
    if let Some(why) =
        may_work_offline(pool, clock, toggles, fiscal_number, entry, codes_needed).await?
    {
        say_the_stop_stays(pool, fiscal_number, why, cause).await?;
        return Ok(Err(NotInterrupted::MayNotWorkOffline(why)));
    }
    let new_session = OfflineSessionId::new();
    let opened_at = clock.now_utc().to_rfc3339();
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let fiscal_number = fn_owned.as_str();
            let Some((reservation_id, document)) = resting_online_hold(tx, fiscal_number).await?
            else {
                return Ok(Err(NotInterrupted::NoOnlineHold));
            };
            if live_session(tx, fiscal_number).await? != session {
                return Ok(Err(NotInterrupted::SessionNotOpen));
            }
            let (session_id, session_from) = match session {
                None => (new_session, OfflineSessionState::Opening),
                Some((id, OfflineSessionState::Open)) => (id, OfflineSessionState::Open),
                Some(_) => return Ok(Err(NotInterrupted::SessionNotOpen)),
            };
            let moved = sqlx::query(
                "UPDATE node_state SET mode = 'OFFLINE' \
                 WHERE fiscal_number = ? AND mode = 'STOP_MODE'",
            )
            .bind(fiscal_number)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if moved != 1 {
                return Ok(Err(wrong_mode(node_mode(tx, fiscal_number).await?)));
            }
            let opened_now = session_from == OfflineSessionState::Opening;
            if opened_now {
                open_session_tx(tx, session_id, fiscal_number, &opened_at).await?;
            }
            let mut payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "cause": cause.as_str(),
                "offline_session_id": hex_lower(session_id.as_bytes()),
                "held_reservation_id": hex_lower(&reservation_id),
                "held_document_id": hex_lower(&document),
            });
            let (entity_type, event) = if opened_now {
                payload["reason"] = OVER_A_HOLD_REASON.into();
                payload["mode_before"] = NodeMode::StopMode.as_str().into();
                payload["mode_after"] = NodeMode::Offline.as_str().into();
                ("fn", AUTO_GO_OFFLINE_EVENT)
            } else {
                payload["mode_from"] = NodeMode::StopMode.as_str().into();
                payload["mode_to"] = NodeMode::Offline.as_str().into();
                payload["session_from"] = session_from.as_str().into();
                ("node_state", INTERRUPTED_EVENT)
            };
            audit_log::append_tx(
                tx,
                entity_type,
                fiscal_number,
                event,
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<_, anyhow::Error>(Ok(Interrupted {
                mode_from: NodeMode::StopMode,
                session_from,
                offline_session_id: session_id,
            }))
        })
    })
    .await
}

/// The reason in the row of an entry over a resting online document that opened a session.
pub const OVER_A_HOLD_REASON: &str =
    "a document's answer was lost and the tax service cannot be reached";

/// One Warning `AUTO_GO_OFFLINE_NOT_ENTERED` per hold and reason: the register stays stopped over
/// its resting online document because it may not work offline. Best effort in the count only: both
/// callers hold the register's lease.
async fn say_the_stop_stays(
    pool: &SqlitePool,
    fiscal_number: &str,
    why: NotEntered,
    cause: Cause,
) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    let Some((reservation_id, document)) = resting_online_hold(&mut conn, fiscal_number).await?
    else {
        return Ok(());
    };
    let reservation = hex_lower(&reservation_id);
    let said: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
          WHERE event_type = ? AND entity_type = 'fn' AND entity_id = ? \
            AND json_extract(event_payload_json, '$.held_reservation_id') = ? \
            AND json_extract(event_payload_json, '$.why') = ?)",
    )
    .bind(NOT_ENTERED_EVENT)
    .bind(fiscal_number)
    .bind(&reservation)
    .bind(why.as_str())
    .fetch_one(&mut *conn)
    .await?;
    drop(conn);
    if said {
        return Ok(());
    }
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "why": why.as_str(),
        "cause": cause.as_str(),
        "held_reservation_id": reservation,
        "held_document_id": hex_lower(&document),
    });
    audit_log::append(
        pool,
        "fn",
        fiscal_number,
        NOT_ENTERED_EVENT,
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// [`resting_online_hold`] on a pool connection, for the callers of [`sell_over_online_hold`].
pub(crate) async fn online_hold_rests(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    Ok(resting_online_hold(&mut conn, fiscal_number)
        .await?
        .is_some())
}

/// THE restore (module docs): the node `OFFLINE → STOP_MODE` when a hold rests while the register
/// sells offline ([`hold_rests_offline`]), one Info [`INTERRUPT_ENDED_EVENT`] row naming
/// `by` (who needed the classic stop: the resolver, the operator, boot), in one write
/// transaction. `false`: nothing to restore, nothing written. The session stays as it is.
pub async fn restore_stop(
    pool: &SqlitePool,
    fiscal_number: &str,
    by: &'static str,
) -> anyhow::Result<bool> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move { restore_stop_tx(tx, &fn_owned, by).await })
    })
    .await
}

/// [`restore_stop`] in the caller's write transaction (`services::registration_check`: a register
/// blocked while it sold offline over a hold).
pub(crate) async fn restore_stop_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    by: &'static str,
) -> anyhow::Result<bool> {
    let Some((reservation_id, document)) = hold_rests_offline(tx, fiscal_number).await? else {
        return Ok(false);
    };
    let moved = sqlx::query(
        "UPDATE node_state SET mode = 'STOP_MODE' \
         WHERE fiscal_number = ? AND mode = 'OFFLINE'",
    )
    .bind(fiscal_number)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    anyhow::ensure!(
        moved == 1,
        "restore stop: the mode CAS OFFLINE -> STOP_MODE moved {moved} rows"
    );
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "by": by,
        "mode_from": NodeMode::Offline.as_str(),
        "mode_to": NodeMode::StopMode.as_str(),
        "held_reservation_id": hex_lower(&reservation_id),
        "held_document_id": hex_lower(&document),
    });
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        INTERRUPT_ENDED_EVENT,
        Severity::Info,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(true)
}

/// [`hold_rests_offline`] on a pool connection, for readers outside a transaction (the status
/// page's `attention`, the return-online probe's skip and the drain's prerequisite read the fence
/// itself).
pub async fn hold_rests_offline_now(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    Ok(hold_rests_offline(&mut conn, fiscal_number)
        .await?
        .is_some())
}

/// The id of the document the register sells offline over now ([`hold_rests_offline`], either
/// hold), on a pool connection: what the Z gate lets a Z through over (`z_builder::z_gate`). Never a
/// hold the tax service already answered for a person (`hold_needs_a_person`): that receipt's fate
/// is a person's, and the Z waits for it.
pub(crate) async fn document_sold_over_now(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<Vec<u8>>> {
    let mut conn = pool.acquire().await?;
    let Some((reservation_id, document)) = hold_rests_offline(&mut conn, fiscal_number).await?
    else {
        return Ok(None);
    };
    if hold_needs_a_person(&mut conn, reservation_id).await? {
        return Ok(None);
    }
    Ok(Some(document))
}
