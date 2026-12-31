//! CS-3 gap 4a — the operator-completion orchestrator (design §3.4).
//!
//! The SOLE production caller of `delivery_reservation::complete_operator_pending`, and the sole
//! caller of the operator-only shift rollback edge `Opening -> Closed` (shifts §4.1 edge 16). Its
//! one production entry point is `admin::resolve_operator_pending` (the CLI
//! `prro admin resolve-operator-pending`); the sole-caller claim is machine-checked by
//! `tests/k3y_operator_completion_shift_projection.rs`, which drives that CLI seam and asserts the
//! projection + audit this module owns.
//!
//! **bd PRRO_GATE-k3y (2026-08-01):** this paragraph previously asserted that role while the admin
//! CLI called `complete_operator_pending` DIRECTLY, bypassing everything below. The claim read as
//! authoritative and was false; the bypass silently dropped the shift projection and the Critical
//! audit, and a later boot orphaned the DPS-accepted shift. If this module is ever again reachable
//! only from tests, the named test goes RED — the claim is no longer maintained by hand.
//!
//! It resolves a PENDING reservation held under STOP_MODE (a SubmittedUnknown / crashed send) with
//! a typed operator resolution, in the caller's ONE `BEGIN IMMEDIATE` (the admin path runs the
//! `status_rro` probe OUTSIDE the tx first — invariant #1):
//!
//!   1. for an ONLINE shift-family document (SHIFT_OPEN / SHIFT_CLOSE / Z_REPORT) it applies the
//!      shift-state projection via [`apply_shift_transition`] — the sole `node_state.shift_state`
//!      writer (a repository must NOT invert into the service layer). Accepted commits the forward
//!      edge (`Opening -> Opened` / `Closing -> Closed`); not-accepted commits the rollback
//!      (`Opening -> Closed` for a never-opened shift; `Closing -> Opened` for a not-closed one);
//!   2. it runs the repository core [`complete_operator_pending`] (document `Sending -> Sent`/`RMR`,
//!      SFN, origin-split seed, `APPLIED`, pointer clear, verified mode target);
//!   3. a not-accepted ruling, online or offline, gives back the Z numbers of the Z reports it ruled
//!      out or cancelled (no gap in the register's Z numbering — migration 057). On an OFFLINE
//!      document it is one of two: `NotAcceptedOffline` cancels the offline documents behind it,
//!      `NotAcceptedOfflineDeliverRest` keeps them for the drain ([`DeliverRestRefused`] — where it
//!      may not), names them in the row, and names a kept Z that still counts the ruled-out
//!      document;
//!   4. it appends an audit row with the resolution + result: Critical for a person's ruling,
//!      Warning for the held resolver's automatic one.
//!
//! All of that is ONE transaction — a shift-projection or core failure rolls the whole thing back.
//!
//! Scope (gap 4a): ONLINE shift-family + regular documents. An OFFLINE-origin not-accepted needs
//! the OLPD/CLPD rollback + OLA cohort cleanup + predecessor-seed repair, which the core now
//! performs itself (`NotAcceptedOffline`, bd PRRO_GATE-2nk) or refuses via its fork guards
//! (`LaterSuccessorIssued` / `LaterSuccessorInFlight` / `LaterSuccessorInvalidState`); an
//! origin-mismatched resolution is refused with `OriginMismatch`. Every one of those is surfaced
//! here unchanged. (The names `ShiftFamilyNotSupported` / `OfflineCohortCleanupRequired` this
//! paragraph used to cite are gone from `CompletionError` — corrected under bd PRRO_GATE-k3y.)

use super::held_resolution::{is_held_session_end, resolution_severity};
use crate::db::models::enums::{DocType, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, ShiftId};
use crate::db::repositories::delivery_reservation::{
    complete_operator_pending, CompletionResult, OperatorResolution, ReservationId,
};
use crate::db::repositories::fiscal_documents::stands_sql;
use crate::db::repositories::shifts::TransitionOutcome;
use crate::db::repositories::{audit_log, delivery_reservation, node_state, shifts};
use crate::db::tx::WriteTxConn;
use crate::db::types::{DbDocType, DbDocumentId, DbShiftId};
use crate::services::cash_ledger;
use crate::services::reconciliation::delivery_resume;
use crate::services::shift::transition::apply_shift_transition;

/// Why [`complete_operator_resolution`] could not complete (nothing is mutated on any of these —
/// the whole `BEGIN IMMEDIATE` rolls back).
#[derive(Debug, thiserror::Error)]
pub enum OperatorCompletionError {
    /// No reservation row for the id.
    #[error("reservation not found for operator completion")]
    ReservationNotFound,
    /// The reservation's immutable document row is gone.
    #[error("document row missing")]
    DocumentMissing,
    /// A shift-family document carries no `shift_id` (structural breach).
    #[error("shift-family document has no shift_id")]
    ShiftMissing,
    /// A `MacReseed` resolution on a shift-family document — the §3.4 matrix has no such cell
    /// (a `-12` chain-seed correction is not defined for SHIFT_OPEN / SHIFT_CLOSE / Z_REPORT).
    #[error("MacReseed is not a defined shift-family resolution")]
    MacReseedOnShiftFamily,
    /// The shift was not in the expected state for the resolution (the `apply_shift_transition`
    /// CAS produced a non-`Applied` outcome — a stale local projection).
    #[error("shift-state projection failed: {0:?}")]
    ShiftProjectionFailed(TransitionOutcome),
    /// A `NotAcceptedOffline` ruling on the shift's own `SHIFT_OPEN` / Z whose shift cannot be
    /// taken back: the state it had before the drain's stop cannot be told, or the ruling's edge
    /// does not leave it.
    #[error("a not-accepted-offline ruling is refused: {0}")]
    HeldShift(#[from] delivery_resume::HeldShiftRefused),
    /// Slice E1a — a "not accepted" ruling on a hold (of any class) whose newest wire attempt is a
    /// RESEND, the resolver's or the operator's, still inside its window (started less than
    /// `held_resolution::HELD_RESEND_MIN_GAP_SECS` ago, answered or not): the tax service may still
    /// take it. Nothing changed.
    #[error(
        "a resend of this document is still inside its window (attempt {attempt}, open={open}); \
         run check-held after {wait_secs} s and rule on its answer"
    )]
    ResendInFlight {
        attempt: i64,
        open: bool,
        wait_secs: i64,
    },
    /// Design "a new shift during a long outage", slice 3 (operator's decision 3): a
    /// `NotAcceptedOffline` ruling while the register has a DETACHED shift — a shift closed
    /// offline and not yet delivered, after which the next shift was opened (any state of it).
    /// The rollback that ruling makes cancels the later documents of the whole offline SESSION
    /// and rewinds the chain across the shift boundary, and the edges 17 / 18 it applies need
    /// the document's shift to be the current one — none of that is built across a boundary,
    /// whichever shift the held document is in. Refused before anything is written; nothing
    /// changed. The ruling that keeps the rest cancels nothing and is allowed there
    /// (`NotAcceptedOfflineDeliverRest`, bd `PRRO_GATE-dary`; where not — [`DeliverRestRefused`]).
    #[error(
        "a not-accepted-offline ruling is refused: the register has {detached} shift(s) closed \
         offline and not yet delivered, after which the next shift was opened — the rollback is \
         not built across a shift boundary; rule not-accepted-offline-deliver-rest, or remove the \
         cause and send the document again (retry-delivery, «Передати ще раз»); otherwise contact \
         support"
    )]
    NotAcceptedOfflineAcrossShifts { detached: usize },
    /// A `NotAccepted` ruling on the held END of the offline session being delivered
    /// (`held_resolution::is_held_session_end`): a lost answer. Its bytes do not go stale and
    /// «Передати ще раз» delivers them, so there is nothing to rule out: another END would be made
    /// in its place (`offline_sync::session_end`) and might meet the one the tax service took after
    /// all. (An END whose answer could not be used is no such hold: it may be ruled out, and then the
    /// next one is made.) Refused before anything is written; `Accepted` is not restricted.
    #[error(
        "SESSION_END_ONLY_DELIVERED: the held document is the END of the offline session being \
         delivered; only the delivery of an END closes the session, so one that waits for an \
         answer is never ruled not accepted — send it again (retry-delivery, «Передати ще раз»)"
    )]
    NotAcceptedOverSessionEnd,
    /// A `NotAcceptedOfflineDeliverRest` ruling on a document whose rest cannot be delivered.
    /// Refused before anything is written; nothing changed.
    #[error("{0}")]
    DeliverRest(#[from] DeliverRestRefused),
    /// The repository core refused (stale authority / hold / offline gap-4b boundary / …).
    #[error(transparent)]
    Completion(#[from] delivery_reservation::CompletionError),
    /// A lower-level SQLite error (incl. a shift transition / mirror structural failure).
    #[error("db: {0}")]
    Db(String),
}

/// Why the documents behind a held one cannot be delivered without it (operator's decision
/// 2026-12-22): the ruling "not accepted — deliver the rest" is refused, "cancel the rest"
/// (`NotAcceptedOffline`) is the one offered — but beside a detached shift, where that one is
/// refused too and the document is only sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeliverRestRefused {
    /// The held document is the offline session's BEGIN.
    #[error(
        "DELIVER_REST_OVER_SESSION_BEGIN: the held document is the BEGIN of the offline session — \
         without it the tax service does not know the session, and no document of it can be \
         delivered; rule not-accepted-offline"
    )]
    SessionBegin,
    /// The held document is the opening of a shift opened offline.
    #[error(
        "DELIVER_REST_OVER_SHIFT_OPEN: the held document is the opening of a shift opened offline \
         — without it the tax service does not know the shift, and no document of it can be \
         delivered; rule not-accepted-offline"
    )]
    OfflineShiftOpen,
    /// The held document was issued online: nothing waits behind it.
    #[error(
        "DELIVER_REST_NOT_AN_OFFLINE_DOCUMENT: the held document is not an offline one — nothing \
         waits to be delivered behind it; rule not-accepted"
    )]
    NotAnOfflineDocument,
    /// The held document is the Z / `SHIFT_CLOSE` of a DETACHED shift: ruled out, it would open
    /// that shift again beside the register's working one.
    #[error(
        "DELIVER_REST_OVER_DETACHED_SHIFT_CLOSE: the held document closes a shift after which the \
         next one was opened — ruled out, it would open that shift again beside the next one; \
         remove the cause and send the document again (retry-delivery, «Передати ще раз»); \
         otherwise contact support"
    )]
    DetachedShiftClose,
}

impl DeliverRestRefused {
    /// `None` — the rest behind a held document of this type and origin can be delivered.
    /// `of_a_detached_shift`: the document's shift is one of `shifts::detached_for_fn`.
    fn of(doc_type: DocType, offline: bool, of_a_detached_shift: bool) -> Option<Self> {
        match doc_type {
            _ if !offline => Some(Self::NotAnOfflineDocument),
            DocType::OfflineSessionBegin => Some(Self::SessionBegin),
            DocType::ShiftOpen => Some(Self::OfflineShiftOpen),
            DocType::ZReport | DocType::ShiftClose if of_a_detached_shift => {
                Some(Self::DetachedShiftClose)
            }
            _ => None,
        }
    }
}

/// Why the ledger refuses `resolution`, one of the two "not accepted" rulings on an OFFLINE
/// document, over the held document of `doc_type` and `shift_id`; `detached` — the register's
/// detached shifts (`shifts::detached_for_fn`). `None` — not refused here (any other resolution
/// too). Pure, and the one answer: the ruling asks it ([`refuse_by_the_ledger`]), and the
/// maintenance page asks it which of the two to offer.
///
/// * "Cancel the rest" — never while the register has a detached shift, whichever shift the
///   document is in: it would cancel the next shift's opening.
/// * "Deliver the rest" — anywhere the rest can be delivered without the document
///   ([`DeliverRestRefused`]).
pub(crate) fn offline_ruling_refused(
    resolution: &OperatorResolution,
    doc_type: DocType,
    offline: bool,
    shift_id: Option<ShiftId>,
    detached: &[ShiftId],
) -> Option<OperatorCompletionError> {
    match resolution {
        OperatorResolution::NotAcceptedOffline if !detached.is_empty() => {
            Some(OperatorCompletionError::NotAcceptedOfflineAcrossShifts {
                detached: detached.len(),
            })
        }
        OperatorResolution::NotAcceptedOfflineDeliverRest => {
            let of_a_detached_shift = shift_id.is_some_and(|id| detached.contains(&id));
            DeliverRestRefused::of(doc_type, offline, of_a_detached_shift).map(Into::into)
        }
        _ => None,
    }
}

/// The held document a ruling is about.
pub(crate) struct RuledDocument {
    fiscal_number: String,
    document_id: DocumentId,
    doc_type: DocType,
    shift_id: Option<DbShiftId>,
    online: bool,
}

/// A ruling that the tax service did not accept the held document.
pub(crate) fn rules_not_accepted(resolution: &OperatorResolution) -> bool {
    matches!(resolution, OperatorResolution::NotAccepted) || resolution.rules_out_offline()
}

/// Steps 1 – 1b: the reservation's document, and the refusals of `resolution` that the ledger alone
/// decides. Read twice for a person's ruling: before the tax service is asked about it
/// (`accepted_check`: a ruling the ledger refuses asks nothing), and in the ruling's own
/// transaction. Reads only.
pub(crate) async fn refuse_by_the_ledger(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    resolution: &OperatorResolution,
) -> Result<RuledDocument, OperatorCompletionError> {
    // 1. The reservation's document + FN (the core re-reads the reservation; this is for the
    //    shift-projection decision, which the core intentionally does NOT make).
    let res: Option<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT document_id, fiscal_number FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;
    let (doc_id_blob, fiscal_number) = res.ok_or(OperatorCompletionError::ReservationNotFound)?;
    let doc_id_arr: [u8; 16] = doc_id_blob
        .as_slice()
        .try_into()
        .map_err(|_| OperatorCompletionError::Db("document_id != 16 bytes".into()))?;
    let doc_id = DocumentId::from_bytes(doc_id_arr);

    // 1a. The document family + origin + shift, and what they and the register's detached shifts
    //     refuse of a "not accepted" ruling on an offline document. `Accepted` is not restricted.
    let doc: Option<(DbDocType, Option<DbShiftId>, Option<i64>)> = sqlx::query_as(
        "SELECT doc_type, shift_id, offline_fiscal_no FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(DbDocumentId(doc_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;
    let (doc_type, shift_id, offline_fiscal_no) =
        doc.ok_or(OperatorCompletionError::DocumentMissing)?;
    let doc_type = doc_type.0;
    let online = offline_fiscal_no.is_none();
    if resolution.rules_out_offline() {
        let detached: Vec<ShiftId> = shifts::detached_for_fn_tx(tx, &fiscal_number)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?
            .into_iter()
            .map(|shift| shift.shift_id)
            .collect();
        let shift_id = shift_id.as_ref().map(|id| id.0);
        if let Some(refusal) =
            offline_ruling_refused(resolution, doc_type, !online, shift_id, &detached)
        {
            return Err(refusal);
        }
    }

    // 1a'. No `NotAccepted` of the held END of the session being delivered: it is sent again
    //      instead. `Accepted` is not restricted.
    if matches!(resolution, OperatorResolution::NotAccepted)
        && is_held_session_end(tx, reservation_id)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?
    {
        return Err(OperatorCompletionError::NotAcceptedOverSessionEnd);
    }

    // 1b. No "not accepted" while a RESEND may still be in flight, whatever the hold's class and
    //     whoever sent it: the tax service may still be taking a send that has left. A second send
    //     exists only as a resend — the resolver's (transient holds) or the operator's «Передати
    //     ще раз» (any class it retries) — so the attempts' own rows tell. The operator's
    //     `OPERATOR_DELIVERY_RETRY` row cannot: it is written only with the result, and a process
    //     that died between the send and that row leaves none. A hold with a single (first)
    //     attempt is ruled at once. `Accepted` is not restricted.
    if rules_not_accepted(resolution) {
        let newest = crate::db::repositories::transport_trace::newest_send_tx(tx, doc_id)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;
        if let Some(n) = newest {
            let gap = crate::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS;
            let a_resend = n.sends >= 2;
            // Time alone decides: the tax service can still be taking a send only for so long
            // after it left. A row left OPEN by a crash (closed by the boot scanner only once it
            // is a minute old, and only at a start) must not lock the operator out for longer
            // than the window itself.
            let in_window = n.age_secs < gap;
            if a_resend && in_window {
                return Err(OperatorCompletionError::ResendInFlight {
                    attempt: n.sends,
                    open: n.open,
                    wait_secs: (gap - n.age_secs).max(0),
                });
            }
        }
    }

    Ok(RuledDocument {
        fiscal_number,
        document_id: doc_id,
        doc_type,
        shift_id,
        online,
    })
}

/// Complete a PENDING operator resolution (CS-3 gap 4a, design §3.4). See the module docs.
///
/// The `resolution` is trusted administrative input (the admin facade validated the out-of-tx
/// `status_rro` snapshot + `open_shift` agreement before opening this tx).
pub async fn complete_operator_resolution(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
) -> Result<CompletionResult, OperatorCompletionError> {
    complete_operator_resolution_as(tx, reservation_id, resolution, None).await
}

/// [`complete_operator_resolution`] with the `actor` recorded on its `OPERATOR_COMPLETION` audit row.
/// `None` is the operator at the CLI (unchanged); bd `PRRO_GATE-6bj` step 2's automatic resolution
/// passes `system:held-resolver` (`held_resolution::HELD_RESOLVER_ACTOR`). One implementation, two
/// entries — the only difference is the attribution, and the row's severity with it
/// (`held_resolution::resolution_severity`: a person's CRITICAL, the resolver's WARNING).
pub async fn complete_operator_resolution_as(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
    actor: Option<&str>,
) -> Result<CompletionResult, OperatorCompletionError> {
    let RuledDocument {
        fiscal_number,
        document_id: doc_id,
        doc_type,
        shift_id,
        online,
    } = refuse_by_the_ledger(tx, reservation_id, &resolution).await?;
    let not_accepted = rules_not_accepted(&resolution);
    let deliver_rest = matches!(
        resolution,
        OperatorResolution::NotAcceptedOfflineDeliverRest
    );

    // 3. Shift-state projection (design §3.4): for a shift-family document, apply the shift edge
    //    FIRST in the same tx. The operator-only rollback edges 16/17/18 are reachable ONLY here
    //    (pinned by the sole-caller test). ONLINE not-accepted rolls Opening->Closed / Closing->
    //    Opened; OFFLINE not-accepted rolls OLPD->Closed / CLPD->OLPD. OFFLINE **Accepted** gets
    //    NO operator shift edge — the drain finalize owns OLPD->Opened / CLPD->Closed
    //    (`backlog_drain.rs`); `shift_projection` returns None so the shift stays pending-drain.
    //    A definite refusal of the held document also sent the shift to manual reconciliation: for
    //    the offline rollback it is first returned to the state it had before that stop — the
    //    state "resume delivery" would return it to, by its own derivation — and then takes the
    //    same edge, in this one transaction.
    let mut shift_before_stop = None;
    if let Some((from, to)) = shift_projection(doc_type, &resolution, online)? {
        let shift_id = shift_id.ok_or(OperatorCompletionError::ShiftMissing)?.0;
        if resolution.rules_out_offline() {
            shift_before_stop =
                delivery_resume::return_held_documents_shift(tx, &fiscal_number, shift_id, from)
                    .await
                    .map_err(|e| OperatorCompletionError::Db(e.to_string()))??;
        }
        let outcome = apply_shift_transition(tx, &fiscal_number, shift_id, from, to)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;
        if outcome != TransitionOutcome::Applied {
            return Err(OperatorCompletionError::ShiftProjectionFailed(outcome));
        }
    }

    // 4. Repository core: document / SFN / seed / APPLIED / pointer / verified mode.
    let result = complete_operator_pending(tx, reservation_id, resolution.clone()).await?;

    // 4a. The Z numbers of the Z reports this ruling took out of the chain — the held document's
    //     own, online or offline, and every cancelled one's — go back to the counter.
    let z_numbers_given_back = if not_accepted {
        let mut ruled_out: Vec<DocumentId> =
            result.cancelled_cohort.iter().map(|(id, _)| *id).collect();
        ruled_out.push(doc_id);
        give_back_z_numbers(tx, &fiscal_number, &ruled_out, actor)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?
    } else {
        Vec::new()
    };

    // 5. Audit (durable evidence, design §3.4): CRITICAL for a person's ruling, WARNING for the
    //    held resolver's own (`held_resolution::resolution_severity`). P4 — itemise the cancelled OLA
    //    cohort (document_id + lnd) and the rewound predecessor seed, so the record proves exactly
    //    which locally-issued documents were cancelled and where the chain was rewound.
    let entity = hex_lower(&reservation_id);
    let cancelled: Vec<String> = result
        .cancelled_cohort
        .iter()
        .map(|(id, lnd)| {
            format!(
                "{{\"doc\":\"{}\",\"lnd\":{}}}",
                hex_lower(id.as_bytes()),
                lnd
            )
        })
        .collect();
    let rewound_seed = match &result.rewound_predecessor_seed {
        None => "null".to_string(),
        Some(None) => "\"genesis\"".to_string(),
        Some(Some(h)) => format!("\"{}\"", hex_lower(h)),
    };
    let kept_tail_fields = if deliver_rest {
        kept_tail_fields(tx, doc_id, doc_type, shift_id, &result.kept_tail)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?
    } else if result.kept_tail.is_empty() {
        String::new()
    } else {
        // An online document accepted with offline ones sold over it (bd `PRRO_GATE-hdgz`): they
        // chain from what stood before it until the drain re-chains them.
        let kept: Vec<serde_json::Value> = result
            .kept_tail
            .iter()
            .map(|(id, lnd)| serde_json::json!({ "doc": hex_lower(id.as_bytes()), "lnd": lnd }))
            .collect();
        format!(",\"kept_tail\":{}", serde_json::Value::Array(kept))
    };
    let z_carries_field = if matches!(resolution, OperatorResolution::NotAccepted) {
        z_carries_field(tx, doc_id, doc_type)
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?
    } else {
        String::new()
    };
    let payload = format!(
        "{{\"resolution\":\"{}\",\"applied\":{},\"seed_advanced\":{},\"mode_target\":\"{:?}\",\
         \"cancelled_cohort\":[{}],\"rewound_seed\":{}{}{}{}{}}}",
        resolution_tag(&resolution),
        result.applied,
        result.seed_advanced,
        result.mode_target,
        cancelled.join(","),
        rewound_seed,
        // The held document's shift was taken out of manual reconciliation by this ruling.
        shift_before_stop.map_or(String::new(), |s| format!(
            ",\"shift_before_stop\":\"{}\"",
            s.as_str()
        )),
        // Each with its document: the way back of migration 057 may clear the document's column.
        if z_numbers_given_back.is_empty() {
            String::new()
        } else {
            let named: Vec<serde_json::Value> = z_numbers_given_back
                .iter()
                .map(|(id, number)| {
                    serde_json::json!({
                        "document_id": hex_lower(id.as_bytes()),
                        "z_report_number": number,
                    })
                })
                .collect();
            format!(
                ",\"z_numbers_given_back\":{}",
                serde_json::Value::Array(named)
            )
        },
        kept_tail_fields,
        z_carries_field,
    );
    audit_log::append_tx(
        tx,
        "delivery_reservation",
        &entity,
        "OPERATOR_COMPLETION",
        resolution_severity(actor),
        actor,
        Some(&payload),
    )
    .await
    .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;

    Ok(result)
}

/// The fields only a `NotAcceptedOfflineDeliverRest` ruling's row carries: `kept_tail` — every
/// document left to be delivered; `z_carries_ruled_out` — every Z among them (a `SHIFT_CLOSE` is
/// one) that closes the ruled-out document's shift, detached or current. Such a Z is delivered as
/// it was printed: its sums still count the ruled-out document (operator's decision 2026-12-22), so
/// the difference is NAMED here, never recomputed. `ruled_out_total_kop` is what the document added
/// to that Z (`cash_ledger::z_contribution_kop`; `null` — a document a Z sums nothing of).
async fn kept_tail_fields(
    tx: &mut WriteTxConn<'_>,
    ruled_out: DocumentId,
    ruled_out_type: DocType,
    ruled_out_shift: Option<DbShiftId>,
    kept_tail: &[(DocumentId, i64)],
) -> sqlx::Result<String> {
    let mut kept = Vec::with_capacity(kept_tail.len());
    let mut z_reports = Vec::new();
    for (id, lnd) in kept_tail {
        let (doc_type, shift_id, z_report_number): (DbDocType, Option<DbShiftId>, Option<i64>) =
            sqlx::query_as(
                "SELECT doc_type, shift_id, z_report_number FROM fiscal_documents \
                 WHERE document_id = ?",
            )
            .bind(DbDocumentId(*id))
            .fetch_one(&mut **tx)
            .await?;
        let doc = hex_lower(id.as_bytes());
        kept.push(serde_json::json!({
            "doc": doc,
            "lnd": lnd,
            "doc_type": doc_type.0.as_str(),
        }));
        let closes_a_shift = matches!(doc_type.0, DocType::ZReport | DocType::ShiftClose);
        if closes_a_shift && shift_id.is_some() && shift_id == ruled_out_shift {
            z_reports.push((doc, z_report_number));
        }
    }
    Ok(format!(
        ",\"kept_tail\":{},\"z_carries_ruled_out\":{}",
        serde_json::Value::Array(kept),
        z_carries(tx, ruled_out, ruled_out_type, z_reports).await?,
    ))
}

/// The same `z_carries_ruled_out` of a `NotAccepted` ruling: the Z that was issued over the online
/// document while its answer was lost, and counted it (`z_builder::z_gate`, operator's decision
/// 2026-12-27) — it is named by that Z's `Z_OVER_UNCONFIRMED_DOCUMENT` row, and still stands. No
/// such Z — no field.
async fn z_carries_field(
    tx: &mut WriteTxConn<'_>,
    ruled_out: DocumentId,
    ruled_out_type: DocType,
) -> sqlx::Result<String> {
    let z_reports: Vec<(String, Option<i64>)> = sqlx::query_as(concat!(
        "SELECT DISTINCT lower(hex(z.document_id)), z.z_report_number \
         FROM fiscal_documents d \
         JOIN audit_log a ON a.entity_type = 'shift' AND a.entity_id = lower(hex(d.shift_id)) \
                         AND a.event_type = 'Z_OVER_UNCONFIRMED_DOCUMENT' \
         JOIN json_each(a.event_payload_json, '$.documents') n \
           ON json_extract(n.value, '$.document_id') = lower(hex(d.document_id)) \
         JOIN fiscal_documents z ON z.fiscal_number = d.fiscal_number AND z.shift_id = d.shift_id \
           AND lower(hex(z.document_id)) = json_extract(a.event_payload_json, '$.z_document_id') \
         WHERE d.document_id = ? AND ",
        stands_sql!("z.")
    ))
    .bind(DbDocumentId(ruled_out))
    .fetch_all(&mut **tx)
    .await?;
    if z_reports.is_empty() {
        return Ok(String::new());
    }
    Ok(format!(
        ",\"z_carries_ruled_out\":{}",
        z_carries(tx, ruled_out, ruled_out_type, z_reports).await?
    ))
}

/// `z_carries_ruled_out`: every one of `z_reports` (its document and number) with what it counted of
/// the ruled-out document.
async fn z_carries(
    tx: &mut WriteTxConn<'_>,
    ruled_out: DocumentId,
    ruled_out_type: DocType,
    z_reports: Vec<(String, Option<i64>)>,
) -> sqlx::Result<serde_json::Value> {
    let (ruled_out_lnd, payload_json): (i64, String) =
        sqlx::query_as("SELECT lnd, payload_json FROM fiscal_documents WHERE document_id = ?")
            .bind(DbDocumentId(ruled_out))
            .fetch_one(&mut **tx)
            .await?;
    let carried = z_reports.into_iter().map(|(z_document_id, z_report_number)| {
        serde_json::json!({
            "z_document_id": z_document_id,
            "z_report_number": z_report_number,
            "ruled_out_document_id": hex_lower(ruled_out.as_bytes()),
            "ruled_out_lnd": ruled_out_lnd,
            "ruled_out_doc_type": ruled_out_type.as_str(),
            "ruled_out_total_kop": cash_ledger::z_contribution_kop(ruled_out_type, &payload_json),
        })
    });
    Ok(carried.collect())
}

/// Give the Z numbers of the `ruled_out` documents back to the register's counter, so that the next
/// Z carries them (operator decision 2026-12-13: no gap in the register's Z numbering). Highest
/// first: each return leaves the counter where the guard of the next one expects it
/// ([`node_state::give_back_z_report_number`]: the counter exactly N+1). A number the guard refuses
/// — something was allocated since — stays with its document: nothing is renumbered, one Warning row
/// names the gap. The documents keep their numbers as their record (migration 057: they no longer
/// hold them). Returns the documents whose numbers went back, each with its number.
async fn give_back_z_numbers(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    ruled_out: &[DocumentId],
    actor: Option<&str>,
) -> sqlx::Result<Vec<(DocumentId, i64)>> {
    let mut numbers: Vec<(i64, DocumentId)> = Vec::new();
    for id in ruled_out {
        let number: Option<i64> = sqlx::query_scalar(
            "SELECT z_report_number FROM fiscal_documents WHERE document_id = ?",
        )
        .bind(DbDocumentId(*id))
        .fetch_one(&mut **tx)
        .await?;
        numbers.extend(number.map(|n| (n, *id)));
    }
    numbers.sort_unstable_by_key(|(n, _)| std::cmp::Reverse(*n));
    let mut given_back = Vec::new();
    for (number, id) in numbers {
        if node_state::give_back_z_report_number(tx, fiscal_number, number).await? {
            given_back.push((id, number));
            continue;
        }
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "document_id": hex_lower(id.as_bytes()),
            "z_report_number": number,
            "reason": "the Z was ruled out, but its number cannot be given back: the counter is \
                       not right after it — the number stays a gap",
        });
        audit_log::append_tx(
            tx,
            "fiscal_document",
            &hex_lower(id.as_bytes()),
            "RULED_OUT_Z_NUMBER_LEFT_AS_GAP",
            Severity::Warning,
            actor,
            Some(&payload.to_string()),
        )
        .await?;
    }
    Ok(given_back)
}

/// The shift-state edge for a shift-family document + resolution + DB-derived origin (design §3.4).
/// Returns `None` for a non-shift-family document, for an OFFLINE **Accepted** shift-family doc
/// (the drain finalize owns the forward edge), and for an origin-mismatched resolution (the core's
/// origin cross-check is the authority — it fails those closed). `MacReseed` on any shift-family
/// document has no defined cell → `MacReseedOnShiftFamily`.
fn shift_projection(
    doc_type: DocType,
    resolution: &OperatorResolution,
    online: bool,
) -> Result<Option<(ShiftState, ShiftState)>, OperatorCompletionError> {
    use DocType::{ShiftClose, ShiftOpen, ZReport};
    use OperatorResolution as R;
    use ShiftState::*;
    let edge = match (doc_type, online, resolution) {
        // ── online shift-family (gap 4a) ──
        (ShiftOpen, true, R::Accepted { .. }) => (Opening, Opened),
        (ShiftOpen, true, R::NotAccepted) => (Opening, Closed),
        (ShiftClose | ZReport, true, R::Accepted { .. }) => (Closing, Closed),
        (ShiftClose | ZReport, true, R::NotAccepted) => (Closing, Opened),
        // ── offline shift-family NOT-accepted rollback (gap 4b) ──
        (ShiftOpen, false, R::NotAcceptedOffline) => (OpenedLocalPendingDrain, Closed),
        // («Deliver the rest» of a held Z is the same edge: nothing of its shift is behind it. Of a
        // held SHIFT_OPEN it was refused before — `DeliverRestRefused`.)
        (ShiftClose | ZReport, false, R::NotAcceptedOffline | R::NotAcceptedOfflineDeliverRest) => {
            (ClosingLocalPendingDrain, OpenedLocalPendingDrain)
        }
        // offline shift-family Accepted: NO operator shift edge (drain finalize owns edge 5/13).
        (ShiftOpen | ShiftClose | ZReport, false, R::Accepted { .. }) => return Ok(None),
        // MacReseed on any shift-family document has no §3.4 cell.
        (ShiftOpen | ShiftClose | ZReport, _, R::MacReseed { .. }) => {
            return Err(OperatorCompletionError::MacReseedOnShiftFamily)
        }
        // Non-shift-family, or an origin-mismatched resolution — no shift edge; the core's origin
        // cross-check fails the mismatch closed.
        _ => return Ok(None),
    };
    Ok(Some(edge))
}

fn resolution_tag(r: &OperatorResolution) -> &'static str {
    match r {
        OperatorResolution::Accepted { .. } => "Accepted",
        OperatorResolution::NotAccepted => "NotAccepted",
        OperatorResolution::NotAcceptedOffline => "NotAcceptedOffline",
        OperatorResolution::NotAcceptedOfflineDeliverRest => "NotAcceptedOfflineDeliverRest",
        OperatorResolution::MacReseed { .. } => "MacReseed",
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}
